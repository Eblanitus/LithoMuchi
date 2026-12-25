//! `litospherity:water` feature type (step Г5, I-3 `#21364`).
//!
//! Port of Fabric `LithoWaterFeature` (PLAN-WATER-UPDATE §8.2): one pass per
//! chunk on the `raw_generation` step fills water above sea level from the
//! `litho-core` column plan — 18×18 columns (chunk plus the one-block ring the
//! sealing pass needs), bed/shore materials, cave plugs and river lips.
//!
//! Horizon differences from the Fabric feature:
//! - `set_block` is backed only for `NEIGHBORS | CLIENTS`, the flags a vanilla
//!   feature writes with (no `UPDATE_KNOWN_SHAPE`, no postprocess bookkeeping);
//! - the static river mask and the postprocess mark cleanup are Fabric
//!   internals with no Horizon counterpart and are not ported;
//! - `FeatureContext::dimension()` is not backed yet, so the generator mode is
//!   chosen from the level height: scientific dimensions are 512 tall
//!   (`max_y = 447`), gameplay 384 (`max_y = 319`).

use litho_core::water_profile::{BedMaterial, WaterBody};
use litho_core::{GenVersion, Mode, SurfaceKind, WaterColumn};
use mod_api::{
    BiomeModifier, BiomeModifierOperation, BlockKey, BlockState, DatapackEntry, DatapackField,
    DatapackFieldKind, DatapackValue, FeatureContext, FeatureError, FeatureType, HeightmapType,
};

use crate::density::DEFAULT_VERSION;
use crate::registry::{chunk_belongs_to_litospherity, generator_for, is_litospherity_world};

/// Registered feature type name (`litospherity:water`).
pub const FEATURE_NAME: &str = "water";

/// Sea level: water above it is R2's job.
pub const SEA_LEVEL: i32 = 63;

/// Chunk column plus one block on every edge (sealing needs the neighbours).
const SIDE: usize = 18;

/// How many solid blocks above the mirror can be removed (§8.1).
///
/// Согласован с предельным врезом рек `LEVEL_MAX_CUT` в `ab_water` (9):
/// билинейная кромка берега над водой не поднимается выше ~+9, поэтому
/// над рекой не остаётся земляных потолков (аудит мира 0_5_2).
const CLEAR_ABOVE: i32 = 8;

/// Максимальная высота стенки герметизации: стена имеет право подлатать
/// только мелкий стык, т.е. `top - bottom + 1 <= MAX_SEAL_WALL_HEIGHT`.
const MAX_SEAL_WALL_HEIGHT: i32 = 2;

/// ВВ2: единая формула пятен живёт в [`crate::ab_water`] — игра и песочница
/// (`w2_ab_seamless`) читают одни и те же константы и функции, поэтому
/// `*_materials.png` совпадает с реальными блоками 1-в-1.
use crate::ab_water::{
    ORDINARY_SHORE_THRESHOLD, SPECIAL_SHORE_THRESHOLD, SPECIAL_SHORE_TOP_THRESHOLD,
    is_special_bed_column as is_special_bed, is_special_shore_column as is_special_shore,
    patch_noise,
};

/// Индексы `SURFACE_BLOCKS` для подражания соседу в `sealing`.
const GRASS_SURFACE: usize = 0;
const PODZOL_SURFACE: usize = 1;
const MYCELIUM_SURFACE: usize = 2;
const MOSS_SURFACE: usize = 5;
const SNOW_SURFACE: usize = 6;

const COARSE_DIRT_SURFACE: usize = 3;
const ROOTED_DIRT_SURFACE: usize = 4;
const MUD_SURFACE: usize = 9;
const DIRT_SURFACE: usize = 11;
const SAND_SURFACE: usize = 10;

const SIDES: [(isize, isize); 4] = [(1, 0), (-1, 0), (0, 1), (0, -1)];

const VERSION_TEXT_MAX_LEN: u32 = 32;

/// Schema of the feature config: `{"type": "litospherity:water"}` is enough.
pub fn config_fields() -> Vec<DatapackField> {
    vec![
        DatapackField::with_default(
            "version",
            DatapackFieldKind::Text {
                max_len: VERSION_TEXT_MAX_LEN,
            },
            DatapackValue::Text(DEFAULT_VERSION.as_str().to_owned()),
        ),
        DatapackField::with_default("ab_test", DatapackFieldKind::Bool, DatapackValue::Bool(false)),
    ]
}

/// `litospherity:water`: the placer.
///
/// Block keys are requested once at startup (the mod's `Registrar` owns the
/// slot they live in); placement only builds states from them.
#[derive(Clone, Copy, Debug)]
pub struct WaterFeature {
    keys: Keys,
}

impl WaterFeature {
    /// Request every block key the feature uses.
    pub fn resolve(mut request: impl FnMut(&str) -> BlockKey) -> Self {
        let mut materials = [None; 10];
        for material in [
            BedMaterial::Sand,
            BedMaterial::Gravel,
            BedMaterial::Clay,
            BedMaterial::Cobble,
            BedMaterial::Mud,
            BedMaterial::Moss,
            BedMaterial::Tuff,
            BedMaterial::Salt,
            BedMaterial::Underwash,
        ] {
            let id = material_id(material).expect("non-None material has an id");
            materials[material.code() as usize] = Some(request(id));
        }
        let mut surfaces = [request(SURFACE_BLOCKS[0]); SURFACE_BLOCKS.len()];
        for (slot, id) in surfaces.iter_mut().zip(SURFACE_BLOCKS) {
            *slot = request(id);
        }
        Self {
            keys: Keys {
                air: request("minecraft:air"),
                water: request("minecraft:water"),
                stone: request("minecraft:stone"),
                dirt: request("minecraft:dirt"),
                bedrock: request("minecraft:bedrock"),
                materials,
                surfaces,
            },
        }
    }
}

