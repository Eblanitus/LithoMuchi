//! Кора и макрорельеф (план 7.4, задачи T22–T24).
//!
//! Всё считается локально: поле материка `κ`, базовая высота коры, профили
//! границ U1–U7, горячие точки с цепочками, детализация и итоговые `e`, `M`,
//! `Pl`, `ι`. Высота в километрах условной планеты; в блоки игры её переведёт
//! ванильный генератор через параметры C/E/W (7.9, T41–T43).

use std::rc::Rc;

use crate::hash::{hash3, splitmix64, unit};
use crate::math::{Vec2, clamp01, dexp, smoothstep};
use crate::noise::{fbm2, fbm2_unit, ridged2};
use crate::params::Params;
use crate::plates::{
    BoundaryType, Plate, PlateSample, boundary_type, boundary_weights_from_chi, continent_field,
    continent_fraction, junction_query, plate_query, seeds_in_cell,
};
use crate::seed::{
    CellRng, SALT_BOUNDARY_SIDE, SALT_CRUST_DETAIL, SALT_CRUST_KAPPA, SALT_CRUST_PASS,
    SALT_HOTSPOT, cell_hash, subseed,
};

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct CrustSample {
    /// Смешанное поле материка, макро-единицы до берега.
    pub kappa_l: f64,
    /// Высота, км: −11 (жёлоб) … 0 (море) … +7 (пики).
    pub e_km: f64,
    /// «Горность» 0…1.
    pub mountain: f64,
    /// «Плато» 0…1.
    pub plateau: f64,
    /// T120: оценка |∇Pl| по знаковым профилям плато, 1/L. Сумма модулей
    /// вкладов B/C консервативна и не зависит от порядка соседей.
    pub plateau_gradient: f64,
    /// Приближённое расстояние вглубь от берега, L.
    pub iota_l: f64,
    /// Веса k1…k7 у ближайших границ (для отладки и будущих слоёв).
    pub boundary_weights: [f64; 7],
    /// T120: непрерывная сумма весов рифта k5 по границам B/C. В отличие от
    /// `boundary_weights[4]` не скачет при смене ближайшего соседа на стыке.
    pub rift_weight: f64,
    /// Доля материковой коры χ в точке (из того же κ, что и высота).
    pub chi: f64,
    /// Разложение высоты по физическим вкладам, км (Д-022).
    pub e_base_km: f64,
    pub boundary_u_km: f64,
    pub hotspot_km: f64,
    pub detail_km: f64,
    /// Какая плита «сверху» на ближайшей границе и знаковое расстояние σ.
    pub upper_is_a: bool,
    pub sigma_b_l: f64,
    /// Идентификаторы плит A/B/C и их χ из κ_plate (Д-012).
    pub plate_ids: [u64; 3],
    pub chi_plates: [f64; 3],
}

/// `exp(−(x/w)²)` на детерминированной экспоненте.
fn gauss(x: f64, width: f64) -> f64 {
    let t = x / width;
    dexp(-(t * t))
}

/// Поле материка одной плиты: эллипс плюс крупный шум береговой линии (7.4.1).
/// Д-027: один и тот же шум κ нужен и `kappa_global`, и трём `kappa_plate`.
/// Раньше он считался 4 раза на точку (33 × 4 за луче влаги).
fn kappa_noise(q: Vec2, seed: u64, params: &Params) -> f64 {
    let c = &params.crust;
    fbm2(
        subseed(seed, SALT_CRUST_KAPPA),
        q.x,
        q.z,
        c.kappa_noise_lambda_l,
        c.kappa_noise_octaves,
        c.kappa_noise_gain,
    )
}

pub fn kappa_plate(plate: &Plate, q: Vec2, seed: u64, params: &Params) -> f64 {
    kappa_plate_with_noise(plate, q, kappa_noise(q, seed, params), params)
}

fn kappa_plate_with_noise(plate: &Plate, q: Vec2, noise: f64, params: &Params) -> f64 {
    let c = &params.crust;
    if !plate.has_continent {
        return c.ocean_kappa_l;
    }
    continent_field(plate, q) + c.kappa_noise_amplitude_l * noise
}

/// Смешивание `κ` через границу плиты: на самом стыке получается среднее,
/// поэтому береговая линия не рвётся (7.4.1).
pub fn kappa_mix(sample: &PlateSample, seed: u64, params: &Params) -> f64 {
    let c = &params.crust;
    let ka = kappa_plate(&sample.a, sample.q, seed, params);
    let mut result = ka;
    if let Some(b) = sample.b {
        let kb = kappa_plate(&b, sample.q, seed, params);
        let blend = 1.0 - smoothstep(0.0, c.blend_width_l, sample.d_ab_l);
        result += c.boundary_mix_factor * sample.w_b * blend * (kb - ka);
    }
    if let Some(c_plate) = sample.c {
        let kc = kappa_plate(&c_plate, sample.q, seed, params);
        let blend = 1.0 - smoothstep(0.0, c.blend_width_l, sample.d_ac_l);
        result += c.boundary_mix_factor * sample.w_c * blend * (kc - result);
    }
    result
}

