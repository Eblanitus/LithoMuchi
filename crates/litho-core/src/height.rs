//! T144: собственная функция высоты (полная I2, PLAN-REVISION §6.7).
//!
//! Это не ванильные сплайны Mojang и не их копия: своя таблица высот по
//! полосам E и PV, свой ocean/coast переход, factor/jaggedness по типу
//! рельефа. В научном режиме поверх таблицы идёт реальная макровысота `e_km`.
//! Вырез русел/котловин под зеркало воды добавляет T145; здесь считается
//! крупная форма поверхности, которую предпросмотр может показать точно.

use crate::hydrology::HydrologySample;
use crate::math::{clamp, clamp01, lerp, piecewise, smoothstep};
use crate::params::Params;
use crate::water_profile::FlowClass;

/// Уровень моря в блоках. Вертикаль Minecraft: 1 блок ≈ 1 м.
pub const SEA_LEVEL: f64 = 63.0;
/// База формулы offset игры: поверхность y = 128·(1 + offset), то есть
/// offset = y/128 − 1. В ванили внутри offset сидит константа −0,50375,
/// дающая уровень 63,52; пак заменяет offset целиком, поэтому константа
/// должна быть в нашей формуле, а не в паке (К2, шаг 2 плана).
pub const SURFACE_BASE: f64 = 128.0;
/// R2: насколько глубже сухой поверхности русло может прорезать бугор дна
/// долины, блоки. Больше — уже не река, а каньон К3: колонка остаётся сушей.
pub const RIVER_GORGE_MAX_BLOCKS: f64 = 8.0;
/// R2: насколько уровень русла может стоять выше сухой поверхности колонки,
/// блоки. Выше — это водопад, а не русло.
pub const RIVER_MAX_ABOVE_LAND_BLOCKS: f64 = 3.0;
pub const OFFSET_SCALE: f64 = 128.0;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HeightSample {
    /// Плотность `overworld/offset`: surface_y/128 − 1. В игре глубина
    /// на высоте y равна (1 − y/128) + offset, поэтому поверхность
    /// получается ровно на surface_y.
    pub offset: f64,
    pub factor: f64,
    pub jaggedness: f64,
    /// Крупная форма поверхности в блоках, до ванильной 3D-фактуры/пещер.
    /// T145: после with_water это дно русла/котловины, вырезанное под зеркало.
    pub surface_y: f64,
    /// T145: зеркало воды в блоках; вне рек/озёр — уровень моря.
    pub water_y: f64,
    /// T145: дно под зеркалом (mirror - depth), до смешивания с берегом.
    pub bed_y: f64,
    /// T145: сила выреза русла/озера, 0…1.
    pub water_strength: f64,
    /// W: which cut supplied the water, not the biome of the surrounding shore.
    pub point_body: Option<crate::water_profile::WaterBody>,
    pub point_shore: Option<(crate::water_profile::BedMaterial, u16)>,
    /// Flow of the reach that actually supplied the wet bed in W.
    pub river_flow: crate::water_profile::FlowClass,
    pub wet_kind: crate::hydrology::SurfaceKind,
    /// ВО2-1 (§6.7): маска 3D-шума ванили. 1.0 — шум не трогаем (все версии,
    /// кроме `v1-dev-w`), 0.0 — вода/пойма/озеро и их окрестность.
    pub calm: f64,
}

impl Default for HeightSample {
    fn default() -> Self {
        Self {
            offset: (SEA_LEVEL - SURFACE_BASE) / OFFSET_SCALE,
            factor: 0.0,
            jaggedness: 0.0,
            surface_y: SEA_LEVEL,
            water_y: SEA_LEVEL,
            bed_y: SEA_LEVEL,
            water_strength: 0.0,
            point_body: None,
            point_shore: None,
            wet_kind: crate::hydrology::SurfaceKind::Land,
            river_flow: Default::default(),
            calm: 1.0,
        }
    }
}

/// Непрерывное значение по полосам E. Узлы — границы полос_stats; на границе
/// берём среднее соседних полос, чтобы таблица не давала обрыв на стыке E.
fn by_erosion(e: f64, rows: &[f64; 7], knots: &[f64; 8]) -> f64 {
    let mut values = [0.0; 8];
    values[0] = rows[0];
    values[7] = rows[6];
    for i in 1..7 {
        values[i] = 0.5 * (rows[i - 1] + rows[i]);
    }
    piecewise(knots, &values, e)
}

/// T144: высота/factor/jaggedness из тех же C/E/PV, что выбирают биом.
/// `cold`/`warm` — веса холодной/тёплой горной морфозоны T121; они делают
/// холодные пики острее, не переключая тип рельефа скачком.
pub fn sample(
    c: f64,
    e: f64,
    pv: f64,
    e_km: f64,
    cold: f64,
    warm: f64,
    params: &Params,
) -> HeightSample {
    // Без данных о береге (песочница/тесты): спуск К4 не применяется.
    sample_micro(c, e, pv, e_km, cold, warm, 0.0, 0.0, f64::INFINITY, params)
}

/// Д-057: то же с мелким рельефом. `noise` — единичный шум бугров, `gate` —
/// его вес 0…1 (в долине реки 0, чтобы дно оставалось на уровне русла).
/// Размах в блоках берётся по полосе E. Ниже `micro_low_y` бугры только
/// поднимают поверхность, поэтому низменность не затапливается.
/// К4: `shore_dist` — расстояние до берега океана в блоках (генератор
/// оценивает его по градиенту континентальности); `INFINITY` — берега нет.
#[allow(clippy::too_many_arguments)]
pub fn sample_micro(
    c: f64,
    e: f64,
    pv: f64,
    e_km: f64,
    cold: f64,
    warm: f64,
    noise: f64,
    gate: f64,
    shore_dist: f64,
    params: &Params,
) -> HeightSample {
    debug_assert!(validate(params).is_ok());
    let h = &params.height;
    let pv = clamp(pv, h.pv_knots[0], h.pv_knots[h.pv_knots.len() - 1]);
    let mut rows = [0.0; 7];
    for (k, row) in h.land_y.iter().enumerate() {
        rows[k] = piecewise(&h.pv_knots, row, pv);
    }
    let mut land_y = by_erosion(e, &rows, &h.e_knots);
    let gate = clamp01(gate);
    if gate > 0.0 && noise.is_finite() {
        let amp = by_erosion(e, &h.micro_amp_blocks, &h.e_knots);
        // Гладкая «только вверх»: (√(n²+1)+n)/2 ≥ 0 и → max(n, 0) при |n|≫1.
        let up = 0.5 * ((noise * noise + 1.0).sqrt() + noise);
        let high = smoothstep(h.micro_low_y, h.micro_high_y, land_y);
        land_y += gate * amp * lerp(up, noise, high);
    }
    let water_update = params.version.is_water_update();
    let ocean_y = if water_update {
        // ВО2 (Блок 1): кромка океана как в ванили — `offset` у берега
        // Y=48..50, чтобы дно было уверенно под водой даже с живым 3D-шумом.
        const W_OCEAN_Y: [f64; 7] = [34.0, 39.0, 42.5, 45.0, 46.5, 47.5, 48.0];
        piecewise(&h.ocean_c, &W_OCEAN_Y, c)
    } else {
        piecewise(&h.ocean_c, &h.ocean_y, c)
    };
    let threshold = params.climate.ocean_c_threshold;
    // К4/ВО2 (Блок 1): под водным обновлением окно берега начинается ровно
    // на изолинии, поэтому `coast_c == 0` при любом `c <= threshold` без
    // жёсткого `if`, и C¹-непрерывно растёт вглубь суши.
    let coast_c = if water_update {
        smoothstep(threshold, threshold + 2.0 * h.coast_width_c, c)
    } else {
        smoothstep(threshold - h.coast_width_c, threshold + h.coast_width_c, c)
    };
    // К4: суша спускается к воде на `shore_width_blocks` от берега по
    // расстоянию, а не только по окну C — окно сжимается на крутом шельфе.
    // Горный берег (низкая эрозия) обрыв сохраняет, как каменный в ванили.
    // ВО2 (Блок 1): булев порог `e = shore_cliff_e` заменён плавным
    // переходом к утёсу — иначе на нём росли отдельно стоящие стены-шпили.
    let ramp = if h.shore_width_blocks <= 0.0 {
        1.0
    } else if water_update {
        let base_ramp = smoothstep(0.0, h.shore_width_blocks, shore_dist);
        let cliff = 1.0 - smoothstep(h.shore_cliff_e - 0.20, h.shore_cliff_e + 0.15, e);
        lerp(base_ramp, 1.0, cliff)
    } else if e < h.shore_cliff_e {
        1.0
    } else {
        smoothstep(0.0, h.shore_width_blocks, shore_dist)
    };
    let coast = coast_c.min(ramp);
    let mut y = ocean_y + (land_y - ocean_y) * coast;
    // Научный режим: реальная макровысота поверх своей таблицы. Gameplay
    // остаётся на блочной таблице; e_gain по умолчанию 0.
    // Д-057: ниже `e_gain_base_km` суша остаётся на таблице (низменности не
    // всплывают), выше прибавляется только превышение. Океан (e_km<0) — как был.
    let excess_km = if e_km > h.e_gain_base_km {
        e_km - h.e_gain_base_km
    } else {
        e_km.min(0.0)
    };
    y += h.e_gain_blocks_per_km * excess_km;
    let y = clamp(y, h.min_y, h.max_y);
    // ВО2 (Блок 1): 3D-шум живёт **везде** — на пляжах, утёсах и в океане.
    // Физика ванильного `factor` (26.4.1, `overworld/factor.json`): чем выше
    // factor, тем глаже рельеф; чем ниже — тем сильнее old_blended_noise
    // даёт нависания/арки. В океане (C <= −0.19) ваниль держит factor 3.95
    // (`sloped_cheese = 4·quarter_negative((depth+jagged)·factor) + base`).
    // Подводность в океане гарантирует `sloped_cheese`: при `coast = 0`
    // `factor = 3.95`, `jaggedness = 0`, `calm = 1` и `surface_y <= 48`:
    // depth = (48 − 63)/128 = −0.1171875, 4·(−0.1171875·3.95) + 1.5 = −0.35 < 0.
    let land_factor = clamp(by_erosion(e, &h.factor, &h.e_knots), 0.5, 6.5);
    let factor = if water_update {
        // Как в ванили 26.4.1: океан — factor 3.95, к берегу плавно к таблице.
        lerp(3.95, land_factor, coast)
    } else {
        land_factor
    };
    let land_jagged = clamp(
        by_erosion(e, &h.jaggedness, &h.e_knots) + h.cold_jagged_gain * cold
            - h.warm_jagged_drop * warm,
        0.0,
        1.0,
    );
    let jaggedness = if water_update {
        land_jagged * smoothstep(0.25, 0.65, coast)
    } else {
        land_jagged
    };
    HeightSample {
        offset: (y - SURFACE_BASE) / OFFSET_SCALE,
        factor,
        jaggedness,
        surface_y: y,
        water_y: SEA_LEVEL,
        bed_y: y,
        water_strength: 0.0,
        point_body: None,
        point_shore: None,
        wet_kind: crate::hydrology::SurfaceKind::Land,
        river_flow: Default::default(),
        calm: 1.0,
    }
}