impl FeatureType for WaterFeature {
    fn place(
        &self,
        context: &mut dyn FeatureContext,
        origin: [i32; 3],
    ) -> Result<bool, FeatureError> {
        let version = parse_version(context.config())
            .map_err(|error| FeatureError::new(std::io::Error::other(error)))?;
        let (Some(seed), Some(min_y), Some(max_y)) =
            (context.seed(), context.min_y(), context.max_y())
        else {
            return Ok(false);
        };
        let mode = mode_for_height(min_y, max_y);
        // ГА-3: не вмешиваемся в ванильные миры, где `litospherity:field` не
        // участвовал в генерации рельефа.
        if !is_litospherity_world(seed, mode) {
            return Ok(false);
        }
        let Ok(generator) = generator_for(seed, version, mode) else {
            return Ok(false);
        };

        let noise_seed = seed as u64;
        let x0 = origin[0] & !15;
        let z0 = origin[2] & !15;
        if !chunk_belongs_to_litospherity(context, &generator, seed, mode, x0, z0) {
            return Ok(false);
        }
        // Подстраховка интеграции: единый движок выбирается и по
        // `AB_TEST_ACTIVE && version.is_w2()`, а не только по `ab_test: true`
        // в JSON конфига (§аудит 0_5_2, п.6).
        let ab_test = matches!(context.config().get("ab_test"), Some(DatapackValue::Bool(true)))
            || (crate::ab_water::AB_TEST_ACTIVE && version.is_w2());
        let mut columns = [WaterColumn::default(); SIDE * SIDE];
        for j in 0..SIDE {
            for i in 0..SIDE {
                let x = x0 - 1 + i as i32;
                let z = z0 - 1 + j as i32;
                columns[j * SIDE + i] = if ab_test {
                    crate::ab_water::water_column(seed, mode, version, &generator, x, z)
                } else {
                    generator.water_column(f64::from(x), f64::from(z))
                };
            }
        }

        let palette = self.keys.palette(context);
        let flags = mod_api::BlockUpdateFlags::NEIGHBORS | mod_api::BlockUpdateFlags::CLIENTS;

        let mut lowest_source = [None; SIDE * SIDE];
        let mut placed_air_floor = [false; SIDE * SIDE];
        let mut placed = 0_usize;

        // Fill and fix the bed.
        for j in 1..=16 {
            for i in 1..=16 {
                let k = j * SIDE + i;
                let column = columns[k];
                let surface = column.level;
                if surface == WaterColumn::NONE || surface < SEA_LEVEL {
                    continue;
                }
                let x = x0 - 1 + i as i32;
                let z = z0 - 1 + j as i32;
                // level 63 is the sea-mouth river bed (water to y = 62): the
                // kernel returns it to cut the channel through real blocks.
                if surface == SEA_LEVEL && column.kind != SurfaceKind::River {
                    continue;
                }
                if surface == SEA_LEVEL
                    && column.kind == SurfaceKind::River
                    && is_open_ocean(context, &palette, x, z)
                {
                    continue;
                }
                let from = (surface - 1).min(max_y);
                // `bed` is the highest solid block, not the lowest source; keep
                // at least one source when the bank rounds to level - 1.
                let floor = column.bed.min(from - 1);
                // Clear solids above the mirror (a covered column is a metric,
                // not a reason to cut the terrain forever).
                let clear_to = (from + CLEAR_ABOVE).min(max_y);
                let mut y = from + 1;
                while y <= clear_to {
                    let pos = [x, y, z];
                    let Some(above) = context.block(pos) else {
                        return Ok(false);
                    };
                    if !context.is_air(above)
                        && above.block() != palette.bedrock
                        && !context.set_block(pos, palette.air, flags)
                    {
                        return Ok(false);
                    }
                    y += 1;
                }
                // Fill only down to the modeled bed: `floor` itself is never
                // water, and water never tunnels into air below it. If the bed
                // block was carved away (e.g. by a vanilla cave), the `under`
                // pass below restores it at `floor` instead of leaving a
                // hanging plug over a flooded cave.
                let (fill_top, fill_floor) = fill_range(from, floor, min_y);
                let mut lowest = from + 1;
                let mut y = fill_top;
                while y >= fill_floor {
                    let pos = [x, y, z];
                    let Some(old) = context.block(pos) else {
                        return Ok(false);
                    };
                    if old.block() == palette.bedrock {
                        break;
                    }
                    if old != palette.water && !context.set_block(pos, palette.water, flags) {
                        return Ok(false);
                    }
                    lowest = y;
                    y -= 1;
                }
                if lowest > from {
                    continue;
                }
                lowest_source[k] = Some(lowest);
                placed += 1;
                if lowest <= min_y {
                    continue;
                }
                let under = [x, lowest - 1, z];
                let Some(old) = context.block(under) else {
                    return Ok(false);
                };
                if context.is_air(old) {
                    // The modeled bed block is missing: restore it at `floor`.
                    if !context.set_block(under, palette.stone, flags) {
                        return Ok(false);
                    }
                    placed_air_floor[k] = true;
                } else if old.block() != palette.bedrock {
                    let target = match bed_material(noise_seed, x, z, &column)
                        .and_then(|material| palette.material_state(material))
                    {
                        Some(state) => state,
                        None if palette.is_topsoil(old.block()) => palette.dirt,
                        None => old,
                    };
                    if target != old && !context.set_block(under, target, flags) {
                        return Ok(false);
                    }
                }
            }
        }

        // Sealing: water must not leak into the air behind the bank.
        for j in 1..=16 {
            for i in 1..=16 {
                let k = j * SIDE + i;
                let column = columns[k];
                let surface = column.level;
                if surface == WaterColumn::NONE || surface <= SEA_LEVEL {
                    continue;
                }
                let Some(lowest) = lowest_source[k] else {
                    continue;
                };
                let mut top = (surface - 1).min(max_y);
                if incoming_top(&columns, k) >= surface {
                    top = surface.min(max_y);
                }
                let shore = palette
                    .material_state(column.shore_mat)
                    .or_else(|| palette.material_state(column.bed_mat));
                for (dx, dz) in SIDES {
                    let nk = side_index(k, dx, dz);
                    if columns[nk].level != WaterColumn::NONE {
                        continue;
                    }
                    let nx = x0 - 1 + (nk % SIDE) as i32;
                    let nz = z0 - 1 + (nk / SIDE) as i32;
                    // Vanilla ocean is not air: never build a sealing dam into it.
                    if is_open_ocean(context, &palette, nx, nz) {
                        continue;
                    }
                    // Safeguard: if the adjacent column already has water at Y=SEA_LEVEL
                    // (e.g., real river mouth or ocean junction), don't build a clay dam -
                    // let them connect directly.
                    if context.block([nx, SEA_LEVEL, nz]).is_some_and(|b| b == palette.water) {
                        continue;
                    }
                    // Реальное положение сухого соседа: первый твёрдый блок
                    // сверху вниз от `top` (до `min_y.max(lowest - 8)`).
                    let solid_y = dry_neighbor_surface(context, nx, nz, top, lowest, min_y);
                    // Под соседом обрыв глубже 8 блоков — чистый воздух:
                    // на пустой колонне стенку не строим.
                    let Some(s) = solid_y else {
                        continue;
                    };
                    if solid_below_lowest(s, lowest) {
                        continue;
                    }
                    // Не запечатываем сосед выше `solid_y + MAX_SEAL_WALL_HEIGHT`.
                    let wall_top_cap = wall_top_cap_of(top, Some(s));
                    let (wall_top, wall_deep) = wall_materials(
                        context,
                        &palette,
                        &WallProbe {
                            x: nx,
                            z: nz,
                            top,
                            shore,
                            special: is_special_bed(&column),
                        },
                    );
                    // Сканируем сверху вниз до первого твёрдого блока, затем
                    // заливаем СНИЗУ ВВЕРХ: тогда `sand`/`gravel` на `y == top`
                    // никогда не встают над воздухом даже на один тик при
                    // `BlockUpdateFlags::NEIGHBORS | CLIENTS`.
                    let mut bottom = top + 1;
                    let mut scan = top;
                    while scan >= lowest {
                        let Some(old) = context.block([nx, scan, nz]) else {
                            return Ok(false);
                        };
                        if !context.is_air(old) {
                            break;
                        }
                        bottom = scan;
                        scan -= 1;
                    }
                    if bottom > top {
                        continue;
                    }
                    // Герметизация имеет право подлатать только мелкий
                    // стык: выше `MAX_SEAL_WALL_HEIGHT` блоков в воздухе
                    // стенку не строим (без акведуков на «ножках»).
                    let Some(fill_top) = seal_fill_top_capped(bottom, top, wall_top_cap) else {
                        continue;
                    };
                    let solid_above = top < max_y
                        && context
                            .block([nx, top + 1, nz])
                            .is_some_and(|b| !context.is_air(b));
                    let air_below = bottom > min_y
                        && context
                            .block([nx, bottom - 1, nz])
                            .is_some_and(|b| context.is_air(b));
                    let safe_deep = if air_below && palette.is_gravity(wall_deep.block()) {
                        palette.dirt
                    } else {
                        wall_deep
                    };
                    for y in bottom..=fill_top {
                        let is_top = y == fill_top && !solid_above;
                        let unsupported_gravity =
                            y == bottom && air_below && palette.is_gravity(wall_top.block());
                        let block = if is_top && !unsupported_gravity {
                            wall_top
                        } else {
                            safe_deep
                        };
                        if !context.set_block([nx, y, nz], block, flags) {
                            return Ok(false);
                        }
                    }
                }
                // Если колонна выехала за край склона (river над морем, а
                // сухие соседи ниже), верхние стоячие источники заменяются
                // на падающую воду: она падает строго вниз, без разлива
                // вбок.
                if column.kind == SurfaceKind::River && surface > SEA_LEVEL {
                    let x = x0 - 1 + (k % SIDE) as i32;
                    let z = z0 - 1 + (k / SIDE) as i32;
                    let mut solids: Vec<Option<i32>> = Vec::new();
                    for (dx, dz) in SIDES {
                        let nk = side_index(k, dx, dz);
                        if columns[nk].level != WaterColumn::NONE {
                            continue;
                        }
                        let nx = x0 - 1 + (nk % SIDE) as i32;
                        let nz = z0 - 1 + (nk / SIDE) as i32;
                        if is_open_ocean(context, &palette, nx, nz) {
                            continue;
                        }
                        // Под соседом обрыв без рельефа: считаем
                        // поддержку `lowest - 1`, чтобы колонна над
                        // обрывом полностью ушла в падающую воду.
                        let solid = dry_neighbor_surface(context, nx, nz, top, lowest, min_y);
                        solids.push(match solid {
                            Some(s) => Some(s),
                            None => Some(lowest - 1),
                        });
                    }
                    if let Some(ct) = clamp_top_from_solids(&solids) {
                        let start = falling_start(ct, lowest);
                        for y in start..=top {
                            let pos = [x, y, z];
                            if let Some(old) = context.block(pos)
                                && old == palette.water
                                && !context.set_block(pos, palette.falling, flags)
                            {
                                return Ok(false);
                            }
                        }
                        if start <= lowest && placed_air_floor[k] {
                            // Вся колонна ушла в падающую воду: убираем
                            // висящий каменный блок под водопадом.
                            let pos = [x, lowest - 1, z];
                            if let Some(old) = context.block(pos)
                                && (old == palette.stone || context.is_air(old))
                                && !context.set_block(pos, palette.falling, flags)
                            {
                                return Ok(false);
                            }
                        }
                    }
                }
            }
        }

        // Beach: dry land within three blocks of water gets the shore material.
        for j in 1..=16 {
            for i in 1..=16 {
                let k = j * SIDE + i;
                let column = columns[k];
                if column.level != WaterColumn::NONE {
                    continue;
                }
                // Сухие вади красит отдельный проход ниже: у вади нет воды,
                // `shore_level` не определён, а красить нужно только дно русла.
                if column.body == WaterBody::DryBasin || column.kind == SurfaceKind::DryBasin {
                    continue;
                }
                let Some(shore) = palette.material_state(column.shore_mat) else {
                    continue;
                };
                let x = x0 - 1 + i as i32;
                let z = z0 - 1 + j as i32;
                let Some(height) = context.height(HeightmapType::OceanFloorWg, x, z) else {
                    return Ok(false);
                };
                let top = height - 1;
                let water_level = i32::from(column.shore_level);
                let special = is_special_shore(&column);
                // На обычных реках красим только самую нижнюю кромку у воды
                // (`top <= water_level`) и не рисуем глину на сухом берегу.
                let max_top = if special {
                    water_level + 2
                } else {
                    water_level
                };
                if top < SEA_LEVEL || top > max_top {
                    continue;
                }
                if !special && column.shore_mat == BedMaterial::Clay {
                    continue;
                }
                // ВВ2: пятна вместо сплошной ленты; у спецматериалов кромка
                // широкая, но рваная, у обычной воды — редкие диски.
                let threshold = match (special, top > water_level + 1) {
                    (true, true) => SPECIAL_SHORE_TOP_THRESHOLD,
                    (true, false) => SPECIAL_SHORE_THRESHOLD,
                    (false, _) => ORDINARY_SHORE_THRESHOLD,
                };
                if patch_noise(noise_seed, x, z) < threshold {
                    continue;
                }
                // Repaint up to three surface blocks deep on special shores,
                // and up to two on ordinary shores so tall walls stay earthy.
                let depth = if special { 2 } else { 1 };
                let stop = min_y.max(top - depth);
                let mut y = top;
                while y >= stop {
                    let pos = [x, y, z];
                    let Some(old) = context.block(pos) else {
                        return Ok(false);
                    };
                    if old.block() == palette.bedrock || !palette.is_surface(old.block()) {
                        break;
                    }
                    if !context.set_block(pos, shore, flags) {
                        return Ok(false);
                    }
                    y -= 1;
                }
            }
        }

        // Dry wadis (`level == NONE && body == DryBasin`): красим верхний
        // поверхностный блок дна русла пятнами гравия/песка/грубой земли —
        // та же формула пятен, что и в песочнице (`ab_water::resolved_bed_material`),
        // поэтому `*_materials.png` показывает дно вади 1-в-1. Родной грунт
        // остаётся в ~24 % клеток (`DRYBASIN_PATCH_THRESHOLD`).
        for j in 1..=16 {
            for i in 1..=16 {
                let k = j * SIDE + i;
                let column = columns[k];
                if column.level != WaterColumn::NONE
                    || (column.body != WaterBody::DryBasin
                        && column.kind != SurfaceKind::DryBasin)
                {
                    continue;
                }
                let x = x0 - 1 + i as i32;
                let z = z0 - 1 + j as i32;
                let Some(height) = context.height(HeightmapType::OceanFloorWg, x, z) else {
                    continue;
                };
                let top = height - 1;
                if top <= min_y || top >= max_y {
                    continue;
                }
                let Some(material) = bed_material(noise_seed, x, z, &column)
                    .and_then(|material| palette.material_state(material))
                else {
                    continue;
                };
                let pos = [x, top, z];
                let Some(old) = context.block(pos) else {
                    continue;
                };
                if old.block() == palette.bedrock || !palette.is_surface(old.block()) {
                    continue;
                }
                if !context.set_block(pos, material, flags) {
                    return Ok(false);
                }
            }
        }

        // Lips: write the incoming step or fall into the receiving chunk.
        for j in 1..=16 {
            for i in 1..=16 {
                let k = j * SIDE + i;
                if lowest_source[k].is_none() {
                    continue;
                }
                let column = columns[k];
                let lower = column.level;
                let top = incoming_top(&columns, k);
                if top < lower {
                    continue;
                }
                let fall = top > lower;
                let flow = if fall {
                    palette.falling
                } else {
                    palette.flowing
                };
                let x = x0 - 1 + i as i32;
                let z = z0 - 1 + j as i32;
                let end = top.min(max_y);
                let mut y = lower.max(min_y);
                while y <= end {
                    let pos = [x, y, z];
                    let Some(old) = context.block(pos) else {
                        return Ok(false);
                    };
                    if old.block() == palette.bedrock || (!fall && !context.is_air(old)) {
                        y += 1;
                        continue;
                    }
                    if !context.set_block(pos, flow, flags) {
                        return Ok(false);
                    }
                    y += 1;
                }
            }
        }

        Ok(placed > 0)
    }
}