// Д-027: центры материков в окне 9×9 зависят только от ячейки. 33 точки
// луча влаги лежат в одном окне, поэтому список кэшируется в потоке.
// Порядок обхода и формулы не изменены — ответ побайтово прежний.
type CandidateCache = Option<(u64, u64, i64, i64, i64, Rc<Vec<Plate>>)>;

thread_local! {
    static KAPPA_CANDIDATES: std::cell::RefCell<CandidateCache> =
        const { std::cell::RefCell::new(None) };
}

/// Поле материка как максимум вкладов ближайших плит с материком (Д-012).
///
/// В 7.4.1 `κ` привязано к ближайшей плите, поэтому материк обрезается
/// границами ячеек Вороного и мир выглядит как «один океан с крошками»
/// (12.6). Здесь берутся все центры материков в окне ячеек: континент может
/// лежать на нескольких плитах, как в реальности, а береговая линия больше не
/// повторяет прямолинейные швы. Вклад далёкой плиты ограничен уровнем океана,
/// поэтому смена окна не даёт разрывов на границах ячеек.
pub fn kappa_global(q: Vec2, seed: u64, params: &Params) -> f64 {
    kappa_global_with_noise(q, seed, kappa_noise(q, seed, params), params)
}

fn kappa_global_with_noise(q: Vec2, seed: u64, noise: f64, params: &Params) -> f64 {
    let c = &params.crust;
    let g = params.plates.cell_g_l;
    let radius = c.continent_query_radius_cells;
    let ci = (q.x / g).floor() as i64;
    let cj = (q.z / g).floor() as i64;
    let plates: Rc<Vec<Plate>> = KAPPA_CANDIDATES.with(|cell| {
        let mut slot = cell.borrow_mut();
        if let Some((s, key, i, j, r, plates)) = slot.as_ref() {
            if *s == seed && *key == params.config_key && *i == ci && *j == cj && *r == radius {
                return Rc::clone(plates);
            }
        }
        let mut plates = Vec::new();
        for dj in -radius..=radius {
            for di in -radius..=radius {
                for plate in seeds_in_cell(seed, ci + di, cj + dj, params) {
                    if plate.has_continent {
                        plates.push(plate);
                    }
                }
            }
        }
        let plates = Rc::new(plates);
        *slot = Some((seed, params.config_key, ci, cj, radius, Rc::clone(&plates)));
        plates
    });
    let mut result = c.ocean_kappa_l;
    for plate in plates.iter() {
        let value =
            (continent_field(plate, q) + c.kappa_noise_amplitude_l * noise).max(c.ocean_kappa_l);
        if value > result {
            result = value;
        }
    }
    result
}

/// Базовая высота коры по полю материка (таблица 7.4.2).
pub fn e_base(kappa_l: f64, params: &Params) -> f64 {
    let c = &params.crust;
    if kappa_l >= 0.0 {
        return c.continent_height_km * (1.0 - dexp(-kappa_l / c.continent_scale_l));
    }
    if kappa_l >= -c.shelf_start_l {
        return c.shelf_depth_km * (-kappa_l / c.shelf_start_l);
    }
    if kappa_l >= -c.shelf_end_l {
        let t = smoothstep(0.0, 1.0, -kappa_l - c.shelf_start_l);
        return c.shelf_depth_km - c.slope_drop_km * t;
    }
    c.abyss_depth_km
}

/// Плато с одной стороны столкновения: `plat(σ)` из 7.4.3.
fn plateau_shape(sigma_l: f64, w_col_l: f64) -> f64 {
    smoothstep(-w_col_l, 0.5 * w_col_l, sigma_l)
        * (1.0 - smoothstep(1.2 * w_col_l, 3.5 * w_col_l, sigma_l))
}

/// Производная гладкой ступеньки по её аргументу. Нужна только диагностике
/// уступов T120; на значения высоты v0 не влияет.
fn smoothstep_derivative(lo: f64, hi: f64, x: f64) -> f64 {
    if hi <= lo || x <= lo || x >= hi {
        return 0.0;
    }
    let t = (x - lo) / (hi - lo);
    6.0 * t * (1.0 - t) / (hi - lo)
}

/// |dPl/dσ| для одного профиля столкновения. Расстояние до границы меняется с
/// единичным градиентом по макро-координате, поэтому это оценка |∇Pl|.
fn plateau_shape_gradient(sigma_l: f64, w_col_l: f64) -> f64 {
    let rise = smoothstep(-w_col_l, 0.5 * w_col_l, sigma_l);
    let fall = smoothstep(1.2 * w_col_l, 3.5 * w_col_l, sigma_l);
    let d_rise = smoothstep_derivative(-w_col_l, 0.5 * w_col_l, sigma_l);
    let d_fall = smoothstep_derivative(1.2 * w_col_l, 3.5 * w_col_l, sigma_l);
    (d_rise * (1.0 - fall) - rise * d_fall).abs()
}