/// T145: вырез русел/котловин под зеркало воды (§5.9). Река берёт монотонное
/// зеркало T145 из ChannelHit и не поднимается выше локального берега −1.
/// Озеро стоит плоским зеркалом на уровне перелива; дно = зеркало − глубина.
/// Это своя высота для предпросмотра; игра ставит воду через T143.
///
/// R2 (`v1-dev-r2`, PLAN-WATER-FABRIC §4): уровень берётся от игровой
/// поверхности, а вырез рельеф только опускает. Предел
/// `hydrology.r1_max_level_km` снимается, дно гарантированно ниже зеркала,
/// и только нехватку ≤ `height.bank_raise_max_blocks` добивает берег.
pub fn with_water(
    mut height: HeightSample,
    hydrology: &HydrologySample,
    params: &Params,
) -> HeightSample {
    let h = &params.height;
    let land_y = height.surface_y;
    let r2 = params.version.is_water_relief_r2();
    // R2: все озёра с водой режутся и наливаются, `DeferredWater` не нужен.
    let r1_limit_km = if r2 {
        f64::INFINITY
    } else {
        params.hydrology.r1_max_level_km
    };
    let mut best = 0.0_f64;
    let mut water_y = SEA_LEVEL;
    let mut bed_y = land_y;
    // Поверхность после выреза у выбранной воды: у реки вырез ограничен
    // глубиной русла, у озера — нет (котловина и есть вырез).
    let mut carve_y: Option<f64> = None;
    if let Some(hit) = hydrology.channels.nearest {
        // Д-057: вода и вырез — по узкому берегу русла, а не по широкому
        // переходу C/E/W. Долину вокруг даёт PV→−1 и таблица высот.
        // R2 (§4, пп. 2–3): вода стоит только в русле шириной `core`. Уровень
        // берётся с `core/2 + 1`, поэтому кромка воды и проба берега — соседи
        // через блок; если лить по широкой полосе `bank`, кромка уезжает на
        // 8 блоков и зеркало оказывается выше суши у кромки (протечка п. 2).
        let cut = if r2 {
            clamp01(hydrology.channels.core)
        } else {
            clamp01(hydrology.channels.bank)
        };
        // R2 (§4, п. 2): уровень вершины русла — низший берег минус 1,
        // монотонно вниз по течению.
        //
        // Нет уровня R2 (берег не выше 64, вода не выше моря) — русло всё
        // равно режется, как в v1-dev, под зеркало `min(63, S − 1)`: воду
        // до y = 62 ставит сама игра. Дно речных долин по таблице высот
        // стоит на 63–65, поэтому без этого выреза все реки R2 оставались
        // сухими на 63,5 с лужами там, где дно опустил 3D-шум (игровой тест
        // 2026-11-19: 0 % мокрых осей русла против 66 % / 84 % в v1-dev).
        // Уровень здесь не выше моря, так что `water_column` R2-воды не
        // отдаёт, и инвариант §4 не затрагивается.
        //
        // Уровень R2 выше сухой поверхности больше чем на
        // `RIVER_MAX_ABOVE_LAND_BLOCKS` — не русло, а водопад: уровень сегмента
        // интерполируется между вершинами, и там, где рельеф круто падает
        // (сид 42, (-6497, -2222) и (-8418, 1772): зеркало 74 над сушей 60),
        // вода висела пластом над пустотой. Такая колонка берёт запасной
        // уровень у моря.
        let depth = hit.depth_blocks.max(1.0);
        let r2_level = hit
            .level_blocks
            .filter(|level| *level <= land_y + RIVER_MAX_ABOVE_LAND_BLOCKS);
        let mirror = if r2 {
            r2_level.or(Some(SEA_LEVEL.min(land_y - 1.0)))
        } else {
            Some(hit.mirror_y.round().min(land_y - 1.0))
        };
        // Ущелье только у русла с уровнем R2; русло у моря режется на глубину
        // русла плюс блок, иначе на суше 70 выкапывалась бы траншея до 61.
        let gorge = if r2_level.is_some() {
            RIVER_GORGE_MAX_BLOCKS.max(depth)
        } else {
            depth + 1.0
        };
        if let Some(mirror) = mirror.filter(|mirror| *mirror >= h.min_y) {
            if cut > 0.0 {
                let bed = (mirror - depth).max(h.min_y);
                let carve = if r2 {
                    // §4, п. 3: вырез не глубже `RIVER_GORGE_MAX_BLOCKS` под
                    // сушу. Иначе зеркало с километровым уровнем выкапывало бы
                    // каньон в 30 блоков (баг К3).
                    //
                    // Раньше предел был глубиной русла (1,5–2 блока). Но уровень
                    // реки — низший берег, только вниз по течению, а дно долины
                    // по таблице высот идёт буграми ±5 блоков. Вода стояла лишь
                    // в ямах между буграми: в окнах water-leaks 60–83 % осей
                    // русла выше моря были сухими (игровой тест 2026-11-19,
                    // «реки лужами»). Теперь русло прорезает бугор ущельем до
                    // `RIVER_GORGE_MAX_BLOCKS`, как настоящая река.
                    lerp(land_y, bed, cut).max(land_y - gorge).min(land_y)
                } else {
                    lerp(land_y, bed, cut)
                };
                // Вода стоит только там, где вырез опустил дно ниже зеркала.
                //
                // Д-140: и только если колонка действительно в русле. `cut` — сила
                // русла; на хвосте коридора она падает до 0.006 (проба
                // `explain-r2-spill-33645-7132`), вырез при этом почти нулевой, и
                // вода вставала исключительно за счёт допуска 0.5 на округление:
                // слой в полблока над землёй, который течёт к соседу на 4 блока
                // ниже — нарушение §4 п. 2 (красный CI на `main`,
                // `берег ниже зеркала: (-33645, 7132) суша 80 зеркало 84`).
                // Ось русла начинается с `RIVER_AXIS_CORE` 0.9, а полблока выреза
                // требуют 0.006 — между ними и лежит ошибка.
                let wet = !r2 || (carve < mirror - 0.5 && cut >= 0.05);
                if cut > best && wet {
                    best = cut;
                    water_y = mirror;
                    bed_y = bed;
                    carve_y = Some(carve);
                }
            }
        }
    }
    if let Some(hit) = hydrology.lakes.water_hit.filter(|hit| hit.inside) {
        // R2 (§4, п. 1): плоское зеркало = min(S) по контуру минус 1, блоки.
        // `level_km` модели нужен только для решения о воде и для контура.
        if r2 {
            if let Some(mirror) = hit.level_blocks.filter(|level| *level >= h.min_y) {
                let cut = clamp01(hit.water_strength);
                // Колонка выше зеркала — остров или берег: её не режем.
                if cut > 0.0 && land_y < mirror {
                    let depth = clamp(
                        hit.max_depth_km * h.water_km_to_blocks,
                        1.0,
                        h.lake_depth_max_blocks,
                    );
                    let bed = (mirror - depth).max(h.min_y);
                    let carve = lerp(land_y, bed, cut).min(land_y);
                    if (cut > best || (cut == best && bed < bed_y)) && carve < mirror - 0.5 {
                        best = cut;
                        water_y = mirror;
                        bed_y = bed;
                        carve_y = Some(carve);
                    }
                }
            }
        } else if let Some(level) = hit.level_km {
            // К3: до R2 вода выше R1 отложена (DeferredWater) — рельеф не
            // вырезать и не поднимать, котловина остаётся сухой сушёй.
            if level <= r1_limit_km {
                let cut = clamp01(hit.water_strength);
                if cut > 0.0 {
                    // К3: в R1 зеркало не выше локального берега, как у рек, —
                    // дно не может встать плоским столом над сушей.
                    let raw = (SEA_LEVEL + level.max(0.0) * h.water_km_to_blocks).round();
                    let mirror = raw.min(land_y - 1.0);
                    if mirror >= h.min_y {
                        let depth = clamp(
                            hit.max_depth_km * h.water_km_to_blocks,
                            1.0,
                            h.lake_depth_max_blocks,
                        );
                        let bed = (mirror - depth).max(h.min_y);
                        let carve = lerp(land_y, bed, cut);
                        if cut > best || (cut == best && bed < bed_y) {
                            best = cut;
                            water_y = mirror;
                            bed_y = bed;
                            carve_y = Some(carve);
                        }
                    }
                }
            }
        }
    }
    if let Some(carve) = carve_y.filter(|_| best > 0.0) {
        // §4, пп. 1 и 3: вырез только вниз (`min(S, вырез)`), дно ниже зеркала.
        height.surface_y = if r2 {
            carve.min(land_y).min(water_y - 1.0)
        } else {
            carve
        };
        height.water_y = water_y;
        height.bed_y = bed_y;
        height.water_strength = best;
        height.offset = (height.surface_y - SURFACE_BASE) / OFFSET_SCALE;
    }
    if r2 {
        height = raise_bank(height, hydrology, params, best);
    }
    height
}

/// R2 (PLAN-WATER-FABRIC §4, п. 4): берег — только добивка.
///
/// Уровень воды считается от сухой поверхности `S`, поэтому вода и суша
/// почти всегда сходятся сами. Поднимать берег нужно ровно там, где до
/// зеркала не хватает одного-двух блоков (`height.bank_raise_max_blocks`):
/// у самой кромки суша встаёт ровно на уровень воды, без плавного спада.
/// Нехватка больше — это ошибка уровня (пп. 1–2), а не берега, и такой
/// берег не трогаем: иначе возвращаются насыпи и озёра-столы.
fn raise_bank(
    mut height: HeightSample,
    hydrology: &HydrologySample,
    params: &Params,
    cut: f64,
) -> HeightSample {
    let h = &params.height;
    if cut > 0.0 || h.bank_raise_blocks < 0.0 || h.bank_raise_max_blocks <= 0.0 {
        return height;
    }
    let land_y = height.surface_y;
    let l = params.block.l_blocks;
    let mut target = land_y;
    let water_update = params.version.is_water_update();
    let mut consider = |level: f64, distance_blocks: f64, guard_step: bool| {
        if !level.is_finite()
            || !distance_blocks.is_finite()
            || distance_blocks > h.bank_raise_blocks
        {
            return;
        }
        if water_update && level <= SEA_LEVEL {
            return;
        }
        let raise_to = if water_update && !guard_step {
            level - 1.0
        } else {
            level
        };
        let shortfall = raise_to - land_y;
        // Высота непрерывная, а порог задан в блоках: нехватка 2.06 блока
        // округляется до 2 блоков и добивается, иначе суша округляется на
        // блок ниже зеркала и даёт протечку §4 п. 2. В `v1-dev-w` берег
        // поднимается только вровень с верхним блоком воды (`level - 1`) на
        // спокойных участках, и до `level` на ступеньках/перекатах.
        if shortfall > 0.0 && shortfall.round() <= h.bank_raise_max_blocks {
            target = target.max(raise_to);
        }
    };
    if water_update {
        let estuary = hydrology.estuary.clamp(0.0, 1.0);
        let mut max_wet_level = f64::NEG_INFINITY;
        for hit in hydrology
            .channels
            .nearest
            .iter()
            .chain(hydrology.channels.extra.iter())
        {
            if hit.reach_kind == crate::channel::ReachKind::Wadi {
                continue;
            }
            if let Some(level) = hit.level_blocks {
                let wb = (hit.core_l * l).max(1.0);
                let half = if hit.valley_class == crate::water_profile::ValleyClass::Braided {
                    1.25 * wb
                } else {
                    0.5 * wb * (1.0 + estuary)
                };
                if hit.distance_l * l <= half + 8.0 {
                    max_wet_level = max_wet_level.max(level);
                }
            }
        }
        for hit in hydrology
            .channels
            .nearest
            .iter()
            .chain(hydrology.channels.extra.iter())
        {
            if hit.reach_kind == crate::channel::ReachKind::Wadi {
                continue;
            }
            if let Some(level) = hit.level_blocks {
                let wb = (hit.core_l * l).max(1.0);
                let edge = if hit.valley_class == crate::water_profile::ValleyClass::Braided {
                    1.25 * wb
                } else {
                    0.5 * wb * (1.0 + estuary)
                };
                let confluence_step = max_wet_level.is_finite() && max_wet_level > level;
                let guard = hit.flow_class != FlowClass::Calm || hit.near_step || confluence_step;
                consider(level, (hit.distance_l * l - edge).max(0.0), guard);
            }
        }
        if let Some(hit) = hydrology
            .lakes
            .water_hit
            .filter(|hit| hit.inside && hit.kind.has_water())
            .or_else(|| {
                hydrology
                    .lakes
                    .shore_hit
                    .filter(|hit| hit.kind.has_water())
            })
        {
            if let Some(level) = hit.level_blocks {
                consider(level, hit.distance_l * l, false);
            }
        }
    } else {
        if let Some(hit) = hydrology.channels.nearest {
            if let Some(level) = hit.level_blocks {
                // Расстояние — от кромки воды, у реки это `core/2` от оси.
                let edge = 0.5 * hit.core_l * l;
                consider(level, (hit.distance_l * l - edge).max(0.0), false);
            }
        }
        if let Some(hit) = hydrology.lakes.water_hit.filter(|hit| hit.inside) {
            if let Some(level) = hit.level_blocks {
                consider(level, hit.distance_l * l, false);
            }
        }
    }
    if target > land_y {
        height.surface_y = target;
        if water_update {
            height.bed_y = target;
        }
        height.offset = (target - SURFACE_BASE) / OFFSET_SCALE;
    }
    height
}

/// ВО1-2 (6.5, `PLAN-WATER-UPDATE.md`): вырез итоговой поверхности `W`.
///
/// `s0_macro` — `S0` без микробугров (строка таблицы высот `W`,
/// `macro_y`/`sample_micro(…, 0.0, 0.0, …)`); `micro_dy` — вклад микробугров
/// отдельным слагаемым (`S0 = S0_macro + micro`, 6.1). Поверхность —
/// **только ниже** `S0`: `min(S0_macro + micro·gate, V_river…, V_озеро,
/// V_feature)`; озёра — как в R2 (6.4, ВО1–ВО2), подпор/русло по профилю W.
/// `raise_bank` добивается ≤ 2 блока, как в R2.
///
/// Параметры берутся из `params.water` (6.9) и классов хита
/// (`valley_class`, `flow_class`, `gp`): каньон — ступенями
/// `canyon_step_*`, ледниковая U — `1 + x²/8` до 16 блоков и дальше по
/// 4 блока на блок вбок, иначе `s_wall(class)` с максимумом
/// `(Gp − W − 1)/R_wall`. `gate` микробугров — `smoothstep` по `d_floor`.
/// Русло без уровня `level_blocks` (не считался/нет профиля) не вырезается.
#[allow(clippy::too_many_lines)]
pub fn with_water_w(
    s0_macro: HeightSample,
    micro_dy: f64,
    water: &HydrologySample,
    params: &Params,
) -> HeightSample {
    with_water_w_at(s0_macro, micro_dy, water, params, None)
}

/// ВВ3-2: вариант `with_water_w` с координатами и сидом мира. При заданном
/// `sample_pos` край русла и дно получают 2D-вариацию (`fbm2_unit`), а `gate`
/// микробугров выходит на полный за 2–6 блоков от воды. `None` — прежнее
/// поведение до шума.
#[allow(clippy::too_many_lines)]
pub fn with_water_w_at(
    s0_macro: HeightSample,
    micro_dy: f64,
    water: &HydrologySample,
    params: &Params,
    sample_pos: Option<(u64, f64, f64)>,
) -> HeightSample {
    with_water_w_at_guarded(s0_macro, micro_dy, water, params, sample_pos, None)
}