fn load_version(entry: &DatapackEntry) -> Option<&str> {
    match entry.get("version") {
        Some(DatapackValue::Text(text)) => Some(text.as_str()),
        _ => None,
    }
}

fn parse_version(entry: &DatapackEntry) -> Result<GenVersion, String> {
    let raw = load_version(entry).unwrap_or_else(|| DEFAULT_VERSION.as_str());
    let version = GenVersion::parse(raw)
        .ok_or_else(|| format!("litospherity:water: unknown generator version '{raw}'"))?;
    if version == GenVersion::V1 {
        return Err("litospherity:water: generator version 'v1' is not supported".to_owned());
    }
    Ok(version)
}

/// `dimension()` is not backed yet; the scientific preset is 512 tall.
fn mode_for_height(min_y: i32, max_y: i32) -> Mode {
    if max_y.saturating_sub(min_y) > 384 {
        Mode::Scientific
    } else {
        Mode::Gameplay
    }
}

fn side_index(k: usize, dx: isize, dz: isize) -> usize {
    (k as isize + dz * SIDE as isize + dx) as usize
}

/// Диапазон Y, который заливка может заполнить водой: от `from` вниз до
/// `min_y.max(floor + 1)`. Сам `floor` (смоделированное дно) водой никогда не
/// становится: если блок дна вырезан пещерой, проход `under` восстанавливает
/// его в `floor`, а не топит и не прогрызает воздух под дном.
fn fill_range(from: i32, floor: i32, min_y: i32) -> (i32, i32) {
    (from, min_y.max(floor.saturating_add(1)))
}