/// Знаковое расстояние σ до границы, привязанное к **паре** плит, а не к
/// ближайшей плите (Д-022). `d_l` из `plate_query` неотрицателен: при смене
/// A↔B знак терялся, а вместе с ним переворачивались все профили U2/U3/U6 —
/// жёлоб и островная дуга появлялись/исчезали целиком за один блок.
///
/// Каноническая нормаль задаётся порядком id: при перестановке A↔B и порядок,
/// и знак `beta` меняются, поэтому `σ` остаётся тем же. Дополнительный знак
/// берётся из возраста пары (младшая плита сверху) или из хэша пары — оба
/// симметричны и не зависят от того, кто сейчас «A».
fn boundary_sigma(a: &Plate, neighbor: &Plate, d_l: f64, seed: u64) -> f64 {
    let low = a.id.min(neighbor.id);
    let high = a.id.max(neighbor.id);
    let (age_low, age_high) = if a.id == low {
        (a.age, neighbor.age)
    } else {
        (neighbor.age, a.age)
    };
    let flip = if (age_low - age_high).abs() > 1e-12 {
        age_low < age_high
    } else {
        hash3(
            subseed(seed, SALT_BOUNDARY_SIDE),
            low as i64,
            high as i64,
            0,
        ) & 1
            == 1
    };
    let canonical = if a.id < neighbor.id { -d_l } else { d_l };
    if flip { -canonical } else { canonical }
}

#[derive(Clone, Copy, Debug, Default)]
struct BoundaryContrib {
    u: f64,
    positive: f64,
    plateau: f64,
    plateau_gradient: f64,
    rift_weight: f64,
    k7_gauss: f64,
    sigma_l: f64,
    upper: bool,
}

impl BoundaryContrib {
    fn add(self, other: Self) -> Self {
        Self {
            u: self.u + other.u,
            positive: self.positive + other.positive,
            plateau: self.plateau + other.plateau,
            plateau_gradient: self.plateau_gradient + other.plateau_gradient,
            rift_weight: self.rift_weight + other.rift_weight,
            k7_gauss: self.k7_gauss + other.k7_gauss,
            sigma_l: self.sigma_l,
            upper: self.upper,
        }
    }
}

/// Геометрия одной границы A|N. Собрана в структуру, чтобы функция не
/// выходила за лимит clippy по числу аргументов (Д-022).
#[derive(Clone, Copy)]
struct BoundaryInput {
    d_l: f64,
    weight: f64,
    /// χ из непрерывного κ_global — то же поле, что и у высоты.
    chi: f64,
}