/// То же, что `with_water_w_at`, но с локальным guard-уровнем соседней воды:
/// если в одном блоке есть мокрое русло выше (`neighbor_max_level`), сухой
/// берег поднимается до него, чтобы не было протечки п. 2 §4.
pub fn with_water_w_at_guarded(
    s0_macro: HeightSample,
    micro_dy: f64,
    water: &HydrologySample,
    params: &Params,
    sample_pos: Option<(u64, f64, f64)>,
    neighbor_max_level: Option<f64>,
) -> HeightSample {
    let neighbor_guard = neighbor_max_level.unwrap_or(f64::NEG_INFINITY);
    let w = &params.water;
    let h = &params.height;
    let l = params.block.l_blocks;
    let sea = SEA_LEVEL;
    let land_y = s0_macro.surface_y;
    let s0_full = land_y + micro_dy;
    // Естественный океан: дно уже под морской водой (`y_top <= 61`, на `y = 62`
    // стоит ванильная вода океана). На сухой береговой мели `61.5 < land_y < 63`
    // устьевая река (`level <= sea`) обязана прорезать русло до моря, иначе
    // перед заливом остаётся сухая перемычка-дамба `Y = 62..63`.
    let has_high_lake = water
        .lakes
        .water_hit
        .is_some_and(|hit| hit.inside && hit.level_blocks.is_some_and(|level| level > sea));
    let natural_ocean = land_y <= sea - 1.5 && !has_high_lake;
    // Собираем звенья-кандидаты: ближайшее плюс до двух из коридора 6.5.
    let candidates = water
        .channels
        .nearest
        .iter()
        .chain(water.channels.extra.iter());
    // Дубль ближайшего звена в `extra` допустим: min() от него не меняется.
    let (mut gate_lo, mut gate_hi) = (w.gate_blocks[0], w.gate_blocks[1]);
    if sample_pos.is_some() {
        gate_lo = 2.0;
        gate_hi = 6.0;
    }
    let scientific = matches!(params.mode, crate::mode::Mode::Scientific);
    let depth_max = if scientific { 8.0 } else { 5.0 };
    // Если рядом есть более высокий приток на слиянии, нижний берег в зоне
    // стыка защищаем на `level` (+1 блок), чтобы поток со ступеньки не
    // переливался в пойму.
    let estuary_all = water.estuary.clamp(0.0, 1.0);
    let mut max_wet_level = f64::NEG_INFINITY;
    for hit in water
        .channels
        .nearest
        .iter()
        .chain(water.channels.extra.iter())
    {
        if hit.reach_kind == crate::channel::ReachKind::Wadi {
            continue;
        }
        if let Some(lvl) = hit.level_blocks {
            if land_y < sea && lvl > sea {
                continue;
            }
            let wb = (hit.core_l * l).max(1.0);
            let hb = if hit.valley_class == crate::water_profile::ValleyClass::Braided {
                1.25 * wb
            } else {
                0.5 * wb * (1.0 + estuary_all)
            };
            if hit.distance_l * l <= hb + 8.0 {
                max_wet_level = max_wet_level.max(lvl);
            }
        }
    }
    // Защита русла и его 2-блочного берега от подреза чужой дальней поймой
    // более низкой реки (`d_abs > bank_edge`): дальняя пойма/склон не может
    // срезать дно или берег более высокого русла, но у самого слияния
    // (`d_abs <= bank_edge`) нижняя река не ограничивается.
    let mut protect_floor = f64::NEG_INFINITY;
    for hit in water
        .channels
        .nearest
        .iter()
        .chain(water.channels.extra.iter())
    {
        if hit.reach_kind == crate::channel::ReachKind::Wadi {
            continue;
        }
        if let Some(lvl) = hit.level_blocks {
            if land_y < sea && lvl > sea {
                continue;
            }
            let wb = (hit.core_l * l).max(1.0);
            let hb = if hit.valley_class == crate::water_profile::ValleyClass::Braided {
                1.25 * wb
            } else {
                0.5 * wb * (1.0 + estuary_all)
            };
            let be = hb + 2.0 + hit.bar_width(l);
            let d = hit.distance_l * l;
            // ВО2 (Блок 2): защита только у ближней кромки берега (`be + 3`),
            // спад 1.5 блока на блок. Раньше радиус `be + 12` вырезал вокруг
            // 16-блочной подушки соседнюю долину и оставлял 7-блочный обрыв.
            if d <= be + 3.0 {
                let guard = hit.flow_class != FlowClass::Calm
                    || hit.near_step
                    || (max_wet_level.is_finite() && max_wet_level > lvl);
                let bank_h = (if guard { lvl } else { lvl - 1.0 }).max(neighbor_guard);
                let floor = bank_h - (d - be).max(0.0) * 1.5;
                protect_floor = protect_floor.max(floor);
            }
        }
    }
    let mut best = None; // (v_y, water_y, strength, flow)
    let mut best_key = f64::INFINITY;
    let mut best_from_wadi = false;
    let mut best_edge = None;
    let mut d_floor_min = f64::INFINITY;
    // ВО2 (Блок 2): расстояние от **края мокрого русла** (`d_abs - half`),
    // а не от края всей поймы `d_floor_min`. По нему считается маска `calm`:
    // шум гаснет только в самом русле и у уреза воды, а склоны долин
    // остаются живыми (раньше подушка на 16 блоков давала лесенки).
    let mut d_wet_min = f64::INFINITY;
    for hit in candidates {
        // ВО8: Вади (сухое русло) — нет воды (level = NONE), плоское песчаное дно
        // 4–10 бл., склон ~1:3, не поднимает рельеф выше S0.
        let is_wadi = hit.reach_kind == crate::channel::ReachKind::Wadi;
        if is_wadi {
            let w_blocks = (hit.core_l * l).max(1.0);
            let half = 0.5 * w_blocks; // Вади ширина 4-10 блоков
            let d_abs = hit.distance_l * l;
            if d_abs <= half + 6.0 {
                d_floor_min = d_floor_min.min(d_abs - half);
                let candidate = if d_abs <= half {
                    // Плоское песчаное дно вади (ширина 4–10 бл.), ниже берега на 2 бл., не выше S0.
                    (s0_full - 2.0).max(params.height.min_y)
                } else {
                    // Склон ~1:3 (подъем 1 блок на 3 блока вбок) обратно к S0.
                    let slope_dist = d_abs - half;
                    (s0_full - 2.0 + slope_dist / 3.0)
                        .min(s0_full)
                        .max(params.height.min_y)
                };
                // Сухое вади не должно перебивать уже найденную мокрую реку на слиянии.
                if best.is_none() || (best_from_wadi && candidate < best_key) {
                    best_key = candidate;
                    best_from_wadi = true;
                    best = Some((candidate, SEA_LEVEL, 0.0, FlowClass::Calm));
                    best_edge = None;
                }
            }
            continue;
        }
        let Some(level) = hit.level_blocks else {
            continue;
        };
        // На береговой мели `61.5 < land_y < 63.0` не ставим высокую воду > моря,
        // но пропускаем устьевые русла `level <= sea`, чтобы они доходили до океана.
        if land_y < sea && level > sea {
            continue;
        }
        let w_blocks = (hit.core_l * l).max(1.0);
        let braided = hit.valley_class == crate::water_profile::ValleyClass::Braided;
        // ВО6 (§4.3): эстуарий расширяет русло к морю без стен и протечек.
        let estuary = water.estuary.clamp(0.0, 1.0);
        // ВО6 (§6.5): широкое мелкое русло 2,5w; отмели внутри русла.
        let half_base = if braided {
            1.25 * w_blocks
        } else {
            0.5 * w_blocks * (1.0 + estuary)
        };
        let d_abs = hit.distance_l * l;
        let half = half_base;
        if d_abs - half < d_wet_min {
            d_wet_min = d_abs - half;
        }
        let bend = hit.bank_bend();
        let bank_edge = half + 2.0 + hit.bar_width(l);
        let fp = w.floodplain_w[hit.valley_class.table_index()] * w_blocks * (1. + bend.min(0.));
        let dp = d_abs - bank_edge;
        let d_floor = dp - fp;
        if d_floor < d_floor_min {
            d_floor_min = d_floor;
        }
        let s_wall =
            w.wall_slope[hit.valley_class.table_index()] * (1. - 0.5 * bend.max(0.) - bend.min(0.));
        let s_eff = if hit.gp > 0.0 {
            s_wall.max((hit.gp - level - 1.0) / w.wall_reach_blocks)
        } else {
            s_wall
        };
        let confluence_step = max_wet_level.is_finite() && max_wet_level > level;
        let guard_step = hit.flow_class != FlowClass::Calm || hit.near_step || confluence_step;
        let bank_level = (if guard_step { level } else { level - 1.0 }).max(neighbor_guard);
        // Подъём склона над краем поймы: держим один и тот же старт у поймы
        // и у склона, чтобы на `dp == fp` не было ступеньки.
        let bank_base = if guard_step { 1.0 } else { 0.0 };
        let mut base_key = None;
        let candidate = if d_abs <= half {
            if braided {
                // Гравийные отмели внутри широкого русла с проточными рукавами
                // вдоль берегов (`d_abs <= 0.8 * half`), чтобы река не рвалась
                // на сухие поперечные перемычки.
                let bar = if let Some((seed, x, z)) = sample_pos {
                    let n = crate::noise::fbm2_unit(
                        crate::seed::subseed(seed, "water.braided.bar"),
                        x / 10.0,
                        z / 10.0,
                        1.0,
                        2,
                        0.5,
                    );
                    d_abs <= 0.78 * half && n > 0.25
                } else {
                    let phase = (hit.along * 12.0 / w_blocks.max(1.0)).fract();
                    let cross = (d_abs / w_blocks.max(1.0)).fract();
                    phase < 0.45 && (cross < 0.18 || cross > 0.82)
                };
                if bar {
                    if sample_pos.is_some() {
                        level.min(s0_full)
                    } else {
                        (level + 1.0).min(s0_full)
                    }
                } else if sample_pos.is_some() {
                    (level - 2.0).max(h.min_y)
                } else {
                    level - 1.0
                }
            } else if hit.delta_strength > 0.0 {
                // ВО6 (§4.3): низкий песчаный остров только в середине широкого
                // рукава дельты (`d_abs <= 0.35 * half`), с непрерывными
                // протоками по бокам; дно протоков полноценное (≤ level - 2).
                let island = half >= 4.0
                    && d_abs <= 0.35 * half
                    && if let Some((seed, x, z)) = sample_pos {
                        let n = crate::noise::fbm2_unit(
                            crate::seed::subseed(seed, "water.delta.island"),
                            x / 14.0,
                            z / 14.0,
                            1.0,
                            2,
                            0.5,
                        );
                        n > 0.28
                    } else {
                        let phase = (hit.along * 16.0 / w_blocks.max(1.0)).fract();
                        phase < 0.35
                    };
                if island {
                    level.min(s0_full)
                } else {
                    let depth = hit.depth_blocks.clamp(2.0, depth_max);
                    let shape = (1.0 - (d_abs / half.max(1.0)).powi(2)).max(0.45);
                    (level - depth * shape).max(h.min_y).min(level - 2.0)
                }
            } else {
                // Ядро |d| ≤ half: параболическое дно под зеркалом. У истоков
                // (`depth_blocks` сужен до 1.0) допускаем мелкое дно 1 блок.
                let depth = hit.depth_blocks.clamp(1.0, depth_max);
                let shape = (1.0 - (d_abs / half.max(0.5)).powi(2)).max(0.35);
                let base = level - depth * shape;
                base_key = Some(base);
                if let Some((seed, x, z)) = sample_pos {
                    // ВВ3-2: живое дно — 2D-шум ±1 блок, глубина в
                    // [1, depth_max], дно всегда ≤ level − 1. Выбор русла
                    // (какое звено ниже) идёт по дну без шума, иначе шум
                    // может отдать колонку сухой пойме соседнего звена.
                    let n = crate::noise::fbm2_unit(
                        crate::seed::subseed(seed, "water.river.bed"),
                        x / 12.0,
                        z / 12.0,
                        1.0,
                        2,
                        0.5,
                    )
                    .clamp(-1.0, 1.0);
                    let carved = (depth * shape + n).clamp(1.0, depth_max);
                    (level - carved).max(h.min_y).min(level - 1.0)
                } else {
                    base
                }
            }
        } else if d_abs <= bank_edge {
            // Береговая полоса: вровень с верхним блоком воды (`level - 1`) на
            // плоских спокойных участках, `+0` (`level`) у 1-блочных ступенек и
            // перекатов, `+1` (`level + 1`) на крутых порогах/каскадах, где зеркало
            // падает на 1–2 блока за шаг по диагонали.
            bank_level
        } else if dp <= fp {
            // ВО2 (Блок 2): `bank_level` держится только на узкой кромке
            // `d_abs <= bank_edge`; по пойме значение плавно сходит к
            // `level + bank_base` — тому же, с которого стартует склон при
            // `dp > fp`, — без плоской полки и без ступеньки на краю поймы.
            let t = if fp > 0.0 {
                (dp / fp).clamp(0.0, 1.0)
            } else {
                1.0
            };
            lerp(bank_level, level + bank_base, smoothstep(0.0, 1.0, t))
        } else {
            let x = d_floor; // d' − fp ≥ 0
            match hit.valley_class {
                crate::water_profile::ValleyClass::Canyon => {
                    // Ступени каньона: непрерывный подъём от края поймы
                    // (`level + bank_base`) к первому уступу и плавные подъёмы
                    // между уступами (в узлах `k * canyon_step_every` — прежние
                    // значения `+1 + H_step · k`, без обрыва на краю берега).
                    let every = w.canyon_step_every.max(1e-6);
                    let steps = (x / every).max(0.0);
                    let k = steps.floor();
                    let frac = steps - k;
                    if k < 1.0 {
                        let t = smoothstep(0.0, 1.0, steps.clamp(0.0, 1.0));
                        lerp(
                            level + bank_base,
                            level + 1.0 + w.canyon_step_blocks,
                            t,
                        )
                    } else {
                        let lo = level + 1.0 + w.canyon_step_blocks * k;
                        lerp(
                            lo,
                            lo + w.canyon_step_blocks,
                            smoothstep(0.0, 1.0, frac),
                        )
                    }
                }
                crate::water_profile::ValleyClass::GlacialU => {
                    // Парабола до 16 блоков, дальше 4 блока вверх на блок вбок.
                    if x <= 16.0 {
                        level + 1.0 + x * x / 8.0
                    } else {
                        level + 1.0 + 16.0 * 16.0 / 8.0 + 4.0 * (x - 16.0)
                    }
                }
                _ => {
                    // Обычный склон: непрерывный старт от края поймы (`level` на
                    // спокойных участках, `level + 1` на спусках).
                    // A terrace is a cut into a tall wall, never a fill. The
                    // slope resumes after the ledge and rejoins Gp by R_wall.
                    let g = hit.gp - level;
                    let target = if g >= w.terrace_gorge_blocks && s_eff > 0. {
                        let start = (w.terrace_height_blocks - bank_base) / s_eff;
                        let end = start + w.terrace_width_blocks;
                        if x < start || end >= w.wall_reach_blocks {
                            bank_base + s_eff * x
                        } else {
                            w.terrace_height_blocks
                                + (x - end).max(0.)
                                    * s_eff.max(
                                        (g - w.terrace_height_blocks) / (w.wall_reach_blocks - end),
                                    )
                        }
                    } else {
                        bank_base + s_eff * x
                    };
                    level + target
                }
            }
        };
        // Плавный стык склона с кромкой берега при `fp == 0`: старт склона
        // (`level + bank_base`) на блок выше `bank_level`, поэтому без
        // сглаживания на краю `bank_edge` получается обрыв в 1 блок.
        let candidate = if fp <= 0.0 && d_abs > bank_edge && d_floor < 1.0 {
            lerp(bank_level, candidate, smoothstep(0.0, 1.0, d_floor))
        } else {
            candidate
        };
        // Дальняя сухая пойма/склон (`d_abs > bank_edge`) не должна подрезать
        // русло и берег другой, более высокой реки.
        let candidate = if d_abs > bank_edge && protect_floor.is_finite() {
            candidate.max(protect_floor)
        } else {
            candidate
        };
        // Кандидат участвует в min() безусловно: сравнение с S0 — ниже.
        // Котёл водопада за пределами русла (`d_abs > half`) может вырезать чашу
        // только в суше не ниже зеркала (`land_y >= level`), не зависая в воздухе
        // над более низким склоном. Глубина и край модулируются мягким шумом
        // и плавно затухают к краю, чтобы не образовывался ровный круглый «кратер».
        let pool_raw = hit.plunge_depth >= 0.5 && (d_abs <= half || land_y >= level);
        let pool_depth = if pool_raw {
            let max_d = hit.plunge_depth.max(1.0);
            let edge_noise = if let Some((seed, x, z)) = sample_pos {
                let n = crate::noise::fbm2_unit(
                    crate::seed::subseed(seed, "water.plunge.edge"),
                    x / 5.0,
                    z / 5.0,
                    1.0,
                    2,
                    0.5,
                );
                0.75 + 0.5 * n
            } else {
                1.0
            };
            let reach = (half + 2.5 * edge_noise).max(half + 0.5);
            let fade = if d_abs <= half {
                1.0
            } else {
                1.0 - crate::math::smoothstep(half, reach, d_abs)
            };
            let d = if d_abs <= half {
                (max_d * (0.8 + 0.25 * edge_noise)).max(max_d.min(2.0))
            } else {
                max_d * (0.8 + 0.25 * edge_noise) * fade
            };
            if d >= 0.5 { d } else { 0.0 }
        } else {
            0.0
        };
        let pool = pool_depth >= 0.5;
        let candidate_key = base_key.unwrap_or(candidate);
        let candidate = if pool {
            candidate.min(level - pool_depth)
        } else {
            candidate
        };
        let candidate_key = if pool {
            candidate_key.min(level - pool_depth)
        } else {
            candidate_key
        };
        let strength = if pool || d_abs <= half { 1.0 } else { 0.0 };
        let edge_info = (!braided && hit.delta_strength <= 0.0 && w_blocks >= 2.0).then_some((
            half_base,
            d_abs,
            hit.depth_blocks,
            level,
            hit.flow_class,
        ));
        if best_from_wadi || candidate_key < best_key {
            best_key = candidate_key;
            best_from_wadi = false;
            best = Some((candidate, level, strength, hit.flow_class));
            best_edge = edge_info;
        }
    }
    // ВО2-1 (§6.7): маска 3D-шума. Вода, берег и урез озера гасят шум
    // полностью; дальше `calm` плавно возвращается в 1.0 за `calm_blocks`
    // от **края мокрого русла** (не от края всей поймы) — склоны долин
    // остаются живыми и не дают лесенок.
    let lake_edge = water
        .lakes
        .water_hit
        .or(water.lakes.shore_hit)
        .filter(|hit| hit.kind.has_water())
        .map(|hit| {
            if hit.inside {
                0.0
            } else {
                hit.distance_l * l - w.lake_calm_pad_blocks
            }
        });
    let calm_d = d_wet_min.min(lake_edge.unwrap_or(f64::INFINITY));
    let dry_basin_near = params.version.is_water_update()
        && water.lakes.shore_hit.or(water.lakes.water_hit)
            .is_some_and(|hit| hit.kind == crate::lake::LakeKind::DryBasin);
    // ВО8: в v1-dev-w сухие котловины (DryBasin) не проходят через маску calm/gate,
    // чтобы срезка углов и варпинг контура давала неровный край, а не сглаживала рельеф.
    let calm = if dry_basin_near {
        1.0
    } else if calm_d <= 0.0 || water.water > 0.0 {
        0.0
    } else if calm_d.is_finite() {
        smoothstep(w.calm_blocks[0], w.calm_blocks[1], calm_d)
    } else {
        1.0
    };
    // Итоговая поверхность: S0 с гаснущими у воды микробуграми, не выше неё.
    // `gate` — по краю всей поймы (`d_floor_min`): микробугры не рвут дно
    // и берег даже там, где `calm` уже вернулся к 1.0.
    let gate_d = d_floor_min.min(lake_edge.unwrap_or(f64::INFINITY));
    let gate = if dry_basin_near {
        1.0
    } else if gate_d.is_finite() {
        smoothstep(gate_lo, gate_hi, gate_d)
    } else {
        1.0
    };
    let mut surface = land_y + micro_dy * gate;
    // ВВ3-2: неровный край русла наружу. Уже мокрое ядро и выбор русла
    // (уровень/flow) остаются по чистой ширине, поэтому соседние колонки
    // не перескакивают между звеньями и не дают неразмеченную ступень.
    if let Some((seed, x, z)) = sample_pos {
        if let Some((half_base, d_abs, depth_blocks, level, flow)) = best_edge {
            if d_abs > half_base && !natural_ocean {
                let amp = (0.22 * half_base).min(1.5);
                let edge_n = crate::noise::fbm2_unit(
                    crate::seed::subseed(seed, "water.river.edge"),
                    x / 16.0,
                    z / 16.0,
                    1.0,
                    2,
                    0.5,
                )
                .clamp(-1.0, 1.0);
                let half_eff = (half_base + amp * edge_n.max(0.0)).max(1.0);
                if d_abs <= half_eff && surface >= level + 1.0 {
                    let depth = depth_blocks.clamp(1.0, depth_max);
                    let shape = (1.0 - (d_abs / half_base.max(0.5)).powi(2)).max(0.35);
                    let n = crate::noise::fbm2_unit(
                        crate::seed::subseed(seed, "water.river.bed"),
                        x / 12.0,
                        z / 12.0,
                        1.0,
                        2,
                        0.5,
                    )
                    .clamp(-1.0, 1.0);
                    let carved = (depth * shape + n).clamp(1.0, depth_max);
                    let bed = (level - carved).max(h.min_y).min(level - 1.0);
                    best = Some((bed, level, 1.0, flow));
                }
            }
        }
    }
    let mut water_y = sea;
    let mut cut = 0.0_f64;
    let mut river_flow = Default::default();
    if let Some((v_y, mirror, strength, flow)) = best {
        // На естественном океанском дне речной вырез/подъём не применяем,
        // но calm по краю мокрого русла (d_wet_min) уже посчитан выше.
        if !natural_ocean {
            surface = surface.min(v_y);
            // A naturally deep channel is wet too: no fill or excavation is needed.
            // A bank, even one cut down to its target, is not a sea-level channel.
            if v_y < mirror && strength >= 1.0 {
                cut = strength;
                water_y = mirror;
                river_flow = flow;
                // Подавленные отрицательные микробугры у воды не должны
                // поднимать мокрое дно выше естественной суши `S0`: иначе
                // §4 п. 5 видит насыпь там, где река лишь заполняет низину.
                surface = surface.min(s0_full);
            }
        }
    }
    let mut height = HeightSample {
        surface_y: surface,
        water_y,
        bed_y: surface,
        water_strength: cut,
        river_flow,
        wet_kind: if cut > 0.0 {
            crate::hydrology::SurfaceKind::River
        } else {
            crate::hydrology::SurfaceKind::Land
        },
        calm: clamp01(calm.min(s0_macro.calm)),
        ..s0_macro
    };
    height.offset = (surface - SURFACE_BASE) / OFFSET_SCALE;
    if natural_ocean {
        return height;
    }
    // §6.4: uncut macro surface decides islands and local lake depth.
    if let Some(hit) = water.lakes.water_hit.filter(|hit| hit.inside) {
        if let Some(mirror) = hit.level_blocks.filter(|level| land_y < *level) {
            let scientific = params.mode == crate::Mode::Scientific;
            let (k, max_depth) =
                if hit.rift || hit.body == crate::water_profile::WaterBody::RiftLake {
                    (1.5, if scientific { 40. } else { 24. })
                } else if hit.body == crate::water_profile::WaterBody::GlacialLake {
                    (1.0, if scientific { 20. } else { 12. })
                } else if hit.kind == crate::lake::LakeKind::InlandSea {
                    (0.5, if scientific { 24. } else { 16. })
                } else {
                    (0.5, if scientific { 12. } else { 8. })
                };
            let dz = mirror - land_y;
            let bed = if dz <= 1.0 {
                (mirror - 1.0).min(s0_full)
            } else {
                (land_y - k * dz).max(mirror - 1.0 - max_depth).min(s0_full)
            };
            // A crossing river can already have cut a deeper channel.
            let bed = if cut > 0.0 { bed.min(surface) } else { bed };
            height.surface_y = bed.max(h.min_y);
            height.bed_y = height.surface_y;
            height.water_y = mirror;
            height.water_strength = hit.water_strength;
            height.wet_kind = match hit.kind {
                crate::lake::LakeKind::InlandSea | crate::lake::LakeKind::SeaConnected => {
                    crate::hydrology::SurfaceKind::InlandSea
                }
                crate::lake::LakeKind::Swamp => crate::hydrology::SurfaceKind::Swamp,
                crate::lake::LakeKind::SaltLake => crate::hydrology::SurfaceKind::SaltLake,
                _ => crate::hydrology::SurfaceKind::Lake,
            };
            height.offset = (height.surface_y - SURFACE_BASE) / OFFSET_SCALE;
            return height;
        }
    }
    if cut > 0.0 {
        return height;
    }
    // ВО8: Плайя (DryBasin) — сухая котловина в сухой зоне. Выравниваем дно
    // до min(S0, нижний узел + 1), без воды. Песок с пятнами calcite.
    if let Some(hit) = water
        .lakes
        .shore_hit
        .filter(|h| h.inside && matches!(h.kind, crate::lake::LakeKind::DryBasin))
    {
        // Flatten the bottom to the lowest node level or S0, whichever is lower
        let flat_bottom = hit.level_blocks.map(|l| l.min(s0_full)).unwrap_or(s0_full);
        height.surface_y = flat_bottom.min(s0_full).max(params.height.min_y);
        height.bed_y = height.surface_y;
        height.water_y = SEA_LEVEL;
        height.water_strength = 0.0;
        height.wet_kind = crate::hydrology::SurfaceKind::DryBasin;
        height.offset = (height.surface_y - SURFACE_BASE) / OFFSET_SCALE;
        return height;
    }
    // Вода не выбрала колонку: добивка берега как в R2 (≤ `bank_raise_max_blocks`).
    raise_bank(height, water, params, 0.0)
}