/// Максимальный верх стенки для стыка, начинающегося в `bottom`: стыки
/// высотой больше `MAX_SEAL_WALL_HEIGHT` блоков герметизировать нельзя.
fn seal_fill_top(bottom: i32, top: i32) -> Option<i32> {
    if top - bottom + 1 > MAX_SEAL_WALL_HEIGHT {
        None
    } else {
        Some(top)
    }
}

/// Допустим верх стенки: `seal_fill_top` пускает только короткие
/// стыки, а `wall_top_cap` не даёт стенке вырасти выше соседа.
fn seal_fill_top_capped(bottom: i32, top: i32, wall_top_cap: i32) -> Option<i32> {
    let top = seal_fill_top(bottom, top)?;
    let top = top.min(wall_top_cap);
    if top < bottom { None } else { Some(top) }
}

/// Реальное положение соседа ниже дна колонки: на соседе ничего не ставим.
fn solid_below_lowest(s: i32, lowest: i32) -> bool {
    s + MAX_SEAL_WALL_HEIGHT < lowest
}

/// Верхняя граница стенки для соседа: не выше `solid_y + MAX_SEAL_WALL_HEIGHT`,
/// или `top`, когда рельеф соседа не найден.
fn wall_top_cap_of(top: i32, solid_y: Option<i32>) -> i32 {
    match solid_y {
        Some(s) => (s + MAX_SEAL_WALL_HEIGHT).min(top),
        None => top,
    }
}

/// `clamp_top` из реальных поверхностей сухих соседей: минимум из
/// `solid_y + MAX_SEAL_WALL_HEIGHT`.
fn clamp_top_from_solids(solids: &[Option<i32>]) -> Option<i32> {
    let mut min: Option<i32> = None;
    for s in solids.iter().flatten() {
        let supported = s.saturating_add(MAX_SEAL_WALL_HEIGHT);
        min = Some(match min {
            Some(c) => c.min(supported),
            None => supported,
        });
    }
    min
}

/// Начало диапазона блоков колонки, которые нужно превратить в падающую воду.
fn falling_start(clamp_top: i32, lowest: i32) -> i32 {
    (clamp_top + 1).max(lowest)
}

/// Первый нетвёрдый/твёрдый блок сверху вниз от `top` (до
/// `min_y.max(lowest - 8)`), то есть реальная поверхность сухого соседа.
fn dry_neighbor_surface(
    context: &mut dyn FeatureContext,
    x: i32,
    z: i32,
    top: i32,
    lowest: i32,
    min_y: i32,
) -> Option<i32> {
    let stop = min_y.max(lowest - 8);
    let mut y = top;
    while y >= stop {
        if let Some(old) = context.block([x, y, z])
            && !context.is_air(old)
        {
            return Some(y);
        }
        y -= 1;
    }
    None
}

/// Блок рядом с `(x, z)` для выбора материала стенки: поверхность по
/// `OceanFloorWg`, иначе блок ниже `top`, когда OceanFloorWg ведёт в воздух.
fn wall_reference(
    context: &mut dyn FeatureContext,
    x: i32,
    z: i32,
    top: i32,
) -> Option<BlockState> {
    let mut reference = context
        .height(HeightmapType::OceanFloorWg, x, z)
        .and_then(|height| context.block([x, height - 1, z]));
    let needs_fallback = match reference {
        Some(block) => context.is_air(block),
        None => true,
    };
    if needs_fallback
        && let Some(block) = context.block([x, top, z])
        && !context.is_air(block)
    {
        reference = Some(block);
    }
    reference.or_else(|| context.block([x, top + 1, z]))
}

/// Natural open ocean: the floor heightmap is below the sea and the vanilla
/// water block is already present at sea level.
fn is_open_ocean(context: &mut dyn FeatureContext, palette: &Palette, x: i32, z: i32) -> bool {
    context
        .height(HeightmapType::OceanFloorWg, x, z)
        .is_some_and(|height| height < SEA_LEVEL)
        && context.block([x, SEA_LEVEL - 1, z]) == Some(palette.water)
}

/// Highest incoming fluid block, or `NONE`.
///
/// A river neighbour higher than our column predicts falling water up to
/// `upper - 1` for any drop of 2+ blocks; a one-block step needs a predicted
/// upper source at this face and keeps `lower`.
fn incoming_top(columns: &[WaterColumn; SIDE * SIDE], k: usize) -> i32 {
    let lower = columns[k].level;
    let mut top = WaterColumn::NONE;
    for (dx, dz) in SIDES {
        let neighbour = columns[side_index(k, dx, dz)];
        let upper = neighbour.level;
        if neighbour.kind != SurfaceKind::River || upper <= lower {
            continue;
        }
        if upper.saturating_sub(lower) >= 2 {
            top = top.max(upper - 1);
        } else if columns[k].kind == SurfaceKind::River && upper == lower + 1 {
            top = top.max(lower);
        }
    }
    top
}