/// Вклад одной границы A|N: профили U1–U7, взвешенные k1…k7 (7.3.6, 7.4.3).
fn boundary_contrib(
    sample: &PlateSample,
    neighbor: &Plate,
    input: BoundaryInput,
    bt: BoundaryType,
    seed: u64,
    params: &Params,
) -> BoundaryContrib {
    let c = &params.crust;
    let d_l = input.d_l;
    let weight = input.weight;
    let chi = input.chi;
    // Д-022: веса стыка берутся из того же непрерывного κ_global, что и
    // высота e_base. Раньше χ считался от «своей» плиты: на стыке A↔B
    // k1 перескакивал в k2 и вклад границ менялся на 0,57 км за один блок.
    let k = boundary_weights_from_chi(bt, chi);
    let sigma_l = boundary_sigma(&sample.a, neighbor, d_l, seed);

    let detail_seed = subseed(seed, SALT_CRUST_DETAIL);
    let island_noise = 0.5
        + 0.5
            * fbm2(
                detail_seed,
                sample.q.x,
                sample.q.z,
                c.island_noise_lambda_l,
                2,
                0.5,
            );
    let transform_noise = fbm2(
        splitmix64(detail_seed),
        sample.q.x,
        sample.q.z,
        c.u7_noise_lambda_l,
        2,
        0.5,
    );

    let u1 = c.h_col_km * gauss(d_l, c.w_col_l)
        + c.plateau_factor * c.h_col_km * plateau_shape(sigma_l, c.w_col_l);
    let u2 = -c.h_trench_km * gauss(sigma_l + c.d_trench_l, c.w_trench_l)
        + c.h_arc_km * gauss(sigma_l - c.d_arc_l, c.w_arc_l);
    let u3 = -c.h_trench_km * gauss(sigma_l + c.d_trench_l, c.w_trench_l)
        + c.h_island_km
            * gauss(sigma_l - c.d_island_l, c.w_island_l)
            * (c.island_noise_base + c.island_noise_amp * island_noise);
    let u4 = c.h_ridge_km * gauss(d_l, c.w_ridge_l) - c.h_axial_km * gauss(d_l, c.w_axial_l);
    let (u5, u5_shoulder) = if params.version.is_water_update() && k[4] > 0.0 {
        // «Красное море» (вариант 3): в `v1-dev-w` рифт сегментирован вдоль
        // границы (отдельные заливы/озёра с сухими перемычками `e_km > 0`),
        // ширина растёт с глубиной сегмента, берега изрезаны шумом, а внутри
        // самых глубоких заливов могут подниматься редкие островки. Всё зависит
        // только от `sample.q`, `d_l`, `bt.div` и `detail_seed` (симметрично A↔B).
        let seg_noise = fbm2(
            splitmix64(detail_seed ^ 0x7269_6674_5345_4731),
            sample.q.x,
            sample.q.z,
            9.0,
            2,
            0.5,
        );
        let seg = smoothstep(0.12, 0.84, 0.5 + 0.5 * seg_noise);
        let edge_noise = fbm2(
            splitmix64(detail_seed ^ 0x51a7_c0de_1234_5678),
            sample.q.x,
            sample.q.z,
            2.4,
            2,
            0.5,
        );
        let div_t = bt.div.clamp(0.0, 1.0);
        let depth_factor = seg * (0.45 + 0.55 * div_t);
        let w_rift_eff =
            ((0.40 + 0.95 * depth_factor) * (1.0 + 0.18 * edge_noise)).clamp(0.32, 1.60);
        let trough = -c.h_rift_km * (1.0 + bt.div) * (0.06 + 1.02 * seg) * gauss(d_l, w_rift_eff);
        let isl_noise = fbm2(
            splitmix64(detail_seed ^ 0x151a_1d01_cafe_babe),
            sample.q.x,
            sample.q.z,
            0.85,
            2,
            0.5,
        );
        let isl = 0.72
            * smoothstep(0.38, 0.82, isl_noise)
            * smoothstep(0.58, 0.92, seg)
            * gauss(d_l, 0.65 * w_rift_eff);
        let sh_w = w_rift_eff.clamp(0.55, 1.15);
        let sh_amp = c.h_shoulder_km * (0.35 + 0.65 * seg);
        let shoulder = sh_amp * gauss(d_l - c.rift_shoulder_offset * w_rift_eff, sh_w);
        (trough + isl + shoulder, shoulder)
    } else {
        let shoulder =
            c.h_shoulder_km * gauss(d_l - c.rift_shoulder_offset * c.w_rift_l, c.w_rift_l);
        (
            -c.h_rift_km * (1.0 + bt.div) * gauss(d_l, c.w_rift_l) + shoulder,
            shoulder,
        )
    };
    let u6 = 0.5 * c.h_ridge_km * gauss(sigma_l + c.u6_offset_l, c.w_ridge_l)
        - c.u6_drop_km * gauss(sigma_l, c.u6_width_l);
    let u7 = c.u7_amplitude_km * gauss(d_l, c.u7_width_l) * transform_noise;

    let profiles = [u1, u2, u3, u4, u5, u6, u7];
    let mut u = 0.0;
    for (ki, ui) in k.iter().zip(profiles.iter()) {
        u += ki * ui;
    }

    let positive = k[0] * c.h_col_km * gauss(d_l, c.w_col_l)
        + k[1] * c.h_arc_km * gauss(sigma_l - c.d_arc_l, c.w_arc_l)
        + k[2]
            * c.h_island_km
            * gauss(sigma_l - c.d_island_l, c.w_island_l)
            * (c.island_noise_base + c.island_noise_amp * island_noise)
        + k[3] * c.h_ridge_km * gauss(d_l, c.w_ridge_l)
        + k[4] * u5_shoulder
        + k[5] * 0.5 * c.h_ridge_km * gauss(sigma_l + c.u6_offset_l, c.w_ridge_l);

    let mut u_out = weight * u;
    let mut positive_out = weight * positive;
    if params.version.is_water_relief_dev() {
        // T132 / Б4: седла понижают и M, и положительный орографический вклад
        // высоты, чтобы влага действительно проходила через перевал, а не
        // только меняла диагностику M. Плато/отрицательные профили не трогаем.
        let pass = pass_factor(&sample.a, neighbor, sample.q, seed, params);
        u_out -= (1.0 - pass) * positive_out;
        positive_out *= pass;
    }

    BoundaryContrib {
        u: u_out,
        positive: positive_out,
        plateau: weight * k[0] * plateau_shape(sigma_l, c.w_col_l),
        plateau_gradient: weight * k[0] * plateau_shape_gradient(sigma_l, c.w_col_l),
        rift_weight: weight * k[4],
        k7_gauss: weight * k[6] * gauss(d_l, c.mountain_edge_l),
        sigma_l,
        upper: sigma_l > 0.0,
    }
}