/// W2 (`v1-dev-w2`): итоговая высота собирается вверх от долин по гладкой
/// макро-основе. В русле — дно ниже зеркала `W`; за кромкой — плавный каркас
/// долины по её типу с ограниченным радиусом; локальная детализация
/// (`detail_dy`) равна нулю у русла/поймы и плавно растёт до 1 к водоразделам.
/// Искусственные полки `raise_bank`/`protect_floor` здесь не применяются.
#[allow(clippy::too_many_lines)]
pub fn with_water_w2(
    s0_smooth: HeightSample,
    detail_dy: f64,
    water: &HydrologySample,
    params: &Params,
    sample_pos: Option<(u64, f64, f64)>,
) -> HeightSample {
    let w = &params.water;
    let h = &params.height;
    let l = params.block.l_blocks;
    let sea = SEA_LEVEL;
    let land_y = s0_smooth.surface_y;
    let s0_full = land_y + detail_dy;
    let scientific = matches!(params.mode, crate::mode::Mode::Scientific);
    let depth_max = if scientific { 8.0 } else { 5.0 };
    let has_high_lake = water
        .lakes
        .water_hit
        .is_some_and(|hit| hit.inside && hit.level_blocks.is_some_and(|level| level > sea));
    let natural_ocean = land_y <= sea - 1.5 && !has_high_lake;
    let estuary = water.estuary.clamp(0.0, 1.0);
    let mut best: Option<(f64, f64, f64, FlowClass)> = None;
    let mut best_key = f64::INFINITY;
    let mut best_from_wadi = false;
    let mut d_wet_min = f64::INFINITY;
    for hit in water
        .channels
        .nearest
        .iter()
        .chain(water.channels.extra.iter())
    {
        let is_wadi = hit.reach_kind == crate::channel::ReachKind::Wadi;
        if is_wadi {
            let w_blocks = (hit.core_l * l).max(1.0);
            let half = 0.5 * w_blocks;
            let d_abs = hit.distance_l * l;
            if d_abs <= half + 6.0 {
                let candidate = if d_abs <= half {
                    (s0_full - 2.0).max(h.min_y)
                } else {
                    (s0_full - 2.0 + (d_abs - half) / 3.0)
                        .min(s0_full)
                        .max(h.min_y)
                };
                if best.is_none() || (best_from_wadi && candidate < best_key) {
                    best_key = candidate;
                    best_from_wadi = true;
                    best = Some((candidate, SEA_LEVEL, 0.0, FlowClass::Calm));
                }
            }
            continue;
        }
        let Some(level) = hit.level_blocks else {
            continue;
        };
        if land_y < sea && level > sea {
            continue;
        }
        let w_blocks = (hit.core_l * l).max(1.0);
        let braided = hit.valley_class == crate::water_profile::ValleyClass::Braided;
        let half = if braided {
            1.25 * w_blocks
        } else {
            0.5 * w_blocks * (1.0 + estuary)
        };
        let d_abs = hit.distance_l * l;
        if d_abs - half < d_wet_min {
            d_wet_min = d_abs - half;
        }
        let bend = hit.bank_bend();
        let bank_edge = half + 2.0 + hit.bar_width(l);
        let fp = w.floodplain_w[hit.valley_class.table_index()] * w_blocks * (1. + bend.min(0.));
        let reach = (w.w2_reach_w * w_blocks + w.w2_reach_extra_blocks)
            .max(bank_edge + fp + 2.0);
        if d_abs > reach {
            continue;
        }
        let t_out = if d_abs <= bank_edge {
            0.0
        } else {
            ((d_abs - bank_edge) / (reach - bank_edge).max(1.0)).clamp(0.0, 1.0)
        };
        let w_detail = smoothstep(0.0, 1.0, t_out);
        let base_surface = land_y + detail_dy * w_detail;
        let guard_step = hit.flow_class != FlowClass::Calm || hit.near_step;
        let bank_level = if guard_step { level } else { level - 1.0 };
        let candidate = if d_abs <= half {
            if braided {
                let bar = if let Some((seed, x, z)) = sample_pos {
                    let n = crate::noise::fbm2_unit(
                        crate::seed::subseed(seed, "water.braided.bar"),
                        x / 10.0,
                        z / 10.0,
                        1.0,
                        2,
                        0.5,
                    );
                    d_abs <= 0.78 * half && n > 0.25
                } else {
                    let phase = (hit.along * 12.0 / w_blocks.max(1.0)).fract();
                    let cross = (d_abs / w_blocks.max(1.0)).fract();
                    phase < 0.45 && (cross < 0.18 || cross > 0.82)
                };
                if bar {
                    (level + 1.0).min(s0_full)
                } else {
                    (level - 2.0).max(h.min_y)
                }
            } else if hit.delta_strength > 0.0 {
                let depth = hit.depth_blocks.clamp(2.0, depth_max);
                let shape = (1.0 - (d_abs / half.max(1.0)).powi(2)).max(0.45);
                (level - depth * shape).max(h.min_y).min(level - 2.0)
            } else {
                let depth = hit.depth_blocks.clamp(1.0, depth_max);
                let shape = (1.0 - (d_abs / half.max(0.5)).powi(2)).max(0.35);
                let base = level - depth * shape;
                if let Some((seed, x, z)) = sample_pos {
                    let n = crate::noise::fbm2_unit(
                        crate::seed::subseed(seed, "water.river.bed"),
                        x / 12.0,
                        z / 12.0,
                        1.0,
                        2,
                        0.5,
                    )
                    .clamp(-1.0, 1.0);
                    let carved = (depth * shape + n).clamp(1.0, depth_max);
                    (level - carved).max(h.min_y).min(level - 1.0)
                } else {
                    base
                }
            }
        } else if d_abs <= bank_edge {
            bank_level
        } else {
            let x = d_abs - bank_edge;
            let frame = match hit.valley_class {
                crate::water_profile::ValleyClass::Canyon => {
                    let every = w.canyon_step_every.max(1e-6);
                    let steps = (x / every).max(0.0);
                    let k = steps.floor();
                    let frac = steps - k;
                    if k < 1.0 {
                        let t = smoothstep(0.0, 1.0, steps.clamp(0.0, 1.0));
                        lerp(level, level + 1.0 + w.canyon_step_blocks, t)
                    } else {
                        let lo = level + 1.0 + w.canyon_step_blocks * k;
                        lerp(lo, lo + w.canyon_step_blocks, smoothstep(0.0, 1.0, frac))
                    }
                }
                crate::water_profile::ValleyClass::GlacialU => {
                    if x <= 16.0 {
                        level + 1.0 + x * x / 8.0
                    } else {
                        level + 1.0 + 16.0 * 16.0 / 8.0 + 4.0 * (x - 16.0)
                    }
                }
                crate::water_profile::ValleyClass::MountainV => level + 1.0 + 1.1 * x,
                crate::water_profile::ValleyClass::Upland => level + 0.6 * x,
                crate::water_profile::ValleyClass::Braided => level + 0.12 * x,
                crate::water_profile::ValleyClass::Plain => level + 0.22 * x,
            };
            lerp(frame, base_surface, smoothstep(0.55, 1.0, t_out))
        };
        let final_y = candidate.min(base_surface);
        let candidate_key = final_y;
        let strength = if d_abs <= half { 1.0 } else { 0.0 };
        if best_from_wadi || candidate_key < best_key {
            best_key = candidate_key;
            best_from_wadi = false;
            best = Some((final_y, level, strength, hit.flow_class));
        }
    }
    let lake_edge = water
        .lakes
        .water_hit
        .or(water.lakes.shore_hit)
        .filter(|hit| hit.kind.has_water())
        .map(|hit| {
            if hit.inside {
                0.0
            } else {
                hit.distance_l * l - w.lake_calm_pad_blocks
            }
        });
    let calm_d = d_wet_min.min(lake_edge.unwrap_or(f64::INFINITY));
    let dry_basin_near = params.version.is_water_update()
        && water.lakes.shore_hit.or(water.lakes.water_hit)
            .is_some_and(|hit| hit.kind == crate::lake::LakeKind::DryBasin);
    let calm = if dry_basin_near {
        1.0
    } else if calm_d <= 0.0 || water.water > 0.0 {
        0.0
    } else if calm_d.is_finite() {
        smoothstep(w.calm_blocks[0], w.calm_blocks[1], calm_d)
    } else {
        1.0
    };
    let mut surface = best.map_or(s0_full, |b| b.0).min(s0_full);
    let mut water_y = sea;
    let mut cut = 0.0_f64;
    let mut river_flow = Default::default();
    if let Some((v_y, mirror, strength, flow)) = best {
        if !natural_ocean && v_y < mirror && strength >= 1.0 {
            cut = strength;
            water_y = mirror;
            river_flow = flow;
            surface = surface.min(s0_full);
        }
    }
    let mut height = HeightSample {
        surface_y: surface,
        water_y,
        bed_y: surface,
        water_strength: cut,
        river_flow,
        wet_kind: if cut > 0.0 {
            crate::hydrology::SurfaceKind::River
        } else {
            crate::hydrology::SurfaceKind::Land
        },
        calm: clamp01(calm.min(s0_smooth.calm)),
        ..s0_smooth
    };
    height.offset = (surface - SURFACE_BASE) / OFFSET_SCALE;
    if natural_ocean {
        return height;
    }
    if let Some(hit) = water.lakes.water_hit.filter(|hit| hit.inside) {
        if let Some(mirror) = hit.level_blocks.filter(|level| land_y < *level) {
            let (k, max_depth) =
                if hit.rift || hit.body == crate::water_profile::WaterBody::RiftLake {
                    (1.5, if scientific { 40. } else { 24. })
                } else if hit.body == crate::water_profile::WaterBody::GlacialLake {
                    (1.0, if scientific { 20. } else { 12. })
                } else if hit.kind == crate::lake::LakeKind::InlandSea {
                    (0.5, if scientific { 24. } else { 16. })
                } else {
                    (0.5, if scientific { 12. } else { 8. })
                };
            let dz = mirror - land_y;
            let bed = if dz <= 1.0 {
                (mirror - 1.0).min(s0_full)
            } else {
                (land_y - k * dz).max(mirror - 1.0 - max_depth).min(s0_full)
            };
            let bed = if cut > 0.0 { bed.min(surface) } else { bed };
            height.surface_y = bed.max(h.min_y);
            height.bed_y = height.surface_y;
            height.water_y = mirror;
            height.water_strength = hit.water_strength;
            height.wet_kind = match hit.kind {
                crate::lake::LakeKind::InlandSea | crate::lake::LakeKind::SeaConnected => {
                    crate::hydrology::SurfaceKind::InlandSea
                }
                crate::lake::LakeKind::Swamp => crate::hydrology::SurfaceKind::Swamp,
                crate::lake::LakeKind::SaltLake => crate::hydrology::SurfaceKind::SaltLake,
                _ => crate::hydrology::SurfaceKind::Lake,
            };
            height.offset = (height.surface_y - SURFACE_BASE) / OFFSET_SCALE;
            return height;
        }
    }
    if cut > 0.0 {
        return height;
    }
    if let Some(hit) = water
        .lakes
        .shore_hit
        .filter(|h| h.inside && matches!(h.kind, crate::lake::LakeKind::DryBasin))
    {
        let flat_bottom = hit.level_blocks.map(|l| l.min(s0_full)).unwrap_or(s0_full);
        height.surface_y = flat_bottom.min(s0_full).max(params.height.min_y);
        height.bed_y = height.surface_y;
        height.water_y = SEA_LEVEL;
        height.water_strength = 0.0;
        height.wet_kind = crate::hydrology::SurfaceKind::DryBasin;
        height.offset = (height.surface_y - SURFACE_BASE) / OFFSET_SCALE;
        return height;
    }
    height
}