/// ВВ2: что положить на дно под нижним источником, `None` — оставить грунт.
///
/// Делегирует единой формуле [`crate::ab_water::resolved_bed_material`]:
/// старицы получают глину при `patch_noise >= 0.35`, болото и соль —
/// проплешины родного грунта (никаких 100 % ковров), вади — пятна
/// гравия/песка/подмыва, подмытый берег (`Underwash`) не теряется
/// фильтрами.
fn bed_material(seed: u64, x: i32, z: i32, column: &WaterColumn) -> Option<BedMaterial> {
    crate::ab_water::resolved_bed_material(seed, x, z, column)
}

/// ВВ2: параметры для выбора материала герметизирующей стенки.
#[derive(Clone, Copy)]
struct WallProbe {
    x: i32,
    z: i32,
    top: i32,
    shore: Option<BlockState>,
    special: bool,
}

fn wall_materials(
    context: &mut dyn FeatureContext,
    palette: &Palette,
    probe: &WallProbe,
) -> (BlockState, BlockState) {
    let WallProbe {
        x,
        z,
        top,
        shore,
        special,
    } = *probe;
    if special {
        let material = shore.unwrap_or(palette.dirt);
        return (material, material);
    }
    // В первую очередь смотрим на реальную породу/поверхность склона:
    // блок рядом (`OceanFloorWg - 1`), иначе блок ниже `top`.
    let Some(reference) = wall_reference(context, x, z, top) else {
        return (palette.dirt, palette.dirt);
    };
    let key = reference.block();
    wall_pair(key, palette, reference)
}

/// Выбор пары материалов для стенки по блоку поверхности соседа.
fn wall_pair(key: BlockKey, palette: &Palette, reference: BlockState) -> (BlockState, BlockState) {
    if key == palette.stone.block() {
        (palette.stone, palette.stone)
    } else if key == palette.surfaces[GRASS_SURFACE]
        || key == palette.surfaces[PODZOL_SURFACE]
        || key == palette.surfaces[MYCELIUM_SURFACE]
        || key == palette.surfaces[MOSS_SURFACE]
    {
        (palette.grass, palette.dirt)
    } else if key == palette.surfaces[COARSE_DIRT_SURFACE]
        || key == palette.surfaces[ROOTED_DIRT_SURFACE]
        || key == palette.surfaces[MUD_SURFACE]
        || key == palette.surfaces[DIRT_SURFACE]
    {
        (palette.dirt, palette.dirt)
    } else if key == palette.surfaces[SNOW_SURFACE] {
        (palette.snow, palette.dirt)
    } else if key == palette.surfaces[SAND_SURFACE] {
        // sand: use the reference.
        (reference, palette.dirt)
    } else if palette.is_surface(key) {
        (palette.dirt, palette.dirt)
    } else {
        // red_sand / gravel etc: use the reference.
        (reference, palette.dirt)
    }
}

fn material_id(material: BedMaterial) -> Option<&'static str> {
    Some(match material {
        BedMaterial::None => return None,
        BedMaterial::Sand => "minecraft:sand",
        BedMaterial::Gravel => "minecraft:gravel",
        BedMaterial::Clay => "minecraft:clay",
        BedMaterial::Cobble => "minecraft:gravel",
        BedMaterial::Mud => "minecraft:mud",
        BedMaterial::Moss => "minecraft:moss_block",
        BedMaterial::Tuff => "minecraft:tuff",
        BedMaterial::Salt => "minecraft:calcite",
        BedMaterial::Underwash => "minecraft:coarse_dirt",
    })
}

const SURFACE_BLOCKS: [&str; 12] = [
    "minecraft:grass_block",
    "minecraft:podzol",
    "minecraft:mycelium",
    "minecraft:coarse_dirt",
    "minecraft:rooted_dirt",
    "minecraft:moss_block",
    "minecraft:snow_block",
    "minecraft:dirt_path",
    "minecraft:farmland",
    "minecraft:mud",
    "minecraft:sand",
    "minecraft:dirt",
];

#[derive(Clone, Copy, Debug)]
struct Keys {
    air: BlockKey,
    water: BlockKey,
    stone: BlockKey,
    dirt: BlockKey,
    bedrock: BlockKey,
    materials: [Option<BlockKey>; 10],
    surfaces: [BlockKey; SURFACE_BLOCKS.len()],
}

impl Keys {
    fn palette(&self, context: &dyn FeatureContext) -> Palette {
        let mut materials = [None; 10];
        for (slot, key) in materials.iter_mut().zip(self.materials) {
            *slot = key.map(|key| context.state(key));
        }
        Palette {
            air: context.state(self.air),
            water: context.state(self.water),
            flowing: context.state_with(self.water, &[("level", "7")]),
            // У `minecraft:water` нет свойства `falling` — падающая вода задаётся
            // уровнем `8` (биты 8..=15 в ванили/Horizon).
            falling: context.state_with(self.water, &[("level", "8")]),
            stone: context.state(self.stone),
            dirt: context.state(self.dirt),
            grass: context.state(self.surfaces[GRASS_SURFACE]),
            snow: context.state(self.surfaces[SNOW_SURFACE]),
            bedrock: self.bedrock,
            materials,
            surfaces: self.surfaces,
        }
    }
}

struct Palette {
    air: BlockState,
    water: BlockState,
    flowing: BlockState,
    falling: BlockState,
    stone: BlockState,
    dirt: BlockState,
    grass: BlockState,
    snow: BlockState,
    bedrock: BlockKey,
    materials: [Option<BlockState>; 10],
    surfaces: [BlockKey; SURFACE_BLOCKS.len()],
}

impl Palette {
    fn material_state(&self, material: BedMaterial) -> Option<BlockState> {
        self.materials
            .get(material.code() as usize)
            .copied()
            .flatten()
    }

    fn is_surface(&self, block: BlockKey) -> bool {
        self.surfaces.contains(&block)
    }

    fn is_gravity(&self, block: BlockKey) -> bool {
        self.material_state(BedMaterial::Sand)
            .is_some_and(|s| s.block() == block)
            || self
                .material_state(BedMaterial::Gravel)
                .is_some_and(|s| s.block() == block)
    }

    /// ВВ2: верхний слой почвы, который под водой логично заменить землёй.
    fn is_topsoil(&self, block: BlockKey) -> bool {
        block == self.surfaces[GRASS_SURFACE]
            || block == self.surfaces[PODZOL_SURFACE]
            || block == self.surfaces[MYCELIUM_SURFACE]
            || block == self.surfaces[MOSS_SURFACE]
            || block == self.surfaces[SNOW_SURFACE]
    }
}