/// T132: множитель перевала 1−depth…1 вдоль границы A|N. Координата берётся
/// вдоль касательной к серединному перпендикуляру, ориентация каноническая по
/// id плит, поэтому с обеих сторон границы седло одно и то же. Шум гладкий,
/// λ 1–3 L; седло понижает положительный вклад, но не отрицательные жёлоба/рифты.
fn pass_factor(a: &Plate, neighbor: &Plate, q: Vec2, seed: u64, params: &Params) -> f64 {
    let b = &params.boundaries;
    let (low, high) = if a.id <= neighbor.id {
        (a, neighbor)
    } else {
        (neighbor, a)
    };
    let delta = high.seed_pos.sub(low.seed_pos);
    let tangent = if delta.len() > 1e-9 {
        delta.perp().normalized()
    } else {
        Vec2::new(0.0, 1.0)
    };
    let pass_seed = subseed(seed, SALT_CRUST_PASS);
    let offset = unit(hash3(pass_seed, low.id as i64, high.id as i64, 0)) * 1024.0;
    let s = q.dot(tangent) + offset;
    let n = fbm2_unit(
        pass_seed,
        s,
        0.0,
        b.pass_lambda_l,
        b.pass_octaves,
        b.pass_gain,
    );
    let saddle = smoothstep(0.25, 0.75, 0.5 + 0.5 * n);
    1.0 - b.pass_depth * saddle
}

/// Centre used by both the crust uplift and W crater generation. Coordinates
/// are macro L including the spawn shift. `salt` is subseed(seed,SALT_HOTSPOT).
pub(crate) fn hotspot_center(i: i64, j: i64, salt: u64, params: &Params) -> Option<Vec2> {
    let c = &params.crust;
    let cell = cell_hash(salt, i, j, 0);
    if unit(cell) >= c.hotspot_probability {
        return None;
    }
    let mut rng = CellRng::from_hash(cell);
    let _ = rng.next_unit();
    Some(Vec2::new(
        (i as f64 + rng.next_range(c.hotspot_inset, 1. - c.hotspot_inset)) * c.hotspot_cell_l,
        (j as f64 + rng.next_range(c.hotspot_inset, 1. - c.hotspot_inset)) * c.hotspot_cell_l,
    ))
}

/// Горячие точки и цепочки затонувших гор (7.4.4). Смотрим ячейки 3×3 вокруг
/// точки, но для каждой близкой точки, которая действительно близка, один раз
/// запрашиваем плиту — так стоимость остаётся локальной и небольшой.
pub fn hotspot_height(point: Vec2, seed: u64, params: &Params) -> f64 {
    let c = &params.crust;
    let grid = c.hotspot_cell_l;
    let ci = (point.x / grid).floor() as i64;
    let cj = (point.z / grid).floor() as i64;
    let salt = subseed(seed, SALT_HOTSPOT);
    let chain_reach = c.hotspot_chain_step_l * (c.hotspot_chain_count as f64 - 1.0);
    let consider = c.hotspot_consider_radius_l + chain_reach;
    let mut result = 0.0;
    for dj in -1..=1_i64 {
        for di in -1..=1_i64 {
            let Some(h) = hotspot_center(ci + di, cj + dj, salt, params) else {
                continue;
            };
            if h.dist2(point).sqrt() > consider {
                continue;
            }
            let (chi_h, velocity) = match plate_query(h, seed, params) {
                Some(sample) => (
                    continent_fraction(kappa_plate(&sample.a, sample.q, seed, params)),
                    sample.a.velocity_at(sample.q).normalized(),
                ),
                None => (0.0, Vec2::new(1.0, 0.0)),
            };
            for k in 0..c.hotspot_chain_count {
                let kf = k as f64;
                let center = h.sub(velocity.scale(kf * c.hotspot_chain_step_l));
                let radius = c.r_hotspot_l * (1.0 + c.hotspot_radius_growth * kf);
                let amplitude = c.h_hotspot_km
                    * (1.0 - c.hotspot_chain_decay * kf)
                    * (1.0 - c.hotspot_continental_factor * chi_h);
                result += amplitude * dexp(-point.dist2(center) / (radius * radius));
            }
        }
    }
    result
}