/// ВО7-1 (§7.4): болото выше моря — кочки вровень с водой `min(S0, L)` и
/// окна воды по 2D-шуму (λ 12 / 16 блоков) глубиной `D = 1..2` (`min(S0, L - 1 - D)`).
/// Поверхность внутри контура только опускается; доля воды — 35–55 %.
pub(crate) fn swamp_hummocks_w(
    mut height: HeightSample,
    s0_macro_y: f64,
    x: f64,
    z: f64,
    seed: u64,
    water: &HydrologySample,
    params: &Params,
) -> HeightSample {
    let Some(hit) = water
        .lakes
        .water_hit
        .filter(|h| h.inside && h.kind == crate::lake::LakeKind::Swamp)
    else {
        return height;
    };
    let Some(level) = hit
        .level_blocks
        .filter(|level| *level > SEA_LEVEL && s0_macro_y < *level)
    else {
        return height;
    };
    let scientific = params.mode == crate::Mode::Scientific;
    let lambda = if scientific { 16.0 } else { 12.0 };
    let noise = crate::noise::fbm2_unit(
        crate::seed::subseed(seed, "water.swamp.pool"),
        x / lambda,
        z / lambda,
        1.0,
        2,
        0.5,
    );
    // Симметричный fbm2_unit около 0; порог -0.10 даёт ~45 % окон воды (цель 35–55 %).
    // В глубоких точках и в прорезанном через болото речном русле
    // (`s0_macro_y < level - 1.4 || height.surface_y < level - 1.4`) сухую кочку
    // не ставим — иначе она либо провалится ниже зеркала, либо перегородит реку.
    const POOL_THRESHOLD: f64 = -0.10;
    if noise < POOL_THRESHOLD || s0_macro_y < level - 1.4 || height.surface_y < level - 1.4 {
        let depth = 1.0 + ((POOL_THRESHOLD - noise).max(0.0) / 0.90).clamp(0.0, 1.0);
        let bed = s0_macro_y.min(level - 1.0 - depth).max(params.height.min_y);
        height.surface_y = bed;
        height.bed_y = bed;
        height.water_y = level;
        height.water_strength = hit.water_strength;
        height.wet_kind = crate::hydrology::SurfaceKind::Swamp;
    } else {
        let hummock = s0_macro_y.min(level).max(params.height.min_y);
        height.surface_y = hummock;
        height.bed_y = hummock;
        height.water_y = SEA_LEVEL;
        height.water_strength = 0.0;
        height.wet_kind = crate::hydrology::SurfaceKind::Land;
    }
    height.offset = (height.surface_y - SURFACE_BASE) / OFFSET_SCALE;
    height
}

/// §6.4: a wet-zone beach is an exterior cut, not a ring of filled blocks.
/// It cannot raise natural low terrain or replace an overlapping riverbed.
pub(crate) fn lake_beach_w(
    mut height: HeightSample,
    water: &HydrologySample,
    wet_zone: bool,
    params: &Params,
) -> HeightSample {
    if !wet_zone || height.water_strength > 0.0 {
        return height;
    }
    if let Some(hit) = water.lakes.shore_hit.filter(|h| {
        !h.inside
            && !h.rift
            && h.kind == crate::lake::LakeKind::Lake
            && h.body == crate::water_profile::WaterBody::Lake
    }) {
        let distance = hit.distance_l * params.block.l_blocks;
        if let Some(level) = hit
            .level_blocks
            .filter(|_| distance <= params.water.beach_blocks)
        {
            let bank = level + (0.5 * distance).ceil();
            if bank < height.surface_y {
                height.surface_y = bank;
                height.bed_y = bank;
                height.offset = (bank - SURFACE_BASE) / OFFSET_SCALE;
            }
        }
    }
    height
}