/// Biome modifier adding `litospherity:water` to overworld `raw_generation`.
pub fn biome_modifier() -> BiomeModifier {
    BiomeModifier {
        biomes: vec!["#minecraft:is_overworld".to_owned()],
        operation: BiomeModifierOperation::AddFeatures {
            features: vec!["litospherity:water".to_owned()],
            step: "raw_generation".to_owned(),
        },
    }
}

/// Убирает ванильный «водный шлак», который портит наши реки и озёра:
/// случайные источники воды/лавы, поверхностные лавовые озёра и диски
/// песка/гравия/глины (последние конфликтуют с собственной раскладкой
/// материалов `litospherity:water`).
///
/// Один вызов `RemoveFeatures` на шаг генерации: у каждого списка свой шаг,
/// чтобы удаление не задевало лишние шаги. `steps: []` означал бы «из всех
/// шагов», но явные шаги читаются проще и не мешают модам, добавляющим те же
/// фичи в другие шаги.
pub fn remove_vanilla_water_junk_modifier() -> Vec<BiomeModifier> {
    vec![
        // `minecraft:spring_water` / `minecraft:spring_lava` — случайные
        // ключи и лужи lava-источников в пещерах и на склонах.
        BiomeModifier {
            biomes: vec!["#minecraft:is_overworld".to_owned()],
            operation: BiomeModifierOperation::RemoveFeatures {
                features: vec![
                    "minecraft:spring_water".to_owned(),
                    "minecraft:spring_lava".to_owned(),
                ],
                steps: vec!["fluid_springs".to_owned()],
            },
        },
        // `minecraft:lake_lava_surface` — поверхностные лавовые озёра.
        BiomeModifier {
            biomes: vec!["#minecraft:is_overworld".to_owned()],
            operation: BiomeModifierOperation::RemoveFeatures {
                features: vec!["minecraft:lake_lava_surface".to_owned()],
                steps: vec!["lakes".to_owned()],
            },
        },
        // Диски песка/гравия/глины: свою раскладку пятен делает
        // `litospherity:water` (ВВ2), ванильные диски только ломают её.
        BiomeModifier {
            biomes: vec!["#minecraft:is_overworld".to_owned()],
            operation: BiomeModifierOperation::RemoveFeatures {
                features: vec![
                    "minecraft:disk_sand".to_owned(),
                    "minecraft:disk_gravel".to_owned(),
                    "minecraft:disk_clay".to_owned(),
                ],
                steps: vec!["underground_ores".to_owned()],
            },
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use litho_core::FlowClass;

    fn column(level: i32, kind: SurfaceKind, flow: FlowClass) -> WaterColumn {
        WaterColumn {
            level,
            kind,
            flow,
            ..WaterColumn::default()
        }
    }

    #[test]
    fn material_mapping_matches_java() {
        assert_eq!(material_id(BedMaterial::None), None);
        assert_eq!(material_id(BedMaterial::Sand), Some("minecraft:sand"));
        assert_eq!(material_id(BedMaterial::Gravel), Some("minecraft:gravel"));
        assert_eq!(material_id(BedMaterial::Clay), Some("minecraft:clay"));
        assert_eq!(material_id(BedMaterial::Cobble), Some("minecraft:gravel"));
        assert_eq!(material_id(BedMaterial::Mud), Some("minecraft:mud"));
        assert_eq!(material_id(BedMaterial::Moss), Some("minecraft:moss_block"));
        assert_eq!(material_id(BedMaterial::Tuff), Some("minecraft:tuff"));
        assert_eq!(material_id(BedMaterial::Salt), Some("minecraft:calcite"));
        assert_eq!(
            material_id(BedMaterial::Underwash),
            Some("minecraft:coarse_dirt")
        );
    }

    #[test]
    fn material_mapping_has_no_cobblestone() {
        for material in [
            BedMaterial::Sand,
            BedMaterial::Gravel,
            BedMaterial::Clay,
            BedMaterial::Cobble,
            BedMaterial::Mud,
            BedMaterial::Moss,
            BedMaterial::Tuff,
            BedMaterial::Salt,
            BedMaterial::Underwash,
        ] {
            if let Some(id) = material_id(material) {
                assert_ne!(id, "minecraft:cobblestone");
            }
        }
    }

    #[test]
    fn seal_fill_top_allows_only_short_seams() {
        assert_eq!(seal_fill_top(10, 10), Some(10));
        assert_eq!(seal_fill_top(10, 11), Some(11));
        assert_eq!(seal_fill_top(10, 12), None);
        assert_eq!(seal_fill_top(10, 13), None);
    }

    #[test]
    fn seal_fill_top_capped_joins_length_and_neighbor_cap() {
        // Стык из двух блоков (10..=11) проходит, хотя бы капа соседа не мешает.
        assert_eq!(seal_fill_top_capped(10, 11, 20), Some(11));
        // Три блока — слишком высокий стык, даже если капа позволяет.
        assert_eq!(seal_fill_top_capped(10, 12, 20), None);
        // Стык короткий, но сосед ограничивает его сверху.
        assert_eq!(seal_fill_top_capped(10, 11, 10), Some(10));
        assert_eq!(seal_fill_top_capped(10, 11, 9), None);
        // Капа ниже начала стыка — стенки не строим.
        assert_eq!(seal_fill_top_capped(10, 12, 10), None);
        assert_eq!(seal_fill_top_capped(10, 13, 12), None);
    }

    #[test]
    fn wall_top_cap_of_uses_neighbor_support() {
        assert_eq!(wall_top_cap_of(20, None), 20);
        assert_eq!(wall_top_cap_of(20, Some(15)), 17);
        assert_eq!(wall_top_cap_of(12, Some(15)), 12);
    }

    #[test]
    fn solid_below_lowest_uses_max_seal_wall_height() {
        assert!(solid_below_lowest(5, 10));
        assert!(!solid_below_lowest(8, 10));
        assert!(!solid_below_lowest(20, 10));
    }

    #[test]
    fn clamp_top_from_solids_takes_min_support() {
        assert_eq!(clamp_top_from_solids(&[]), None);
        assert_eq!(clamp_top_from_solids(&[Some(5)]), Some(7));
        assert_eq!(clamp_top_from_solids(&[None, Some(8)]), Some(10));
        assert_eq!(clamp_top_from_solids(&[Some(5), Some(8)]), Some(7));
        assert_eq!(
            clamp_top_from_solids(&[Some(4), Some(6), Some(30)]),
            Some(6)
        );
    }

    #[test]
    fn falling_start_is_clamped_by_lowest() {
        assert_eq!(falling_start(7, 10), 10);
        assert_eq!(falling_start(8, 10), 10);
        assert_eq!(falling_start(12, 10), 13);
    }

    #[test]
    fn is_rocky_ignores_cobble() {
        let cobble = river_column(BedMaterial::Cobble, FlowClass::Calm);
        assert!(!crate::ab_water::is_rocky_column(&cobble));
    }

    #[test]
    fn surface_blocks_include_dirt_but_not_stone() {
        assert!(SURFACE_BLOCKS.contains(&"minecraft:dirt"));
        assert!(!SURFACE_BLOCKS.contains(&"minecraft:stone"));
    }

    #[test]
    fn mode_follows_level_height() {
        assert_eq!(mode_for_height(-64, 319), Mode::Gameplay);
        assert_eq!(mode_for_height(-64, 447), Mode::Scientific);
    }

    #[test]
    fn config_version_defaults_and_parses() {
        let empty = DatapackEntry { values: vec![] };
        assert_eq!(parse_version(&empty).unwrap(), GenVersion::V1DevW2);

        let explicit = DatapackEntry {
            values: vec![(
                "version".to_owned(),
                DatapackValue::Text("v1-dev-w".to_owned()),
            )],
        };
        assert_eq!(parse_version(&explicit).unwrap(), GenVersion::V1DevW);

        let v1 = DatapackEntry {
            values: vec![("version".to_owned(), DatapackValue::Text("v1".to_owned()))],
        };
        assert!(parse_version(&v1).is_err());

        let unknown = DatapackEntry {
            values: vec![("version".to_owned(), DatapackValue::Text("nope".to_owned()))],
        };
        assert!(parse_version(&unknown).is_err());
    }

    #[test]
    fn incoming_top_only_predicts_river_receivers() {
        let k = 9 * SIDE + 9;
        let mut columns = [WaterColumn::default(); SIDE * SIDE];

        // Tall fall from a river FallTop neighbour into our Plunge pool.
        columns[k] = column(70, SurfaceKind::River, FlowClass::Plunge);
        columns[side_index(k, 1, 0)] = column(75, SurfaceKind::River, FlowClass::FallTop);
        assert_eq!(incoming_top(&columns, k), 74);

        // A one-block river step needs the predicted upper source.
        columns[side_index(k, 1, 0)] = column(71, SurfaceKind::River, FlowClass::Riffle);
        assert_eq!(incoming_top(&columns, k), 70);

        // A lake above is not a river receiver.
        columns[side_index(k, 1, 0)] = column(75, SurfaceKind::Lake, FlowClass::FallTop);
        assert_eq!(incoming_top(&columns, k), WaterColumn::NONE);

        // A lower or equal river is not incoming.
        columns[side_index(k, 1, 0)] = column(70, SurfaceKind::River, FlowClass::FallTop);
        assert_eq!(incoming_top(&columns, k), WaterColumn::NONE);
    }

    #[test]
    fn incoming_top_allows_unmarked_tall_drops() {
        let k = 9 * SIDE + 9;
        let mut columns = [WaterColumn::default(); SIDE * SIDE];

        // Any river neighbour with a drop of 2+ blocks predicts `upper - 1`,
        // regardless of the neighbour's flow class.
        columns[k] = column(70, SurfaceKind::River, FlowClass::Riffle);
        columns[side_index(k, 1, 0)] = column(72, SurfaceKind::River, FlowClass::Riffle);
        assert_eq!(incoming_top(&columns, k), 71);

        // A cascade slope (Cascade -> Cascade) with a drop of 2+ blocks.
        columns[side_index(k, 1, 0)] = column(75, SurfaceKind::River, FlowClass::Cascade);
        assert_eq!(incoming_top(&columns, k), 74);
    }

    #[test]
    fn vv2_patch_noise_is_deterministic_and_covers_a_quarter_of_the_bank() {
        for x in -40..40 {
            for z in -40..40 {
                assert_eq!(patch_noise(7, x, z), patch_noise(7, x, z));
            }
        }
        assert_ne!(patch_noise(7, 3, 4), patch_noise(8, 3, 4));

        let mut hits = 0_u32;
        let mut total = 0_u32;
        for x in -64..64 {
            for z in -64..64 {
                total += 1;
                if patch_noise(42, x, z) >= ORDINARY_SHORE_THRESHOLD {
                    hits += 1;
                }
            }
        }
        let coverage = f64::from(hits) / f64::from(total);
        assert!(
            (0.20..=0.35).contains(&coverage),
            "ordinary shore coverage {coverage} out of 20..35 %"
        );
    }

    fn river_column(bed_mat: BedMaterial, flow: FlowClass) -> WaterColumn {
        WaterColumn {
            body: WaterBody::River,
            bed_mat,
            shore_mat: bed_mat,
            ..column(70, SurfaceKind::River, flow)
        }
    }

    #[test]
    fn vv2_bed_keeps_native_ground_and_prefers_gravel_in_riffles() {
        let calm = river_column(BedMaterial::Sand, FlowClass::Calm);
        let (mut natural, mut patched) = (0_u32, 0_u32);
        for x in -48..48 {
            for z in -48..48 {
                match bed_material(11, x, z, &calm) {
                    None => natural += 1,
                    Some(material) => {
                        assert!(matches!(
                            material,
                            BedMaterial::Sand | BedMaterial::Gravel | BedMaterial::Clay
                        ));
                        patched += 1;
                    }
                }
            }
        }
        assert!(
            natural > 0 && patched > 0,
            "calm bed must mix ground and patches"
        );

        let riffle = river_column(BedMaterial::Gravel, FlowClass::Riffle);
        let mut rocky = 0_u32;
        for x in -48..48 {
            for z in -48..48 {
                if let Some(material) = bed_material(11, x, z, &riffle) {
                    assert!(matches!(material, BedMaterial::Gravel | BedMaterial::Sand));
                    rocky += 1;
                }
            }
        }
        assert!(
            rocky > 96 * 96 * 70 / 100,
            "riffle must be mostly gravel/sand, got {rocky}"
        );

        let rapid = river_column(BedMaterial::Sand, FlowClass::Rapid);
        for x in -16..16 {
            for z in -16..16 {
                if let Some(material) = bed_material(5, x, z, &rapid) {
                    assert!(matches!(material, BedMaterial::Gravel | BedMaterial::Sand));
                }
            }
        }
    }

    #[test]
    fn vv2_special_materials_are_preserved_with_gaps() {
        // Кратер и термокарст всегда сохраняют свой материал: их раскладка
        // не размывается пятнами.
        for (body, kind, material) in [
            (WaterBody::Crater, SurfaceKind::Lake, BedMaterial::Tuff),
            (WaterBody::Thermokarst, SurfaceKind::Lake, BedMaterial::Mud),
        ] {
            let column = WaterColumn {
                body,
                bed_mat: material,
                shore_mat: material,
                ..column(70, kind, FlowClass::Calm)
            };
            for x in -12..12 {
                for z in -12..12 {
                    assert_eq!(bed_material(3, x, z, &column), Some(material));
                }
            }
        }
        // Болото: никакого сплошного ковра — Mud с проплешинами родного
        // грунта и глины (~20-25 % дна не покрыто мхом/ила).
        let swamp = WaterColumn {
            body: WaterBody::Swamp,
            bed_mat: BedMaterial::Mud,
            shore_mat: BedMaterial::Moss,
            ..column(70, SurfaceKind::Swamp, FlowClass::Calm)
        };
        let (mut mud, mut clay, mut native) = (0_u32, 0_u32, 0_u32);
        for x in -48..48 {
            for z in -48..48 {
                match bed_material(3, x, z, &swamp) {
                    Some(BedMaterial::Mud) => mud += 1,
                    Some(BedMaterial::Clay) => clay += 1,
                    None => native += 1,
                    other => panic!("swamp bed must not place {other:?}"),
                }
            }
        }
        let total = mud + clay + native;
        assert!(mud > 0 && clay > 0 && native > 0, "swamp needs all three zones");
        let native_share = f64::from(native + clay) / f64::from(total);
        assert!(
            (0.10..=0.45).contains(&native_share),
            "swamp gaps {native_share} out of 10..45 %"
        );
        // Солёное озеро: соль с редкими проплешинами песка.
        let salt = WaterColumn {
            body: WaterBody::SaltLake,
            bed_mat: BedMaterial::Salt,
            shore_mat: BedMaterial::Salt,
            ..column(70, SurfaceKind::SaltLake, FlowClass::Calm)
        };
        let (mut salt_cells, mut sand) = (0_u32, 0_u32);
        for x in -48..48 {
            for z in -48..48 {
                match bed_material(3, x, z, &salt) {
                    Some(BedMaterial::Salt) => salt_cells += 1,
                    Some(BedMaterial::Sand) => sand += 1,
                    other => panic!("salt lake bed must not place {other:?}"),
                }
            }
        }
        let total = salt_cells + sand;
        let sand_share = f64::from(sand) / f64::from(total);
        assert!(
            (0.05..=0.40).contains(&sand_share),
            "salt gaps {sand_share} out of 5..40 %"
        );
        // Солёное озеро с гравием (котловина) тоже не теряет свой материал.
        let rocky_lake = WaterColumn {
            body: WaterBody::HighlandLake,
            bed_mat: BedMaterial::Gravel,
            shore_mat: BedMaterial::Gravel,
            ..column(90, SurfaceKind::Lake, FlowClass::Calm)
        };
        for x in -12..12 {
            for z in -12..12 {
                assert!(matches!(
                    bed_material(3, x, z, &rocky_lake),
                    None | Some(BedMaterial::Gravel | BedMaterial::Sand)
                ));
            }
        }
    }

    #[test]
    fn vv2_oxbow_bed_is_clay_over_ground() {
        // Старица: глина при `patch_noise >= 0.35`, иначе родной грунт.
        let oxbow = WaterColumn {
            body: WaterBody::Oxbow,
            bed_mat: BedMaterial::None,
            shore_mat: BedMaterial::Sand,
            ..column(70, SurfaceKind::Lake, FlowClass::Calm)
        };
        let (mut clay, mut native) = (0_u32, 0_u32);
        for x in -48..48 {
            for z in -48..48 {
                match bed_material(3, x, z, &oxbow) {
                    Some(BedMaterial::Clay) => clay += 1,
                    None => native += 1,
                    other => panic!("oxbow bed must not place {other:?}"),
                }
            }
        }
        assert!(clay > 0 && native > 0, "oxbow needs clay patches and ground");
        let clay_share = f64::from(clay) / f64::from(clay + native);
        assert!(
            (0.30..=0.80).contains(&clay_share),
            "oxbow clay share {clay_share} out of 30..80 %"
        );
    }

    #[test]
    fn vv2_underwash_survives_the_patch_filters() {
        // Подмытый яр не теряется: и дно, и берег красятся `coarse_dirt`.
        let underwash = WaterColumn {
            body: WaterBody::River,
            bed_mat: BedMaterial::Underwash,
            shore_mat: BedMaterial::Underwash,
            ..column(70, SurfaceKind::River, FlowClass::Calm)
        };
        for x in -12..12 {
            for z in -12..12 {
                assert_eq!(bed_material(3, x, z, &underwash), Some(BedMaterial::Underwash));
            }
        }
        assert!(is_special_shore(&underwash));
        // Порог спецматериала на берегу подняли: 0.38/0.58.
        assert!((SPECIAL_SHORE_THRESHOLD - 0.38).abs() < 1e-9);
        assert!((SPECIAL_SHORE_TOP_THRESHOLD - 0.58).abs() < 1e-9);
    }

    #[test]
    fn vv2_dry_wadi_bed_is_patchy_and_shore_is_sand() {
        // Сухое вади: пятна гравия/песка/подмыва, ~24 % родного грунта,
        // берег — всегда песок.
        let wadi = WaterColumn {
            body: WaterBody::DryBasin,
            bed_mat: BedMaterial::Gravel,
            shore_mat: BedMaterial::Sand,
            ..column(70, SurfaceKind::DryBasin, FlowClass::Calm)
        };
        let (mut patched, mut native) = (0_u32, 0_u32);
        for x in -48..48 {
            for z in -48..48 {
                match bed_material(3, x, z, &wadi) {
                    Some(
                        BedMaterial::Gravel
                        | BedMaterial::Sand
                        | BedMaterial::Underwash,
                    ) => patched += 1,
                    None => native += 1,
                    other => panic!("wadi bed must not place {other:?}"),
                }
            }
        }
        assert!(patched > 0 && native > 0);
        let native_share = f64::from(native) / f64::from(patched + native);
        assert!(
            (0.10..=0.45).contains(&native_share),
            "wadi native share {native_share} out of 10..45 %"
        );
        assert_eq!(
            crate::ab_water::resolved_shore_material(3, 7, -9, &wadi, false),
            Some(BedMaterial::Sand)
        );
    }

    #[test]
    fn fill_range_stops_on_the_bed_and_never_tunnels_below_it() {
        // River at level 66 with its bed at 64: water only at y=65; y=64 is the
        // bed block (bed material or, when missing, the restored stone).
        assert_eq!(fill_range(65, 64, -64), (65, 65));
        // Higher bed: every block strictly above the bed is water.
        assert_eq!(fill_range(70, 64, -64), (70, 65));
        // Bed below the world floor: fill stops at min_y.
        assert_eq!(fill_range(65, -70, -64), (65, -64));
    }

    #[test]
    fn carved_bed_is_restored_at_floor_not_plugged_below_a_cave() {
        // Column: water level 66, modeled bed 64 (`floor`), vanilla cave carved
        // 60..=63 right under it and the bed block itself missing (air).
        let (from, floor, min_y) = (65, 64, -64);
        let mut blocks: std::collections::BTreeMap<i32, &'static str> =
            (55..=63).map(|y| (y, "air")).collect();
        blocks.insert(64, "air");
        blocks.insert(59, "stone");

        let (top, bottom) = fill_range(from, floor, min_y);
        let mut lowest = from + 1;
        let mut y = top;
        while y >= bottom {
            if blocks.get(&y).copied().unwrap_or("air") == "bedrock" {
                break;
            }
            blocks.insert(y, "water");
            lowest = y;
            y -= 1;
        }
        assert_eq!(lowest, 65);
        let under = lowest - 1;
        if blocks[&under] == "air" {
            blocks.insert(under, "stone");
        }
        assert_eq!(blocks[&65], "water");
        assert_eq!(
            blocks[&64], "stone",
            "missing bed is restored at the bed level"
        );
        for y in 60..=63 {
            assert_eq!(blocks[&y], "air", "cave under the bed stays dry at y={y}");
        }
        assert_eq!(blocks[&59], "stone");
    }
}