/// Полный расчёт слоя L2 в точке. `point` — макро-координата до искажения,
/// `sample` — результат `plate_query` в той же точке.
/// К4а/часть 2 (Д-110): тип деформации в окрестности тройного стыка —
/// среднее типов трёх пар из трёх ближайших плит. Вес пары (i, j) —
/// `exp(−(x_i + x_j)/τ)`, где x — насколько центр плиты дальше ближайшего,
/// τ = `plates.triple_weight_l`. Каждая плита ещё умножается на запас до
/// четвёртой `smoothstep(0, τ, r_4 − r_i)`: там, где третья и четвёртая
/// меняются местами, вклад третьей равен нулю. Веса зависят только от
/// расстояний до центров и не меняются при перестановке плит, поэтому тип
/// непрерывен и на границах плит, и на биссектрисах внутри плиты. На
/// границе двух плит вдали от третьей остаётся одна пара, и ответ совпадает
/// с прежним; в глубине плиты, где вклад границы мал, тип — смесь пар.
fn junction_boundary_type(
    sample: &PlateSample,
    ab: BoundaryType,
    seed: u64,
    params: &Params,
) -> BoundaryType {
    let tau = params.plates.triple_weight_l;
    if tau <= 0.0 {
        return ab;
    }
    let Some(junction) = junction_query(sample, seed, params) else {
        return ab;
    };
    let q = sample.q;
    let nearest = junction.dist_l[0];
    let share = |i: usize| {
        let r = junction.dist_l[i];
        dexp(-(r - nearest) / tau) * smoothstep(0.0, tau, junction.fourth_l - r)
    };
    let shares = [share(0), share(1), share(2)];
    let mut total = 0.0;
    let mut out = BoundaryType::default();
    for (i, j) in [(0, 1), (0, 2), (1, 2)] {
        let weight = shares[i] * shares[j];
        if weight <= 0.0 {
            continue;
        }
        let (first, second) = (&junction.plates[i], &junction.plates[j]);
        let delta = second.seed_pos.sub(first.seed_pos);
        let separation = delta.len();
        if separation <= 0.0 {
            continue;
        }
        let pair = boundary_type(first, second, q, delta.scale(1.0 / separation), params);
        out.conv += weight * pair.conv;
        out.div += weight * pair.div;
        out.tr += weight * pair.tr;
        total += weight;
    }
    if total <= 0.0 {
        return ab;
    }
    out.conv /= total;
    out.div /= total;
    out.tr /= total;
    out
}

pub fn crust_from_sample(
    point: Vec2,
    sample: &PlateSample,
    seed: u64,
    params: &Params,
) -> CrustSample {
    let c = &params.crust;
    // Д-027: шум κ один на точку, а не четыре (см. kappa_noise).
    let noise = kappa_noise(sample.q, seed, params);
    let kappa_l = kappa_global_with_noise(sample.q, seed, noise, params);
    let chi = continent_fraction(kappa_l);
    let mut bc = BoundaryContrib::default();
    let chi_a_plate =
        continent_fraction(kappa_plate_with_noise(&sample.a, sample.q, noise, params));
    let chi_b_plate = sample
        .b
        .map(|b| continent_fraction(kappa_plate_with_noise(&b, sample.q, noise, params)))
        .unwrap_or(0.0);
    let chi_c_plate = sample
        .c
        .map(|c| continent_fraction(kappa_plate_with_noise(&c, sample.q, noise, params)))
        .unwrap_or(0.0);
    // Д-022: тип деформации — свойство окрестности стыка, а не пары
    // «ближайшая плита + конкретный сосед». Раньше для второй границы C он
    // считался от пары A|C и при смене A↔B перескакивал на пару B|C: `conv`
    // менялся скачком, `bc.positive` — на 0,87 км, а эрозия E — на 0,029.
    let bt = sample
        .b
        .map(|b| boundary_type(&sample.a, &b, sample.q, sample.n_ab, params))
        .unwrap_or_default();
    // К4а/часть 2 (Д-110): у тройного стыка тип деформации смешивается по
    // трём парам плит. С одним типом пары A|B он перескакивал там, где
    // вторая и третья по близости плиты меняются местами (d_AB = d_AC), и
    // `mountain`/`e_km` рвались на биссектрисе внутри плиты A.
    let bt = if params.version.is_water_relief_dev() {
        junction_boundary_type(sample, bt, seed, params)
    } else {
        bt
    };
    let weights = boundary_weights_from_chi(bt, chi);
    if let Some(b) = sample.b {
        // Первый вклад кладём напрямую, а не через default(): иначе σ в
        // диагностике всегда был бы нулём (Д-022).
        bc = boundary_contrib(
            sample,
            &b,
            BoundaryInput {
                d_l: sample.d_ab_l,
                weight: sample.w_b,
                chi,
            },
            bt,
            seed,
            params,
        );
    }
    if let Some(c_plate) = sample.c {
        bc = bc.add(boundary_contrib(
            sample,
            &c_plate,
            BoundaryInput {
                d_l: sample.d_ac_l,
                weight: sample.w_c,
                chi,
            },
            bt,
            seed,
            params,
        ));
    }

    let hotspots = hotspot_height(point, seed, params);
    let mountain = clamp01(
        (bc.positive + hotspots) / c.mountain_scale_km + c.mountain_transform_factor * bc.k7_gauss,
    );

    let detail_seed = subseed(seed, SALT_CRUST_DETAIL);
    let land = fbm2(
        detail_seed,
        point.x,
        point.z,
        c.detail_land_lambda_l,
        c.detail_octaves,
        c.detail_gain,
    );
    let ocean = fbm2(
        splitmix64(detail_seed),
        point.x,
        point.z,
        c.detail_ocean_lambda_l,
        c.detail_octaves,
        c.detail_gain,
    );
    let ridges = ridged2(
        splitmix64(splitmix64(detail_seed)),
        point.x,
        point.z,
        c.detail_mountain_lambda_l,
        c.detail_octaves,
        c.detail_gain,
    );
    let detail = chi * c.detail_land_km * land
        + (1.0 - chi) * c.detail_ocean_km * ocean
        + mountain * c.detail_mountain_km * ridges;

    let e_base_km = e_base(kappa_l, params);
    let e_km = e_base_km + bc.u + hotspots + detail;
    let iota_l = if e_km > 0.0 {
        kappa_l.max((c.iota_height_factor * e_km).min(c.iota_max_l))
    } else {
        0.0
    };

    CrustSample {
        kappa_l,
        e_km,
        mountain,
        plateau: clamp01(bc.plateau),
        plateau_gradient: bc.plateau_gradient,
        iota_l,
        boundary_weights: weights,
        rift_weight: bc.rift_weight,
        chi,
        e_base_km,
        boundary_u_km: bc.u,
        hotspot_km: hotspots,
        detail_km: detail,
        upper_is_a: bc.upper,
        sigma_b_l: bc.sigma_l,
        plate_ids: [
            sample.a.id,
            sample.b.map(|b| b.id).unwrap_or(0),
            sample.c.map(|c| c.id).unwrap_or(0),
        ],
        chi_plates: [chi_a_plate, chi_b_plate, chi_c_plate],
    }
}