pub fn validate(params: &Params) -> Result<(), &'static str> {
    let h = &params.height;
    let increasing = |xs: &[f64]| xs.windows(2).all(|w| w[0].is_finite() && w[1] > w[0]);
    if !increasing(&h.e_knots) || !increasing(&h.pv_knots) || !increasing(&h.ocean_c) {
        return Err("height: узлы таблиц должны строго возрастать");
    }
    if h.land_y.iter().flatten().any(|v| !v.is_finite())
        || h.ocean_y.iter().any(|v| !v.is_finite())
        || h.factor
            .iter()
            .any(|v| !v.is_finite() || !(0.5..=6.5).contains(v))
        || h.jaggedness
            .iter()
            .any(|v| !v.is_finite() || !(0.0..=1.0).contains(v))
    {
        return Err("height: таблицы высот/factor/jaggedness должны быть конечными");
    }
    if !h.coast_width_c.is_finite()
        || h.coast_width_c <= 0.0
        || !h.shore_width_blocks.is_finite()
        || h.shore_width_blocks < 0.0
        || !h.shore_cliff_e.is_finite()
        || !(-1.0..=1.0).contains(&h.shore_cliff_e)
        || !h.e_gain_blocks_per_km.is_finite()
        || !h.e_gain_base_km.is_finite()
        || h.e_gain_base_km < 0.0
        || h.micro_amp_blocks
            .iter()
            .any(|v| !v.is_finite() || *v < 0.0)
        || !h.micro_lambda_blocks.is_finite()
        || h.micro_lambda_blocks <= 0.0
        || !h.micro_low_y.is_finite()
        || !h.micro_high_y.is_finite()
        || h.micro_high_y <= h.micro_low_y
        || !h.cold_jagged_gain.is_finite()
        || !(0.0..=1.0).contains(&h.cold_jagged_gain)
        || !h.warm_jagged_drop.is_finite()
        || !(0.0..=1.0).contains(&h.warm_jagged_drop)
        || !h.min_y.is_finite()
        || !h.max_y.is_finite()
        || h.min_y >= h.max_y
        || !h.water_km_to_blocks.is_finite()
        || h.water_km_to_blocks <= 0.0
        || !h.lake_depth_max_blocks.is_finite()
        || h.lake_depth_max_blocks < 1.0
        || !h.bank_raise_blocks.is_finite()
        || !(0.0..=256.0).contains(&h.bank_raise_blocks)
        || !h.bank_raise_max_blocks.is_finite()
        || !(0.0..=256.0).contains(&h.bank_raise_max_blocks)
    {
        return Err("height: переход берега/вертикальный масштаб/пределы некорректны");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mode::Mode;
    use crate::version::GenVersion;

    fn params(mode: Mode) -> Params {
        Params::defaults(GenVersion::V1Dev, mode)
    }

    /// R2 (§4): уровень воды считается от сухой поверхности, вырез только вниз.
    fn params_r2(mode: Mode) -> Params {
        Params::defaults(GenVersion::V1DevR2, mode)
    }

    fn channel_level(
        mirror_y: f64,
        depth_blocks: f64,
        level: Option<f64>,
    ) -> crate::channel::ChannelHit {
        let mut hit = channel_hit(mirror_y, depth_blocks);
        hit.level_blocks = level;
        hit
    }

    fn params_w(mode: Mode) -> Params {
        Params::defaults(GenVersion::V1DevW, mode)
    }

    fn w_hit(
        core_blocks: f64,
        distance_blocks: f64,
        level: f64,
        class: crate::water_profile::ValleyClass,
        gp: f64,
    ) -> crate::channel::ChannelHit {
        let l = Mode::Gameplay.l_blocks();
        let mut hit = channel_level(70.0, 2.0, Some(level));
        hit.core_l = core_blocks / l;
        hit.distance_l = distance_blocks / l;
        hit.valley_class = class;
        hit.gp = gp;
        hit
    }

    fn s0(surface_y: f64) -> HeightSample {
        HeightSample {
            surface_y,
            offset: (surface_y - SURFACE_BASE) / OFFSET_SCALE,
            bed_y: surface_y,
            ..HeightSample::default()
        }
    }

    #[test]
    fn w_core_cuts_parabolic_bed_below_level() {
        let p = params_w(Mode::Gameplay);
        let mut hydro = HydrologySample::default();
        // Ядро w=8: d=0 → дно на depth ниже зеркала; d=2 → на 0,75·depth.
        hydro.channels.nearest = Some(w_hit(
            8.0,
            0.0,
            70.0,
            crate::water_profile::ValleyClass::Plain,
            0.0,
        ));
        let cut = with_water_w(s0(90.0), 0.0, &hydro, &p);
        assert_eq!(cut.surface_y, 70.0 - 2.0, "параболическое дно ядра");
        assert_eq!(cut.water_y, 70.0);
        assert_eq!(cut.water_strength, 1.0);
        let deep = with_water_w(s0(65.0), 0.0, &hydro, &p);
        assert_eq!(
            (deep.surface_y, deep.bed_y, deep.water_y),
            (65.0, 65.0, 70.0)
        );
        assert_eq!(deep.water_strength, 1.0);
        hydro.channels.nearest = Some(w_hit(
            8.0,
            2.0,
            70.0,
            crate::water_profile::ValleyClass::Plain,
            0.0,
        ));
        let cut = with_water_w(s0(90.0), 0.0, &hydro, &p);
        assert_eq!(cut.surface_y, 70.0 - 2.0 * 0.75, "(2d/w)² = 0,25");
    }

    #[test]
    fn w_river_bank_strip_stays_one_block_above_level_to_prevent_step_spills() {
        let p = params_w(Mode::Gameplay);
        let mut hydro = HydrologySample::default();
        // Река w=4 (half=2, bank_edge=4): d=2.5 — береговая полоса.
        // При естественной суше S0=70 берег режется до level+1=68, а не 67,
        // чтобы соседняя вода на ступень выше (68) не проливалась на берег (п. 2 §4).
        hydro.channels.nearest = Some(w_hit(
            4.0,
            2.5,
            67.0,
            crate::water_profile::ValleyClass::Upland,
            0.0,
        ));
        let cut = with_water_w(s0(70.0), 0.0, &hydro, &p);
        assert_eq!(cut.surface_y, 66.0);
        assert_eq!(cut.water_strength, 0.0);
        // Нехватку добивает raise_bank только вровень с верхним блоком воды
        // (`level - 1 = 66`), а глубокую низину (> 2 бл.) не поднимает.
        let near_low = with_water_w(s0(65.0), 0.0, &hydro, &p);
        assert_eq!(near_low.surface_y, 66.0);
        let far_low = with_water_w(s0(63.0), 0.0, &hydro, &p);
        assert_eq!(far_low.surface_y, 63.0);
    }

    #[test]
    fn w_river_does_not_claim_or_cut_open_ocean_floor() {
        use crate::water_profile::ValleyClass::Plain;
        let p = params_w(Mode::Gameplay);
        let mut hydro = HydrologySample::default();
        // Русло с зеркалом ниже моря и эстуарное расширение на океанской колонке.
        hydro.channels.nearest = Some(w_hit(8.0, 0.0, 58.0, Plain, 0.0));
        hydro.estuary = 1.0;
        let ocean = with_water_w(s0(60.0), 0.0, &hydro, &p);
        assert_eq!(ocean.water_y, SEA_LEVEL);
        assert_eq!(ocean.water_strength, 0.0);
        assert_eq!(ocean.wet_kind, crate::hydrology::SurfaceKind::Land);
        assert_eq!(ocean.surface_y, 60.0);
        // Русло выше моря поверх океанской колонки тоже не поднимает воду.
        hydro.channels.nearest = Some(w_hit(8.0, 0.0, 70.0, Plain, 0.0));
        let raised = with_water_w(s0(60.0), 0.0, &hydro, &p);
        assert_eq!(raised.water_y, SEA_LEVEL);
        assert_eq!(raised.water_strength, 0.0);
        assert_eq!(raised.wet_kind, crate::hydrology::SurfaceKind::Land);
        assert_eq!(raised.surface_y, 60.0);
    }

    #[test]
    fn w_valley_floor_is_cut_to_level_plus_one() {
        let p = params_w(Mode::Gameplay);
        let mut hydro = HydrologySample::default();
        // Равнинная река w=8: fp=3·8=24; до поймы d' ≤ 24 блоков — дно µ +1.
        hydro.channels.nearest = Some(w_hit(
            8.0,
            7.0,
            70.0,
            crate::water_profile::ValleyClass::Plain,
            0.0,
        ));
        let cut = with_water_w(s0(90.0), 7.0, &hydro, &p);
        assert!((69.0..=70.0).contains(&cut.surface_y), "пойма: плавный подъём от level-1 до level, получено {}", cut.surface_y);
        assert_eq!(cut.water_strength, 0.0, "пойма — суша");
        assert_eq!(cut.water_y, SEA_LEVEL);
        // Микробугры у воды гаснут: gate=0 (d_floor < 0).
        assert_eq!(cut.offset, (cut.surface_y - SURFACE_BASE) / OFFSET_SCALE);
    }

    #[test]
    fn w_calm_hugs_the_wet_channel_and_ramps_out() {
        let p = params_w(Mode::Gameplay);
        let dry = with_water_w(s0(90.0), 0.0, &HydrologySample::default(), &p);
        assert_eq!(dry.calm, 1.0, "вне воды 3D-шум ванили не трогаем");
        let mut hydro = HydrologySample::default();
        // ВО2 (Блок 2): маска `calm` считается от края мокрого русла
        // (`d_abs − half`), а не от края всей поймы. w=8 → half=4.
        // В русле и у самого уреза (d − half ≤ 1.5) шум погашен...
        hydro.channels.nearest = Some(w_hit(
            8.0,
            4.0,
            70.0,
            crate::water_profile::ValleyClass::Plain,
            0.0,
        ));
        assert_eq!(
            with_water_w(s0(90.0), 0.0, &hydro, &p).calm,
            0.0,
            "край русла гасит шум полностью"
        );
        // ...на расстоянии 6 блоков от воды он снова полный: склон долины
        // живой и не даёт гладких лесенок.
        hydro.channels.nearest = Some(w_hit(
            8.0,
            4.0 + 6.0,
            70.0,
            crate::water_profile::ValleyClass::Plain,
            0.0,
        ));
        assert_eq!(
            with_water_w(s0(90.0), 0.0, &hydro, &p).calm,
            1.0,
            "за 6 блоками от края русла шум полный"
        );
        // Пойма шириной 24 блока шум уже не глушит (calm_d = d − half).
        hydro.channels.nearest = Some(w_hit(
            8.0,
            7.0,
            70.0,
            crate::water_profile::ValleyClass::Plain,
            0.0,
        ));
        let valley = with_water_w(s0(90.0), 0.0, &hydro, &p);
        assert!(
            valley.calm > 0.0 && valley.calm < 1.0,
            "пойма приглушает, но не глушает: {}",
            valley.calm
        );
    }

    #[test]
    fn w_bend_builds_a_bar_only_on_the_inside_and_terraces_a_high_wall() {
        use crate::water_profile::ValleyClass::Plain;
        let p = params_w(Mode::Gameplay);
        let mut hydro = HydrologySample::default();
        let mut hit = w_hit(8., 9., 80., Plain, 0.);
        hit.bend = 1.;
        let sample = |hydro: &mut HydrologySample, hit| {
            hydro.channels.nearest = Some(hit);
            with_water_w(s0(150.), 0., hydro, &p).surface_y
        };
        let inside = sample(&mut hydro, hit);
        hit.side = -1.;
        let outside = sample(&mut hydro, hit);
        assert!(inside < outside, "inside={inside}, outside={outside}");
        hit.bend = 0.;
        hit.gp = 120.;
        let fp = p.water.floodplain_w[Plain.table_index()] * 8.;
        let slope = ((hit.gp - 81.) / p.water.wall_reach_blocks)
            .max(p.water.wall_slope[Plain.table_index()]);
        let start = p.water.terrace_height_blocks / slope;
        for extra in [0.2, 0.8] {
            hit.distance_l =
                (6. + fp + start + extra * p.water.terrace_width_blocks) / p.block.l_blocks;
            assert_eq!(sample(&mut hydro, hit), 80. + p.water.terrace_height_blocks);
        }
    }
    #[test]
    fn w_canyon_walls_step_up() {
        let p = params_w(Mode::Gameplay);
        let mut hydro = HydrologySample::default();
        // Каньон: fp = 0,5·w = 4 блока; d' = 6 → x = 2 → 1 + 6·ceil(2/2) = 7.
        hydro.channels.nearest = Some(w_hit(
            8.0,
            4.0 + 2.0 + 6.0,
            70.0,
            crate::water_profile::ValleyClass::Canyon,
            90.0,
        ));
        let cut = with_water_w(s0(200.0), 0.0, &hydro, &p);
        assert_eq!(cut.surface_y, 70.0 + 1.0 + 6.0 * (2.0_f64 / 2.0).ceil());
    }

    #[test]
    fn w_micro_gate_smooths_out_far_from_water() {
        let p = params_w(Mode::Gameplay);
        let hydro_dry = HydrologySample::default(); // канала нет: gate = 1
        let cut = with_water_w(s0(90.0), 7.0, &hydro_dry, &p);
        assert_eq!(cut.surface_y, 97.0);
        let mut hydro = HydrologySample::default();
        hydro.channels.nearest = Some(w_hit(
            8.0,
            7.0,
            70.0,
            crate::water_profile::ValleyClass::Plain,
            0.0,
        ));
        // Рядом с руслом (d_floor < 0) микробугры выключены, поверхность
        // выравнивается плавной поймой (level-1..level).
        let cut = with_water_w(s0(90.0), 7.0, &hydro, &p);
        assert!((69.0..=70.0).contains(&cut.surface_y), "{}", cut.surface_y);
    }

    fn lake_level(level_km: f64, max_depth_km: f64, level: Option<f64>) -> crate::lake::LakeHit {
        let mut hit = lake_hit(level_km, max_depth_km);
        hit.level_blocks = level;
        hit
    }

    #[test]
    fn r2_river_takes_level_from_banks_and_cuts_only_down() {
        let p = params_r2(Mode::Gameplay);
        let mut hydro = HydrologySample::default();
        hydro.channels.core = 1.0;
        hydro.channels.bank = 1.0;
        hydro.channels.nearest = Some(channel_level(120.0, 2.0, Some(80.0)));
        // Суша 79 при зеркале 80 и глубине 2: вырез опускает дно до 78,
        // но не выше суши (79) и не выше зеркала минус блок.
        let cut = with_water(base_at(79.0), &hydro, &p);
        assert_eq!(
            cut.water_y, 80.0,
            "уровень взят от берегов, а не из километров"
        );
        assert!(
            cut.surface_y <= 79.0,
            "дно {:?} не ниже зеркала",
            cut.surface_y
        );
        assert!(cut.surface_y <= 79.0, "вырез поднял рельеф");
        // Суша 90 выше зеркала 80: колонка остаётся сушей (§4, п. 3).
        let high = with_water(base_at(90.0), &hydro, &p);
        assert_eq!(high.water_strength, 0.0, "вода встала над сушей");
        assert_eq!(high.surface_y, 90.0);
    }

    /// §4, п. 3: река не выкапывает каньон под зеркало, которого на
    /// поверхности нет. Суша 90, зеркало 62 — разница 28 блоков, это не
    /// русло: колонка остаётся сушей, уровень считается ошибкой, а не вырезом.
    #[test]
    fn r2_river_does_not_dig_a_canyon_to_the_mirror() {
        let p = params_r2(Mode::Gameplay);
        let mut hydro = HydrologySample::default();
        hydro.channels.core = 1.0;
        hydro.channels.bank = 1.0;
        hydro.channels.nearest = Some(channel_level(120.0, 2.0, Some(62.0)));
        let column = with_water(base_at(90.0), &hydro, &p);
        assert_eq!(column.water_strength, 0.0, "вырыт каньон под зеркало");
        assert_eq!(column.surface_y, 90.0);
        // Суша 70 при зеркале 71 и глубине 2: дно 69, вода стоит.
        hydro.channels.nearest = Some(channel_level(120.0, 2.0, Some(71.0)));
        let shallow = with_water(base_at(70.0), &hydro, &p);
        assert_eq!(shallow.water_y, 71.0);
        assert!(shallow.surface_y <= 70.0, "дно {:?}", shallow.surface_y);
    }

    #[test]
    fn r2_without_surface_level_gives_no_water_above_sea() {
        let p = params_r2(Mode::Gameplay);
        let mut hydro = HydrologySample::default();
        hydro.channels.core = 1.0;
        hydro.channels.bank = 1.0;
        hydro.channels.nearest = Some(channel_level(120.0, 2.0, None));
        let out = with_water(base_at(100.0), &hydro, &p);
        assert_eq!(out.water_strength, 0.0);
        assert_eq!(out.surface_y, 100.0);
        assert_eq!(out.water_y, SEA_LEVEL);
    }

    /// Игровой тест 2026-11-19: русло на уровне моря (берег 63,5, уровня
    /// R2 нет) режется как в v1-dev, иначе в игре вместо реки лужи.
    #[test]
    fn r2_sea_level_river_is_cut_below_vanilla_water() {
        let p = params_r2(Mode::Gameplay);
        let mut hydro = HydrologySample::default();
        hydro.channels.core = 1.0;
        hydro.channels.bank = 1.0;
        hydro.channels.nearest = Some(channel_level(63.0, 1.93, None));
        for land in [63.5, 63.9] {
            let out = with_water(base_at(land), &hydro, &p);
            assert!(out.water_strength > 0.0, "суша {land}: русло не вырезано");
            assert!(
                out.surface_y < SEA_LEVEL - 1.0,
                "суша {land}: дно {} выше воды игры (y 62)",
                out.surface_y
            );
            assert!(
                out.water_y <= SEA_LEVEL,
                "уровень {} выше моря",
                out.water_y
            );
            assert!(out.surface_y >= land - 3.0, "каньон: {}", out.surface_y);
        }
    }

    /// Игровой тест 2026-11-19, сид 42 (-6497, -2222): уровень сегмента 74
    /// над сушей 60 давал пласт воды над пустотой. Такая колонка — водопад:
    /// воды R2 нет, уровень берётся у моря.
    #[test]
    fn r2_level_far_above_land_is_a_fall_not_a_river() {
        let p = params_r2(Mode::Gameplay);
        let mut hydro = HydrologySample::default();
        hydro.channels.core = 1.0;
        hydro.channels.bank = 1.0;
        hydro.channels.nearest = Some(channel_level(120.0, 2.0, Some(74.0)));
        let out = with_water(base_at(60.0), &hydro, &p);
        assert!(
            out.water_y <= SEA_LEVEL,
            "вода {} над сушей 60",
            out.water_y
        );
        assert!(out.surface_y <= 60.0);
        // Уровень на 2 блока выше суши — ещё русло.
        let near = with_water(base_at(72.0), &hydro, &p);
        assert_eq!(near.water_y, 74.0);
    }

    #[test]
    fn r2_lake_keeps_columns_above_the_mirror_as_land() {
        let p = params_r2(Mode::Gameplay);
        let mut hydro = HydrologySample::default();
        hydro.lakes.water_hit = Some(lake_level(0.5, 0.05, Some(90.0)));
        // Остров внутри контура: суша выше зеркала — остаётся сушей.
        let island = with_water(base_at(95.0), &hydro, &p);
        assert_eq!(island.water_strength, 0.0);
        assert_eq!(island.surface_y, 95.0);
        // Котловина: дно ниже зеркала и ниже исходной поверхности.
        let basin = with_water(base_at(88.0), &hydro, &p);
        assert_eq!(basin.water_y, 90.0);
        assert!(basin.surface_y <= 89.0);
        assert!(basin.surface_y <= 88.0);
    }

    #[test]
    fn w_beach_cuts_only_the_outer_wet_zone_band() {
        let p = Params::defaults(GenVersion::V1DevW, Mode::Gameplay);
        let mut hit = lake_level(1.0, 0.5, Some(80.0));
        hit.inside = false;
        let at = |mut h: crate::lake::LakeHit, d, wet| {
            h.distance_l = d / p.block.l_blocks;
            let mut water = HydrologySample::default();
            water.lakes.shore_hit = Some(h);
            lake_beach_w(base_at(90.0), &water, wet, &p).surface_y
        };
        assert_eq!(at(hit, 2.0, true), 81.0);
        assert_eq!(at(hit, 3.0, true), 82.0);
        assert_eq!(at(hit, 4.0, true), 90.0);
        assert_eq!(at(hit, 1.0, false), 90.0);
        hit.rift = true;
        assert_eq!(at(hit, 1.0, true), 90.0);
    }

    #[test]
    fn w_river_crossing_a_dry_lake_island_keeps_river_identity() {
        use crate::hydrology::SurfaceKind;
        let p = Params::defaults(GenVersion::V1DevW, Mode::Gameplay);
        let mut water = HydrologySample {
            kind: SurfaceKind::Lake,
            ..Default::default()
        };
        water.channels.nearest = Some(w_hit(
            8.0,
            0.0,
            SEA_LEVEL,
            crate::water_profile::ValleyClass::Plain,
            0.0,
        ));
        water.lakes.water_hit = Some(lake_level(1.0, 0.5, Some(85.0)));
        let island = with_water_w(base_at(86.0), 0.0, &water, &p);
        assert_eq!(island.wet_kind, SurfaceKind::River);
        assert_eq!(island.water_y, SEA_LEVEL);
        assert!(island.bed_y < SEA_LEVEL);
        assert_eq!(
            with_water_w(base_at(80.0), 0.0, &water, &p).wet_kind,
            SurfaceKind::Lake
        );
    }

    #[test]
    fn w_lake_uses_local_s0_for_shallows_islands_and_depth_cap() {
        let p = Params::defaults(GenVersion::V1DevW, Mode::Gameplay);
        let mut water = HydrologySample::default();
        water.lakes.water_hit = Some(lake_level(1.0, 0.5, Some(90.0)));
        let at = |y| with_water_w(base_at(y), 4.0, &water, &p);
        assert_eq!(at(91.0).water_strength, 0.0);
        assert_eq!(at(89.8).bed_y, 89.0);
        assert_eq!(at(88.0).bed_y, 87.0);
        // Дополнительный вырез ограничен глубиной D_max (90 − 1 − 8 = 81)...
        assert_eq!(at(82.0).bed_y, 81.0);
        // ...но дно озера никогда не засыпает естественную котловину выше S0 (§4 п. 5).
        assert_eq!(at(60.0).bed_y, 64.0);
        let neg_micro = with_water_w(base_at(89.5), -4.0, &water, &p);
        assert_eq!(neg_micro.bed_y, 85.5);
    }

    #[test]
    fn r2_bank_fill_is_only_a_two_block_top_up() {
        let p = params_r2(Mode::Gameplay);
        let mut hydro = HydrologySample::default();
        hydro.channels.nearest = Some(channel_level(0.0, 2.0, Some(80.0)));
        // Нехватка 1 блок — добивка; 3 блока — уже ошибка уровня, не берега.
        let near = with_water(base_at(79.0), &hydro, &p);
        assert_eq!(near.surface_y, 80.0, "нехватку в блок берег не добрал");
        let far = with_water(base_at(77.0), &hydro, &p);
        assert_eq!(far.surface_y, 77.0, "берег поднят больше чем на 2 блока");
    }

    #[test]
    fn ocean_is_below_sea_and_land_is_above() {
        let p = params(Mode::Gameplay);
        let sea = sample(-0.6, 0.3, 0.0, -2.0, 0.0, 0.0, &p);
        let land = sample(0.4, 0.3, 0.0, 0.5, 0.0, 0.0, &p);
        assert!(sea.surface_y < SEA_LEVEL, "океан {:?}", sea);
        assert!(land.surface_y > SEA_LEVEL, "суша {:?}", land);
    }

    #[test]
    fn negative_pv_cuts_a_plateau_valley() {
        let p = params(Mode::Gameplay);
        let valley = sample(0.4, -0.3, -1.0, 0.5, 0.0, 0.0, &p);
        let peak = sample(0.4, -0.3, 1.0, 0.5, 0.0, 0.0, &p);
        assert!(valley.surface_y < peak.surface_y - 20.0);
        // Д-057: дно долины плато стоит у уровня русла (вариант B), а не
        // уходит каньоном под море.
        assert!(
            (SEA_LEVEL..70.0).contains(&valley.surface_y),
            "долина плато {:?}",
            valley
        );
    }

    #[test]
    fn scientific_mode_adds_real_macro_elevation() {
        let p = params(Mode::Scientific);
        let low = sample(0.4, -0.5, 0.3, 0.0, 0.0, 0.0, &p);
        let high = sample(0.4, -0.5, 0.3, 2.0, 0.0, 0.0, &p);
        assert!(high.surface_y > low.surface_y + 20.0);
        let game = params(Mode::Gameplay);
        let a = sample(0.4, -0.5, 0.3, 0.0, 0.0, 0.0, &game);
        let b = sample(0.4, -0.5, 0.3, 2.0, 0.0, 0.0, &game);
        assert_eq!(a.surface_y.to_bits(), b.surface_y.to_bits());
    }

    #[test]
    fn cold_mountains_are_jaggeder_than_warm_and_fields_are_bounded() {
        let p = params(Mode::Gameplay);
        let cold = sample(0.4, -0.9, 0.7, 1.0, 1.0, 0.0, &p);
        let warm = sample(0.4, -0.9, 0.7, 1.0, 0.0, 1.0, &p);
        assert!(cold.jaggedness > warm.jaggedness);
        for k in 0..200 {
            let t = k as f64 / 199.0;
            let s = sample(
                -1.0 + 2.0 * t,
                -1.0 + 2.0 * t,
                -1.0 + 2.0 * t,
                -4.0 + 8.0 * t,
                t,
                1.0 - t,
                &p,
            );
            assert!(s.surface_y.is_finite());
            assert!((p.height.min_y..=p.height.max_y).contains(&s.surface_y));
            assert!((0.5..=6.5).contains(&s.factor));
            assert!((0.0..=1.0).contains(&s.jaggedness));
            assert_eq!(
                s.offset.to_bits(),
                ((s.surface_y - SURFACE_BASE) / OFFSET_SCALE).to_bits()
            );
        }
    }

    #[test]
    fn offset_matches_game_depth_formula() {
        // К2: в игре глубина на высоте y равна (1 − y/128) + offset.
        // На y=80 градиент равен 0,375, поэтому глубина = 0,375 + offset,
        // а поверхность (глубина 0) лежит ровно на surface_y.
        let p = params(Mode::Gameplay);
        for k in 0..200 {
            let t = k as f64 / 199.0;
            let s = sample(
                -1.0 + 2.0 * t,
                -1.0 + 2.0 * t,
                -1.0 + 2.0 * t,
                -4.0 + 8.0 * t,
                t,
                1.0 - t,
                &p,
            );
            let depth_at_80 = (1.0 - 80.0 / OFFSET_SCALE) + s.offset;
            assert!((depth_at_80 - (0.375 + s.offset)).abs() < 1e-12);
            let surface_from_offset = OFFSET_SCALE * (1.0 + s.offset);
            assert!(
                (surface_from_offset - s.surface_y).abs() < 1e-9,
                "поверхность {surface_from_offset} != {s:?}"
            );
        }
        // Явные точки из разбора К2: дно океана, берег, равнина, горы.
        for y in [35.0, 63.0, 70.0, 150.0] {
            let offset = y / OFFSET_SCALE - 1.0;
            assert!((OFFSET_SCALE * (1.0 + offset) - y).abs() < 1e-12);
        }
    }

    #[test]
    fn height_keys_are_v1_dev_only_and_validate() {
        let old = Params::defaults(GenVersion::V0, Mode::Gameplay);
        assert!(!old.canonical_text().contains("height."));
        let dev = params(Mode::Gameplay);
        assert!(dev.canonical_text().contains("height.land_y="));
        validate(&dev).unwrap();
        let mut bad = dev.clone();
        bad.height.coast_width_c = 0.0;
        assert!(validate(&bad).is_err());
        let mut bad = dev.clone();
        bad.height.shore_width_blocks = -1.0;
        assert!(validate(&bad).is_err());
    }

    fn base_at(y: f64) -> HeightSample {
        HeightSample {
            surface_y: y,
            offset: (y - SURFACE_BASE) / OFFSET_SCALE,
            bed_y: y,
            ..HeightSample::default()
        }
    }

    fn channel_hit(mirror_y: f64, depth_blocks: f64) -> crate::channel::ChannelHit {
        crate::channel::ChannelHit {
            plate_id: 1,
            segment: 0,
            reach: 0,
            distance_l: 0.0,
            discharge_mm_l2: 100.0,
            core_l: 0.02,
            valley_l: 0.1,
            depth_blocks,
            core_strength: 1.0,
            valley_strength: 1.0,
            delta_strength: 0.0,
            end: crate::channel::ReachEnd::Confluence,
            mouth_distance_l: 1.0,
            mirror_y,
            level_blocks: None,
            along: 0.0,
            side: 1.0,
            bend: 0.,
            valley_class: crate::water_profile::ValleyClass::Plain,
            flow_class: crate::water_profile::FlowClass::Calm,
            plunge_depth: 0.,
            gp: 0.0,
            alluvial_fan: false,
            reach_kind: crate::channel::ReachKind::Channel,
            near_step: false,
        }
    }

    #[test]
    fn river_cut_keeps_water_below_the_local_bank() {
        let p = params(Mode::Gameplay);
        let mut hydro = HydrologySample::default();
        hydro.channels.core = 1.0;
        hydro.channels.bank = 1.0;
        hydro.channels.nearest = Some(channel_hit(80.0, 2.0));
        let cut = with_water(base_at(100.0), &hydro, &p);
        assert_eq!(cut.water_y, 80.0);
        assert_eq!(cut.bed_y, 78.0);
        assert_eq!(cut.surface_y, 78.0);
        assert_eq!(cut.water_strength, 1.0);
        // Берег ниже зеркала: вода не должна висеть над берегом.
        let low = with_water(base_at(70.0), &hydro, &p);
        assert_eq!(low.water_y, 69.0);
        assert!(low.surface_y <= low.water_y - 1.0);
    }

    fn lake_hit(level_km: f64, max_depth_km: f64) -> crate::lake::LakeHit {
        crate::lake::LakeHit {
            body: crate::water_profile::WaterBody::Lake,
            plate_id: 1,
            lake: 0,
            depression: 0,
            kind: crate::lake::LakeKind::Lake,
            distance_l: 0.0,
            inside: true,
            level_km: Some(level_km),
            max_depth_km,
            frozen: false,
            rift: false,
            high: level_km > 0.0,
            water_strength: 1.0,
            shore_strength: 1.0,
            level_blocks: None,
        }
    }

    #[test]
    fn lake_mirror_is_flat_at_spill_and_bed_is_below_it() {
        let p = params(Mode::Gameplay);
        let mut hydro = HydrologySample::default();
        hydro.lakes.water_hit = Some(lake_hit(0.1, 0.05));
        let cut = with_water(base_at(80.0), &hydro, &p);
        assert_eq!(cut.water_y, 69.0); // 63 + 0.1*64 = 69.4 -> 69
        assert!((cut.bed_y - 65.8).abs() < 1e-9);
        assert_eq!(cut.surface_y, cut.bed_y);
        assert_eq!(cut.water_strength, 1.0);
    }

    #[test]
    fn deferred_lake_leaves_terrain_untouched() {
        // К3: уровень 0,5 км выше r1_max_level_km (0,3) — вода ждёт R2,
        // рельеф не вырезать и не поднимать (Д-102).
        let p = params(Mode::Gameplay);
        let mut hydro = HydrologySample::default();
        hydro.lakes.water_hit = Some(lake_hit(0.5, 0.05));
        let out = with_water(base_at(80.0), &hydro, &p);
        assert_eq!(out.surface_y, 80.0);
        assert_eq!(out.water_strength, 0.0);
        assert_eq!(out.bed_y, 80.0);
        assert_eq!(out.water_y, SEA_LEVEL);
    }

    #[test]
    fn r1_lake_water_never_stands_above_the_land() {
        // К3: низменная котловина (суша 64) с зеркалом по уровню 0,2 км
        // (63 + 12,8 ≈ 76). Без зажима берегом дно встало бы столом на
        // 72,8 — выше суши, стена до ~26 блоков (Д-102).
        let p = params(Mode::Gameplay);
        let mut hydro = HydrologySample::default();
        hydro.lakes.water_hit = Some(lake_hit(0.2, 0.05));
        let cut = with_water(base_at(64.0), &hydro, &p);
        assert_eq!(cut.water_y, 63.0); // 76 зажат берегом: min(76, 63)
        assert!(cut.bed_y <= 63.0, "дно {:?} выше суши", cut.bed_y);
        assert!(cut.bed_y < cut.water_y);
        assert_eq!(cut.surface_y, cut.bed_y);
        // На обычном берегу (суша выше зеркала) зажим не мешает.
        let high = with_water(base_at(80.0), &hydro, &p);
        assert_eq!(high.water_y, 76.0); // 63 + 0.2*64 = 75.8 -> 76
    }

    /// К4: у берега, где окно C сжато крутым шельфом, суша всё равно
    /// спускается к воде на `shore_width_blocks` от изолинии.
    #[test]
    fn shore_ramp_descends_to_the_water_within_width() {
        let p = params(Mode::Gameplay);
        let h = &p.height;
        // Равнина у берега: окно C уже пройдено (coast_c = 1), до берега 2 блока.
        let c = p.climate.ocean_c_threshold + 2.0 * h.coast_width_c;
        let land = sample_micro(c, 0.3, 0.0, 0.1, 0.0, 0.0, 0.0, 0.0, f64::INFINITY, &p);
        let shore = sample_micro(c, 0.3, 0.0, 0.1, 0.0, 0.0, 0.0, 0.0, 2.0, &p);
        assert!(
            land.surface_y > shore.surface_y + 5.0,
            "рампа не срезала берег: суша {:?}, берег {:?}",
            land.surface_y,
            shore.surface_y
        );
        assert!(
            (SEA_LEVEL - 1.0..SEA_LEVEL + 3.0).contains(&shore.surface_y),
            "берег {:?} не у воды",
            shore.surface_y
        );
        // Дальше ширины спуска рампа не действует.
        let far = sample_micro(
            c,
            0.3,
            0.0,
            0.1,
            0.0,
            0.0,
            0.0,
            0.0,
            4.0 * h.shore_width_blocks,
            &p,
        );
        assert_eq!(far.surface_y, land.surface_y);
    }

    /// К4: горный берег (низкая эрозия) обрыв сохраняет — рампа не действует.
    #[test]
    fn mountain_shore_keeps_the_cliff() {
        let p = params(Mode::Gameplay);
        let c = p.climate.ocean_c_threshold + 2.0 * p.height.coast_width_c;
        let far = sample_micro(c, -0.6, 0.0, 0.1, 0.0, 0.0, 0.0, 0.0, f64::INFINITY, &p);
        let shore = sample_micro(c, -0.6, 0.0, 0.1, 0.0, 0.0, 0.0, 0.0, 2.0, &p);
        assert_eq!(far.surface_y, shore.surface_y);
        assert!(shore.surface_y > SEA_LEVEL + 10.0);
    }

    #[test]
    fn w_swamp_splits_into_hummocks_and_pools_with_35_to_55_pct_water() {
        for mode in [crate::Mode::Gameplay, crate::Mode::Scientific] {
            let p = Params::defaults(GenVersion::V1DevW, mode);
            let mut water = HydrologySample::default();
            water.lakes.water_hit = Some(crate::lake::LakeHit {
                plate_id: 1,
                lake: 1,
                depression: 0,
                max_depth_km: 0.05,
                kind: crate::lake::LakeKind::Swamp,
                body: crate::water_profile::WaterBody::Swamp,
                inside: true,
                distance_l: 0.0,
                level_km: Some(0.2),
                level_blocks: Some(80.0),
                water_strength: 1.0,
                shore_strength: 0.0,
                frozen: false,
                high: true,
                rift: false,
            });
            let s0_y = 79.2;
            let base = HeightSample {
                surface_y: s0_y,
                bed_y: s0_y,
                water_y: SEA_LEVEL,
                calm: 0.0,
                ..HeightSample::default()
            };
            let mut wet = 0usize;
            let total = 64 * 64;
            for gx in 0..64 {
                for gz in 0..64 {
                    let x = gx as f64 * 4.0;
                    let z = gz as f64 * 4.0;
                    let cut = with_water_w(base, 0.0, &water, &p);
                    let out = swamp_hummocks_w(cut, s0_y, x, z, 42, &water, &p);
                    assert!(
                        out.surface_y <= s0_y + 1e-9,
                        "болото не должно поднимать рельеф"
                    );
                    if out.water_strength > 0.0 {
                        wet += 1;
                        assert_eq!(out.wet_kind, crate::hydrology::SurfaceKind::Swamp);
                        assert_eq!(out.water_y, 80.0);
                        assert!(out.bed_y <= 78.0 + 1e-9, "окно воды глубже L-2");
                    } else {
                        assert_eq!(out.wet_kind, crate::hydrology::SurfaceKind::Land);
                        assert!(out.surface_y <= 80.0 + 1e-9);
                    }
                }
            }
            let share = wet as f64 / total as f64;
            assert!(
                (0.35..=0.55).contains(&share),
                "доля воды болота {share:.3} вне 0.35..=0.55 для {mode:?}"
            );
        }
    }

    #[test]
    fn vo6_braided_bed_is_wide_shallow_with_plus_one_bars() {
        let p = params_w(Mode::Gameplay);
        let s0 = s0(90.0);
        let mut water = HydrologySample::default();
        let mut hit = w_hit(
            16.0,
            0.0,
            80.0,
            crate::water_profile::ValleyClass::Braided,
            0.0,
        );
        hit.along = 0.01;
        water.channels.nearest = Some(hit);
        let bar = with_water_w(s0, 0.0, &water, &p);
        assert!(bar.surface_y <= s0.surface_y + 1e-9, "отмель не выше S0");
        assert_eq!(bar.surface_y, 81.0, "отмель +1 над зеркалом 80");
        // Промывка между отмелями: дно на 1 блок ниже зеркала.
        let mut wet = water;
        let mut wet_hit = wet.channels.nearest.unwrap();
        wet_hit.along = 0.9;
        wet.channels.nearest = Some(wet_hit);
        let at_center = with_water_w(s0, 0.0, &wet, &p);
        assert!(at_center.water_strength > 0.0);
        assert_eq!(at_center.surface_y, 79.0, "глубина русла 1 блок");
        assert_eq!(at_center.river_flow, crate::water_profile::FlowClass::Calm);
        let again = with_water_w(s0, 0.0, &wet, &p);
        assert_eq!(again, at_center, "профиль детерминирован");
        // Вне расширенного русла (2,5w) берег не выходит за уровень S0.
        let mut far = water;
        far.channels.nearest = Some(w_hit(
            16.0,
            22.0,
            80.0,
            crate::water_profile::ValleyClass::Braided,
            0.0,
        ));
        let outer = with_water_w(s0, 0.0, &far, &p);
        assert!(outer.surface_y <= s0.surface_y + 1e-9);
        let fw = p.water.floodplain_w[crate::water_profile::ValleyClass::Braided.table_index()];
        assert_eq!(fw, 1.0);
        assert_eq!(
            p.water.wall_slope[crate::water_profile::ValleyClass::Braided.table_index()],
            0.7
        );
    }

    #[test]
    fn vo6_alluvial_fan_does_not_raise_terrain() {
        let p = params_w(Mode::Gameplay);
        let s0 = s0(90.0);
        let mut water = HydrologySample::default();
        let mut hit = w_hit(
            12.0,
            4.0,
            80.0,
            crate::water_profile::ValleyClass::Plain,
            0.0,
        );
        hit.alluvial_fan = true;
        water.channels.nearest = Some(hit);
        let out = with_water_w(s0, 0.0, &water, &p);
        assert!(
            out.surface_y <= s0.surface_y + 1e-9,
            "конус не поднимает рельеф"
        );
        assert_eq!(out.bed_y, out.surface_y);
    }

    #[test]
    fn vo6_delta_island_bar_never_exceeds_s0() {
        let p = params_w(Mode::Gameplay);
        let s0 = s0(65.0);
        let mut water = HydrologySample::default();
        let mut hit = w_hit(
            10.0,
            0.0,
            63.0,
            crate::water_profile::ValleyClass::Plain,
            0.0,
        );
        hit.delta_strength = 1.0;
        hit.along = 0.01;
        water.channels.nearest = Some(hit);
        let out = with_water_w(s0, 0.0, &water, &p);
        assert!(out.surface_y <= s0.surface_y + 1e-9);
    }

    #[test]
    fn vo8_wadi_flat_bed_and_slope_never_exceed_s0() {
        let p = params_w(Mode::Gameplay);
        let s0 = s0(80.0);
        let mut water = HydrologySample::default();
        let mut hit = w_hit(
            6.0,
            0.0,
            80.0,
            crate::water_profile::ValleyClass::Plain,
            0.0,
        );
        hit.reach_kind = crate::channel::ReachKind::Wadi;
        hit.level_blocks = None;
        water.channels.nearest = Some(hit);
        let center = with_water_w(s0, 0.0, &water, &p);
        assert_eq!(
            center.surface_y, 78.0,
            "плоское дно вади на 2 блока ниже S0"
        );
        assert_eq!(center.water_strength, 0.0, "вади сухое");

        let mut slope_hit = hit;
        slope_hit.distance_l = 6.0 / p.block.l_blocks; // half=3.0, slope_dist=3.0 => +1.0
        water.channels.nearest = Some(slope_hit);
        let bank = with_water_w(s0, 0.0, &water, &p);
        assert_eq!(
            bank.surface_y, 79.0,
            "склон 1:3 поднимает на 1 блок за 3 блока"
        );
        assert!(bank.surface_y <= s0.surface_y + 1e-9);
    }

    #[test]
    fn vo8_salt_lake_and_playa_codes_and_materials() {
        use crate::water_profile::{BedMaterial, WaterBody};
        assert_eq!(WaterBody::SaltLake.name(), "salt_lake");
        assert_eq!(WaterBody::SaltLake.code(), 17);
        assert_eq!(WaterBody::SaltLake.point_material(), BedMaterial::Salt);
        assert_ne!(WaterBody::SaltLake.code(), WaterBody::RiftLake.code());
    }

    #[test]
    fn vv3_edge_noise_is_deterministic_and_guards_low_banks() {
        use crate::water_profile::ValleyClass::Plain;
        let p = params_w(Mode::Gameplay);
        let mut hydro = HydrologySample::default();
        hydro.channels.nearest = Some(w_hit(16.0, 8.8, 70.0, Plain, 0.0));
        let sample =
            |y: f64, x: f64, z: f64| with_water_w_at(s0(y), 0.0, &hydro, &p, Some((7, x, z)));
        let same = sample(90.0, 13.0, -5.0);
        assert_eq!((same.surface_y, same.water_strength), {
            let again = sample(90.0, 13.0, -5.0);
            (again.surface_y, again.water_strength)
        });
        let mut wet = false;
        let mut dry = false;
        for k in 0..512 {
            let out = sample(90.0, k as f64 * 1.7, 0.0);
            wet |= out.water_strength > 0.0;
            dry |= out.water_strength == 0.0;
        }
        assert!(wet && dry, "шум края должен менять границу воды");
        for k in 0..512 {
            let out = sample(70.0, k as f64 * 1.7, 0.0);
            assert_eq!(out.water_strength, 0.0, "низкий берег нельзя заливать");
            assert!(out.surface_y >= 69.0, "протечка ниже воды: {:?}", out.surface_y);
        }
    }

    #[test]
    fn vv3_living_bed_stays_below_mirror_and_within_depth() {
        use crate::water_profile::ValleyClass::Plain;
        let p = params_w(Mode::Gameplay);
        let mut hydro = HydrologySample::default();
        hydro.channels.nearest = Some(w_hit(8.0, 0.0, 70.0, Plain, 0.0));
        let mut min_bed = f64::INFINITY;
        let mut max_bed = f64::NEG_INFINITY;
        for k in 0..256 {
            let out = with_water_w_at(s0(90.0), 0.0, &hydro, &p, Some((11, k as f64 * 2.3, 4.0)));
            assert!(out.surface_y <= 70.0 - 1.0 + 1e-9);
            assert!(out.surface_y >= 70.0 - 5.0 - 1e-9);
            min_bed = min_bed.min(out.surface_y);
            max_bed = max_bed.max(out.surface_y);
        }
        assert!(max_bed - min_bed > 0.05, "дно должно быть живым");
    }

    #[test]
    fn vv3_micro_gate_ramps_by_six_blocks() {
        use crate::water_profile::ValleyClass::Plain;
        let p = params_w(Mode::Gameplay);
        let mut hydro = HydrologySample::default();
        hydro.channels.nearest = Some(w_hit(8.0, 36.0, 70.0, Plain, 0.0));
        let quick = with_water_w_at(s0(65.0), 7.0, &hydro, &p, Some((1, 0.0, 0.0)));
        let old = with_water_w(s0(65.0), 7.0, &hydro, &p);
        assert!(quick.surface_y > old.surface_y + 1.0);
    }
}