#[cfg(test)]
mod tests {
    use super::{e_base, gauss, kappa_global, plateau_shape};
    use crate::Generator;
    use crate::hash::{splitmix64, unit};
    use crate::math::Vec2;
    use crate::mode::Mode;
    use crate::version::GenVersion;

    fn params() -> crate::Params {
        crate::Params::defaults(GenVersion::V0, Mode::Gameplay)
    }

    #[test]
    fn e_base_is_continuous_at_table_knots() {
        let p = params();
        assert!((e_base(0.0, &p)).abs() < 1e-12);
        assert!((e_base(-0.5, &p) + 0.2).abs() < 1e-12);
        assert!((e_base(-1.5, &p) + 4.5).abs() < 1e-12);
        assert!((e_base(-20.0, &p) + 4.5).abs() < 1e-12);
        for k in 0..200 {
            let x = k as f64 * 0.05 - 5.0;
            let a = e_base(x - 1e-7, &p);
            let b = e_base(x + 1e-7, &p);
            assert!((a - b).abs() < 1e-5, "разрыв в κ = {x}: {a} и {b}");
        }
        assert!(e_base(4.0, &p) > 0.0);
    }

    #[test]
    fn gauss_and_plateau_are_bounded() {
        assert_eq!(gauss(0.0, 1.0), 1.0);
        assert!(gauss(5.0, 1.0) < 1e-9);
        assert!(plateau_shape(0.0, 0.6) > 0.0);
        assert!(plateau_shape(-10.0, 0.6) >= 0.0);
    }

    #[test]
    fn crust_samples_are_finite_and_bounded() {
        let generator = Generator::new(42, Mode::Gameplay, GenVersion::V0).unwrap();
        let mut land = 0;
        let mut abyss = 0;
        for k in 0..400 {
            // Область ±160 L: при доле плит с материком 0,15 маленькое
            // окошко ±16 L может случайно не содержать ни одного материка.
            let x = unit(splitmix64(k)) * 80_000.0 - 40_000.0;
            let z = unit(splitmix64(k + 999_999)) * 80_000.0 - 40_000.0;
            let s = generator.crust_sample(x, z).unwrap();
            assert!(s.e_km.is_finite(), "e = {}", s.e_km);
            assert!(s.kappa_l.is_finite());
            assert!((0.0..=1.0).contains(&s.mountain));
            assert!((0.0..=1.0).contains(&s.plateau));
            assert!(s.iota_l >= 0.0);
            assert!(s.e_km > -11.0 && s.e_km < 9.0, "e = {}", s.e_km);
            if s.e_km > 0.0 {
                land += 1;
            }
            if s.e_km < -3.0 {
                abyss += 1;
            }
        }
        // Гипсометрия должна быть двумодальной: есть и суша, и абиссаль.
        assert!(land > 20, "суши слишком мало: {land}");
        assert!(abyss > 100, "абиссали слишком мало: {abyss}");
    }

    /// Д-012: смена окна ячеек не должна рисовать прямую линию на карте.
    #[test]
    fn kappa_global_has_no_cell_window_seams() {
        let p = params();
        let g = p.plates.cell_g_l;
        for k in 0..40 {
            let z = k as f64 * 1.7 - 30.0;
            let a = kappa_global(Vec2::new(g - 1e-6, z), 42, &p);
            let b = kappa_global(Vec2::new(g + 1e-6, z), 42, &p);
            // Поле гладкое, поэтому между двумя близкими точками допустим
            // небольшой наклон; разрыв окна дал бы скачок порядка 0,1–2 L.
            assert!(
                (a - b).abs() < 1e-3,
                "разрыв на границе ячеек: {a} и {b} при z = {z}"
            );
        }
    }
}

#[cfg(test)]
mod t132_tests {
    use super::{crust_from_sample, pass_factor};
    use crate::math::Vec2;
    use crate::mode::Mode;
    use crate::params::Params;
    use crate::plates::{plate_query, seeds_in_cell};
    use crate::version::GenVersion;

    #[test]
    fn pass_factor_is_bounded_smooth_and_varies_along_the_boundary() {
        let p = Params::defaults(GenVersion::V1Dev, Mode::Gameplay);
        p.boundaries.validate().unwrap();
        let mut plates = Vec::new();
        for j in -2..=2_i64 {
            for i in -2..=2_i64 {
                plates = seeds_in_cell(42, i, j, &p);
                if plates.len() >= 2 {
                    break;
                }
            }
            if plates.len() >= 2 {
                break;
            }
        }
        assert!(plates.len() >= 2, "нужны две плиты для границы");
        // Разные клетки гарантируют разные плиты: два семени одной клетки —
        // под-центры одной плиты, у них нет самостоятельной тектонической границы.
        let a = &plates[0];
        let other_cell = seeds_in_cell(42, a.cell_i + 1, a.cell_j, &p);
        let b = other_cell.iter().find(|plate| plate.id != a.id).unwrap();
        let tangent = b.seed_pos.sub(a.seed_pos).perp().normalized();
        let mid = a.seed_pos.add(b.seed_pos).scale(0.5);
        let lo = 1.0 - p.boundaries.pass_depth;
        let mut min = 1.0_f64;
        let mut max = 0.0_f64;
        let mut max_step = 0.0_f64;
        let mut prev: Option<f64> = None;
        for k in -2500..=2500 {
            let q = mid.add(tangent.scale(k as f64 / 250.0));
            let f = pass_factor(a, b, q, 42, &p);
            assert!((lo - 1e-12..=1.0 + 1e-12).contains(&f), "factor={f}");
            min = min.min(f);
            max = max.max(f);
            if let Some(prev) = prev {
                max_step = max_step.max((f - prev).abs());
            }
            prev = Some(f);
        }
        assert!(
            max - min > 0.2,
            "перевалы не модулируют хребет: {min}…{max}"
        );
        assert!(max_step < 0.01, "скачок перевала на блоке: {max_step}");
    }

    #[test]
    fn passes_are_order_invariant_and_lower_the_orographic_barrier() {
        for mode in Mode::ALL {
            let p = Params::defaults(GenVersion::V1Dev, mode);
            let mut checked = 0;
            let mut lowered = 0;
            for j in -3..=3_i64 {
                for i in -3..=3_i64 {
                    let plates = seeds_in_cell(42, i, j, &p);
                    let Some(a) = plates.first() else { continue };
                    let sample = plate_query(a.seed_pos, 42, &p).unwrap();
                    let mut no_pass = p.clone();
                    no_pass.boundaries.pass_depth = 0.0;
                    let base = crust_from_sample(sample.q, &sample, 42, &no_pass);
                    let with_pass = crust_from_sample(sample.q, &sample, 42, &p);
                    assert!(with_pass.mountain <= base.mountain + 1e-12);
                    if base.mountain > with_pass.mountain + 0.005 {
                        lowered += 1;
                    }
                    for neighbor in [&sample.b, &sample.c].into_iter().flatten() {
                        let q = a.seed_pos.add(neighbor.seed_pos).scale(0.5);
                        let f = pass_factor(a, neighbor, q, 42, &p);
                        assert_eq!(f.to_bits(), pass_factor(neighbor, a, q, 42, &p).to_bits());
                    }
                    checked += 1;
                }
            }
            assert!(
                checked > 0 && lowered > 0,
                "перевалы должны понизить хотя бы один хребет"
            );
        }
    }

    #[test]
    fn v0_crust_ignores_pass_parameters_bitwise() {
        let old = Params::defaults(GenVersion::V0, Mode::Gameplay);
        let mut changed = old.clone();
        changed.boundaries.pass_depth = 0.9;
        changed.boundaries.pass_lambda_l = 1.0;
        for k in 0..200 {
            let q = Vec2::new(k as f64 * 0.37 - 40.0, k as f64 * -0.21 + 15.0);
            let Some(sample) = plate_query(q, 42, &old) else {
                continue;
            };
            let a = crust_from_sample(q, &sample, 42, &old);
            let b = crust_from_sample(q, &sample, 42, &changed);
            assert_eq!(a.e_km.to_bits(), b.e_km.to_bits());
            assert_eq!(a.mountain.to_bits(), b.mountain.to_bits());
            assert_eq!(a.boundary_u_km.to_bits(), b.boundary_u_km.to_bits());
        }
    }
}
