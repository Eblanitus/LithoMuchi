//! Литосферные плиты (план 7.3): семена, ячейки Вороного, типы границ.
//!
//! Значение в точке зависит только от семян в окне 5×5 ячеек вокруг точки, то
//! есть локально (6.4). Здесь эталонный путь с `Vec` кандидатов; быстрый путь с
//! кэшем тайлов появится в T13/T14/T55, формулы при этом не изменятся.

use std::rc::Rc;

use crate::hash::{hash3, splitmix64, unit};
use crate::math::{Vec2, clamp01, dexp, dpow};
use crate::noise::warp2;
use crate::noise_tables::DIRS;
use crate::params::Params;
use crate::seed::{
    CellRng, SALT_PLATES_ID, SALT_PLATES_PROPERTIES, SALT_PLATES_SEED, SALT_PLATES_VELOCITY,
    SALT_WARP_PLATES_X, SALT_WARP_PLATES_Z, cell_hash, subseed,
};

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Plate {
    pub id: u64,
    pub cell_i: i64,
    pub cell_j: i64,
    pub index: i64,
    pub seed_pos: Vec2,
    pub center: Vec2,
    pub has_continent: bool,
    pub radius_l: f64,
    pub aspect: f64,
    pub axis: Vec2,
    pub velocity: Vec2,
    pub omega: f64,
    pub age: f64,
}

impl Plate {
    /// Нулевая плита-заполнитель для стекового массива `CellPlates`.
    /// За границей `len` никогда не читается.
    pub const EMPTY: Plate = Plate {
        id: 0,
        cell_i: 0,
        cell_j: 0,
        index: 0,
        seed_pos: Vec2::new(0.0, 0.0),
        center: Vec2::new(0.0, 0.0),
        has_continent: false,
        radius_l: 0.0,
        aspect: 0.0,
        axis: Vec2::new(0.0, 0.0),
        velocity: Vec2::new(0.0, 0.0),
        omega: 0.0,
        age: 0.0,
    };
    /// Скорость плиты в точке `q`: поступательная плюс вращение вокруг семени.
    /// Вращение нужно, чтобы тип границы менялся вдоль длинной границы.
    pub fn velocity_at(&self, q: Vec2) -> Vec2 {
        self.velocity
            .add(q.sub(self.seed_pos).perp().scale(self.omega))
    }
}

/// Результат запроса плиты в точке: ближайшая плита A, две ближайшие «чужие»
/// B и C, расстояния до их серединных перпендикуляров и нормали.
#[derive(Clone, Copy, Debug)]
pub struct PlateSample {
    pub a: Plate,
    pub b: Option<Plate>,
    pub c: Option<Plate>,
    pub d_ab_l: f64,
    pub d_ac_l: f64,
    pub n_ab: Vec2,
    pub n_ac: Vec2,
    pub w_b: f64,
    pub w_c: f64,
    pub q: Vec2,
}

impl PlateSample {
    /// Расстояние до ближайшей границы плиты A (макро-единицы).
    pub const fn nearest_boundary_l(&self) -> f64 {
        self.d_ab_l
    }

    pub fn plate_id(&self) -> u64 {
        self.a.id
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct BoundaryType {
    pub conv: f64,
    pub div: f64,
    pub tr: f64,
}

impl BoundaryType {
    pub fn dominant(&self) -> &'static str {
        if self.conv >= self.div && self.conv >= self.tr {
            "convergent"
        } else if self.div >= self.tr {
            "divergent"
        } else {
            "transform"
        }
    }
}

/// Соль `warp.plates.*` → сдвиг точки перед поиском плиты (7.3.2).
pub fn warped_point(point: Vec2, seed: u64, params: &Params) -> Vec2 {
    let p = &params.plates;
    let sx = subseed(seed, SALT_WARP_PLATES_X);
    let sz = subseed(seed, SALT_WARP_PLATES_Z);
    let w = warp2(
        sx,
        sz,
        point,
        p.warp_lambda0_l,
        p.warp_amplitude_l,
        p.warp_octaves,
        p.warp_gain,
    );
    point.add(w)
}

/// Якобиан отображения `p → q`. Если он становится отрицательным, плоскость
/// «складывается» и появляются оторванные куски плит (7.3.2).
pub fn warp_jacobian(point: Vec2, seed: u64, params: &Params) -> f64 {
    let h = 0.01;
    let px = warped_point(point.add(Vec2::new(h, 0.0)), seed, params);
    let mx = warped_point(point.sub(Vec2::new(h, 0.0)), seed, params);
    let pz = warped_point(point.add(Vec2::new(0.0, h)), seed, params);
    let mz = warped_point(point.sub(Vec2::new(0.0, h)), seed, params);
    let dx = px.sub(mx).scale(1.0 / (2.0 * h));
    let dz = pz.sub(mz).scale(1.0 / (2.0 * h));
    dx.x * dz.z - dx.z * dz.x
}

/// Семена плит одной ячейки на стеке: в ячейке не больше двух семян, поэтому
/// окно плит (`window_seeds`) больше не платит по аллокации `Vec` на ячейку
/// (тысячи мелких аллокаций при построении окна). Порядок и значения те же,
/// что у `seeds_in_cell`.
pub struct CellPlates {
    items: [Plate; 2],
    len: u8,
}

impl CellPlates {
    /// Семена ячейки в порядке `seeds_in_cell`.
    pub fn as_slice(&self) -> &[Plate] {
        &self.items[..self.len as usize]
    }
}

impl<'a> IntoIterator for &'a CellPlates {
    type Item = &'a Plate;
    type IntoIter = std::slice::Iter<'a, Plate>;
    fn into_iter(self) -> Self::IntoIter {
        self.as_slice().iter()
    }
}

/// Семена плит в одной ячейке сетки `G = 16 L`.
///
/// Порядок случайных чисел (фиксирован, менять нельзя):
/// `h0` из `hash3(plates.seed, i, j, 0)` даёт `r_empty`, `r_double`, затем
/// по две координаты на каждую попытку поставить семя. Отдельно для каждого
/// семени `k`: `properties` даёт смещение центра, долю суши, радиус,
/// вытянутость, возраст и ось эллипса; `velocity` даёт направление, модуль
/// скорости и угловую скорость; `id` даёт идентификатор плиты.
pub fn seeds_in_cell(seed: u64, i: i64, j: i64, params: &Params) -> Vec<Plate> {
    seeds_in_cell_stack(seed, i, j, params).as_slice().to_vec()
}

/// Стековый вариант `seeds_in_cell` без аллокаций: тот же порядок случайных
/// чисел и те же значения, что у публичной `Vec`-версии.
pub fn seeds_in_cell_stack(seed: u64, i: i64, j: i64, params: &Params) -> CellPlates {
    let p = &params.plates;
    let g = p.cell_g_l;
    let mut rng = CellRng::from_hash(cell_hash(subseed(seed, SALT_PLATES_SEED), i, j, 0));

    let even_cell = i.rem_euclid(2) == 0 && j.rem_euclid(2) == 0;
    let r_empty = rng.next_unit();
    if even_cell && r_empty < p.empty_probability {
        return CellPlates {
            items: [Plate::EMPTY, Plate::EMPTY],
            len: 0,
        };
    }
    let r_double = rng.next_unit();
    let wanted = if r_double < p.double_probability {
        2
    } else {
        1
    };
    let inset = p.inset_fraction;

    let mut positions = [Vec2::new(0.0, 0.0); 2];
    let mut positions_len = 1;
    let first = Vec2::new(
        (i as f64 + rng.next_range(inset, 1.0 - inset)) * g,
        (j as f64 + rng.next_range(inset, 1.0 - inset)) * g,
    );
    positions[0] = first;
    if wanted == 2 {
        let min_dist = p.min_seed_distance_fraction * g;
        let min_dist2 = min_dist * min_dist;
        for _ in 0..p.seed_attempts {
            let candidate = Vec2::new(
                (i as f64 + rng.next_range(inset, 1.0 - inset)) * g,
                (j as f64 + rng.next_range(inset, 1.0 - inset)) * g,
            );
            if candidate.dist2(first) >= min_dist2 {
                positions[1] = candidate;
                positions_len = 2;
                break;
            }
        }
    }

    let mut items = [Plate::EMPTY, Plate::EMPTY];
    let mut len = 0_u8;
    for (k, seed_pos) in positions[..positions_len].iter().enumerate() {
        let k_i64 = k as i64;
        let mut props = CellRng::from_hash(cell_hash(
            subseed(seed, SALT_PLATES_PROPERTIES),
            i,
            j,
            k_i64,
        ));
        let offset = p.center_offset_fraction * g;
        let center = seed_pos.add(Vec2::new(
            props.next_range(-offset, offset),
            props.next_range(-offset, offset),
        ));
        let has_continent = props.next_unit() < p.continent_probability;
        // Д-021: степенной разброс радиусов. Одно случайное число, как и
        // раньше, поэтому порядок всех прочих свойств плиты не меняется.
        // Большинство материков мелкие и средние, единицы — крупные.
        let radius_l = p.continent_radius_min_l
            + (p.continent_radius_max_l - p.continent_radius_min_l)
                * dpow(props.next_unit(), p.continent_radius_skew);
        let aspect = props.next_range(p.aspect_min, p.aspect_max);
        let age = props.next_unit();
        let axis = dir_from_rng(&mut props);

        let mut motion =
            CellRng::from_hash(cell_hash(subseed(seed, SALT_PLATES_VELOCITY), i, j, k_i64));
        let velocity = dir_from_rng(&mut motion).scale(motion.next_range(p.speed_min, p.speed_max));
        let omega = motion.next_range(-p.omega_max, p.omega_max);

        items[len as usize] = Plate {
            id: cell_hash(subseed(seed, SALT_PLATES_ID), i, j, k_i64),
            cell_i: i,
            cell_j: j,
            index: k_i64,
            seed_pos: *seed_pos,
            center,
            has_continent,
            radius_l,
            aspect,
            axis,
            velocity,
            omega,
            age,
        };
        len += 1;
    }
    CellPlates { items, len }
}

fn dir_from_rng(rng: &mut CellRng) -> Vec2 {
    let index = (rng.next_u64() & 255) as usize;
    let d = DIRS[index];
    Vec2::new(d[0], d[1])
}

/// Поиск плиты в точке. `radius_cells = 2` даёт окно 5×5 (рабочий вариант);
/// большее окно нужно только тестам и отладке.
pub fn plate_query_window(
    point: Vec2,
    seed: u64,
    params: &Params,
    radius_cells: i64,
) -> Option<PlateSample> {
    let p = &params.plates;
    let q = warped_point(point, seed, params);
    let ci = (q.x / p.cell_g_l).floor() as i64;
    let cj = (q.z / p.cell_g_l).floor() as i64;

    // The junction query immediately following a crust query needs this
    // very same ordered window. A nearby hotspot or a short climate ray
    // need not evict it just because it crosses the cell boundary.
    let candidates = near_window(seed, ci, cj, radius_cells, params);
    if candidates.is_empty() {
        return None;
    }

    let mut best = 0;
    let mut best_d2 = f64::INFINITY;
    for (k, plate) in candidates.iter().enumerate() {
        let d2 = q.dist2(plate.seed_pos);
        if d2 < best_d2 {
            best_d2 = d2;
            best = k;
        }
    }
    let a = candidates[best];

    // β_k — расстояние до серединного перпендикуляра между A и k.
    let mut first: Option<(f64, usize, f64)> = None;
    let mut second = None;
    for (k, plate) in candidates.iter().enumerate() {
        if k == best {
            continue;
        }
        let delta = plate.seed_pos.sub(a.seed_pos);
        let separation = delta.len();
        if separation <= 0.0 {
            continue;
        }
        let beta = (q.dist2(plate.seed_pos) - best_d2) / (2.0 * separation);
        let entry = (beta, k, separation);
        match first {
            None => first = Some(entry),
            Some((d0, _, _)) if beta < d0 => {
                second = first;
                first = Some(entry);
            }
            Some(_) => match second {
                None => second = Some(entry),
                Some((d1, _, _)) if beta < d1 => second = Some(entry),
                Some(_) => {}
            },
        }
    }

    let boundary = |entry: Option<(f64, usize, f64)>| match entry {
        Some((d, k, sep)) => {
            let plate = candidates[k];
            (
                d.max(0.),
                Some(plate),
                plate.seed_pos.sub(a.seed_pos).scale(1. / sep),
            )
        }
        None => (f64::INFINITY, None, Vec2::default()),
    };
    let (d_ab_l, b, n_ab) = boundary(first);
    let (d_ac_l, c, n_ac) = boundary(second);

    let wb = dexp(-d_ab_l / p.triple_weight_l);
    let wc = dexp(-d_ac_l / p.triple_weight_l);
    let total = wb + wc;
    let (w_b, w_c) = if total > 0.0 {
        (wb / total, wc / total)
    } else {
        (0.5, 0.5)
    };

    Some(PlateSample {
        a,
        b,
        c,
        d_ab_l,
        d_ac_l,
        n_ab,
        n_ac,
        w_b,
        w_c,
        q,
    })
}

/// Рабочий запрос: окно 5×5, как в 7.3.3.
pub fn plate_query(point: Vec2, seed: u64, params: &Params) -> Option<PlateSample> {
    plate_query_window(point, seed, params, 2)
}

/// Консервативное окно плит для запроса русла радиуса `radius_l` (T113).
///
/// Плита может попасть в ответ, если её узел находится внутри диска запроса.
/// Искажение домена ограничено: каждая компонента warp не больше amplitude,
/// значит векторный сдвиг не больше amplitude·√2. Для точки диска y имеем
/// |seed(P)-q| ≤ |seed(A)-q| + 2·(radius + 2·warp_bound). Окно ячеек покрывает
/// этот радиус с запасом в одну ячейку. Список сортируется по id: порядок
/// обхода кэшей не влияет на результат. Это поиск соседей, не связывание Q.
pub fn plates_near(point: Vec2, radius_l: f64, seed: u64, params: &Params) -> Vec<Plate> {
    let g = params.plates.cell_g_l;
    if !point.x.is_finite()
        || !point.z.is_finite()
        || !radius_l.is_finite()
        || radius_l < 0.0
        || !g.is_finite()
        || g <= 0.0
    {
        return Vec::new();
    }
    let base_radius = params.plates.query_radius_cells.max(2);
    let Some(nearest) = plate_query_window(point, seed, params, base_radius) else {
        return Vec::new();
    };
    let warp_bound = params.plates.warp_amplitude_l.abs() * crate::math::SQRT_2;
    let d0 = nearest.q.sub(nearest.a.seed_pos).len();
    let reach_l = d0 + 2.0 * (radius_l + 2.0 * warp_bound);
    let cells = ((reach_l / g).ceil() as i64)
        .saturating_add(1)
        .max(base_radius);
    let ci = (nearest.q.x / g).floor() as i64;
    let cj = (nearest.q.z / g).floor() as i64;
    let reach2 = reach_l * reach_l;
    let window = near_window(seed, ci, cj, cells, params);
    let mut out: Vec<Plate> = window
        .iter()
        .filter(|plate| nearest.q.dist2(plate.seed_pos) <= reach2)
        .copied()
        .collect();
    out.sort_unstable_by_key(|plate| (plate.id, plate.cell_i, plate.cell_j, plate.index));
    out.dedup_by_key(|plate| plate.id);
    out
}

/// Все семена окна `(2·cells+1)²` клеток вокруг `(ci, cj)` в порядке обхода
/// `plates_near`: строки `dj`, внутри строки `di`.
fn window_seeds(seed: u64, ci: i64, cj: i64, cells: i64, params: &Params) -> Vec<Plate> {
    let mut out = Vec::new();
    for dj in -cells..=cells {
        for di in -cells..=cells {
            let (Some(i), Some(j)) = (ci.checked_add(di), cj.checked_add(dj)) else {
                continue;
            };
            // Стековые семена: окно обходится без аллокации `Vec` на ячейку.
            out.extend(seeds_in_cell_stack(seed, i, j, params).as_slice());
        }
    }
    out
}

/// Число запомненных окон `plates_near` на поток. Колонка спрашивает плиты
/// дважды с разными радиусами (рельеф и реки), окна у них могут различаться.
const NEAR_WINDOW_SLOTS: usize = 4;

type NearWindowKey = (u64, u64, i64, i64, i64);

/// Следующий слот на замену и сами окна.
type NearWindows = (usize, Vec<(NearWindowKey, Rc<Vec<Plate>>)>);

thread_local! {
    static NEAR_WINDOWS: std::cell::RefCell<NearWindows> =
        const { std::cell::RefCell::new((0, Vec::new())) };
}

/// Окно семян для `plates_near` с памятью на поток. Список зависит только от
/// сида, параметров и клетки, поэтому попадание в память не меняет ответ.
/// Без неё каждая колонка `v1-dev` заново перебирала 49–81 клетку дважды.
fn near_window(seed: u64, ci: i64, cj: i64, cells: i64, params: &Params) -> Rc<Vec<Plate>> {
    let key: NearWindowKey = (seed, params.config_key, ci, cj, cells);
    NEAR_WINDOWS.with(|cell| {
        let mut state = cell.borrow_mut();
        if let Some((_, plates)) = state.1.iter().find(|(k, _)| *k == key) {
            return Rc::clone(plates);
        }
        let plates = Rc::new(window_seeds(seed, ci, cj, cells, params));
        let entry = (key, Rc::clone(&plates));
        if state.1.len() < NEAR_WINDOW_SLOTS {
            state.1.push(entry);
        } else {
            let slot = state.0 % NEAR_WINDOW_SLOTS;
            state.1[slot] = entry;
            state.0 = slot + 1;
        }
        plates
    })
}

/// Тип границы между A и B в точке `q` (7.3.5). `n_ab` — нормаль от A к B.
/// Формула симметрична: с точки зрения B получаются те же `conv`, `div`, `tr`.
pub fn boundary_type(a: &Plate, b: &Plate, q: Vec2, n_ab: Vec2, params: &Params) -> BoundaryType {
    let p = &params.plates;
    let dv = a.velocity_at(q).sub(b.velocity_at(q));
    let c = dv.dot(n_ab);
    let tau = (dv.x * n_ab.z - dv.z * n_ab.x).abs();
    let width = p.boundary_width;
    let conv = clamp01((c - p.boundary_conv_threshold) / width);
    let div = clamp01((-c - p.boundary_conv_threshold) / width);
    let tr = clamp01((tau - p.boundary_shear_threshold) / width) * (1.0 - conv.max(div));
    BoundaryType { conv, div, tr }
}

/// Веса `k1…k7` классификации границ (7.3.6). `chi_a`, `chi_b` — доля
/// материковой коры у границы, 0 = океан, 1 = материк.
/// Веса k1…k7 из одного непрерывного поля χ = continent_fraction(κ_global)
/// (Д-022). Обе стороны стыка смотрят в одну и ту же точку, поэтому при смене
/// ближайшей плиты A↔B веса не перескакивают. Разложение χ² / 2χ(1−χ) /
/// (1−χ)² сохраняет физику: на материке работает столкновение (горы), в
/// океане — жёлоб и островная дуга, на берегу — смешанный профиль.
pub fn boundary_weights_from_chi(boundary: BoundaryType, chi: f64) -> [f64; 7] {
    let land = chi * chi;
    let mixed = 2.0 * chi * (1.0 - chi);
    let both_ocean = (1.0 - chi) * (1.0 - chi);
    [
        boundary.conv * land,
        boundary.conv * mixed,
        boundary.conv * both_ocean,
        boundary.div * both_ocean,
        boundary.div * land,
        boundary.div * mixed,
        boundary.tr,
    ]
}

pub fn boundary_weights(boundary: BoundaryType, chi_a: f64, chi_b: f64) -> [f64; 7] {
    let both_land = chi_a * chi_b;
    let mixed = (chi_a - chi_b).abs();
    let both_ocean = (1.0 - chi_a) * (1.0 - chi_b);
    [
        boundary.conv * both_land,
        boundary.conv * mixed,
        boundary.conv * both_ocean,
        boundary.div * both_ocean,
        boundary.div * both_land,
        boundary.div * mixed,
        boundary.tr,
    ]
}

/// Приближённая доля материковой коры плиты (7.4.1) нужна уже здесь, чтобы
/// типы границ «материк–материк» и «материк–океан» различались на карте плит.
/// Полная версия с шумом и смешиванием живёт в `crust.rs` (T22).
pub fn continent_field(plate: &Plate, q: Vec2) -> f64 {
    if !plate.has_continent {
        return -6.0;
    }
    let rel = q.sub(plate.center);
    let u = rel.dot(plate.axis);
    let w = rel.dot(plate.axis.perp());
    let r = plate.radius_l;
    let a = r * plate.aspect.sqrt();
    let b = r / plate.aspect.sqrt();
    let rho = ((u / a) * (u / a) + (w / b) * (w / b)).sqrt();
    r * (1.0 - rho)
}

/// Плавная доля материка `χ` для весов границы.
pub fn continent_fraction(kappa_l: f64) -> f64 {
    crate::math::smoothstep(-0.5, 0.5, kappa_l)
}

/// Случайный цвет плиты для слоя `plates` песочницы.
pub fn plate_color(id: u64) -> [u8; 3] {
    let h0 = hash3(id, 0, 0, 0);
    let h1 = splitmix64(h0);
    let h2 = splitmix64(h1);
    [
        100 + (unit(h0) * 145.0) as u8,
        100 + (unit(h1) * 145.0) as u8,
        100 + (unit(h2) * 145.0) as u8,
    ]
}

#[cfg(test)]
mod tests {
    use super::{
        boundary_type, continent_field, continent_fraction, plate_query, plate_query_window,
        plates_near, seeds_in_cell, warp_jacobian,
    };
    use crate::hash::{splitmix64, unit};
    use crate::math::Vec2;
    use crate::mode::Mode;
    use crate::params::Params;
    use crate::version::GenVersion;

    fn params() -> Params {
        Params::defaults(GenVersion::V0, Mode::Gameplay)
    }

    #[test]
    fn junction_matches_stable_distance_sort_across_window_changes() {
        let p = params();
        for seed in [42, 7] {
            for i in -25..25 {
                let point = Vec2::new(i as f64 * 2.17, -(i as f64) * 3.5);
                let sample = plate_query(point, seed, &p).unwrap();
                let j = super::junction_query(&sample, seed, &p).unwrap();
                let q = sample.q;
                let mut refs = super::window_seeds(
                    seed,
                    (q.x / p.plates.cell_g_l).floor() as i64,
                    (q.z / p.plates.cell_g_l).floor() as i64,
                    p.plates.query_radius_cells.max(2),
                    &p,
                );
                refs.sort_by(|a, b| q.dist2(a.seed_pos).total_cmp(&q.dist2(b.seed_pos)));
                for (k, plate) in refs[..3].iter().enumerate() {
                    assert_eq!(j.plates[k].id, plate.id);
                    assert_eq!(j.dist_l[k], q.dist2(plate.seed_pos).sqrt());
                }
                assert_eq!(j.fourth_l, q.dist2(refs[3].seed_pos).sqrt());
            }
        }
    }
    #[test]
    fn empty_cells_only_at_even_indices() {
        let p = params();
        for i in -6..6 {
            for j in -6..6 {
                let seeds = seeds_in_cell(42, i, j, &p);
                if i.rem_euclid(2) != 0 || j.rem_euclid(2) != 0 {
                    assert!(!seeds.is_empty(), "ячейка ({i}, {j}) обязана иметь семя");
                }
                assert!(seeds.len() <= 2);
            }
        }
    }

    #[test]
    fn window_5x5_matches_brute_force_9x9() {
        let p = params();
        for seed in [0_i64, 42, -123_456_789] {
            let s = seed as u64;
            for k in 0..300 {
                let x = unit(splitmix64(k)) * 400.0 - 200.0;
                let z = unit(splitmix64(k + 100_000)) * 400.0 - 200.0;
                let point = Vec2::new(x, z);
                let small = plate_query_window(point, s, &p, 2).expect("окно 5×5 пусто");
                let big = plate_query_window(point, s, &p, 4).expect("окно 9×9 пусто");
                assert_eq!(small.plate_id(), big.plate_id(), "точка ({x}, {z})");
                assert_eq!(small.b.map(|b| b.id), big.b.map(|b| b.id));
                assert!(
                    (small.nearest_boundary_l() - big.nearest_boundary_l()).abs() < 1e-9,
                    "расстояние до границы"
                );
            }
        }
    }

    #[test]
    fn channel_neighborhood_covers_owners_of_the_whole_disk() {
        let p = params();
        for seed in [0_u64, 42] {
            for k in 0..8 {
                let center = Vec2::new(k as f64 * 7.31 - 25.0, k as f64 * -5.17 + 11.0);
                for radius in [0.05_f64, 0.5, 1.5] {
                    let neighbors = plates_near(center, radius, seed, &p);
                    assert!(!neighbors.is_empty());
                    assert!(neighbors.windows(2).all(|pair| pair[0].id < pair[1].id));
                    let steps = (radius / 0.25).ceil() as i64;
                    for di in -steps..=steps {
                        for dj in -steps..=steps {
                            let offset = Vec2::new(di as f64 * 0.25, dj as f64 * 0.25);
                            if offset.len() > radius {
                                continue;
                            }
                            let owner = plate_query(center.add(offset), seed, &p).unwrap().a.id;
                            assert!(
                                neighbors.iter().any(|plate| plate.id == owner),
                                "seed={seed} center={center:?} radius={radius} owner={owner}"
                            );
                        }
                    }
                }
            }
        }
        assert!(plates_near(Vec2::new(f64::NAN, 0.0), 1.0, 42, &p).is_empty());
        assert!(plates_near(Vec2::default(), -1.0, 42, &p).is_empty());
    }

    /// Прежнее тело `plates_near` без памяти окон: перебор клеток на каждый
    /// запрос. Служит эталоном для проверки памяти.
    fn plates_near_plain(point: Vec2, radius_l: f64, seed: u64, p: &Params) -> Vec<super::Plate> {
        let g = p.plates.cell_g_l;
        let base_radius = p.plates.query_radius_cells.max(2);
        let Some(nearest) = plate_query_window(point, seed, p, base_radius) else {
            return Vec::new();
        };
        let warp_bound = p.plates.warp_amplitude_l.abs() * crate::math::SQRT_2;
        let d0 = nearest.q.sub(nearest.a.seed_pos).len();
        let reach_l = d0 + 2.0 * (radius_l + 2.0 * warp_bound);
        let cells = ((reach_l / g).ceil() as i64)
            .saturating_add(1)
            .max(base_radius);
        let ci = (nearest.q.x / g).floor() as i64;
        let cj = (nearest.q.z / g).floor() as i64;
        let reach2 = reach_l * reach_l;
        let mut out = Vec::new();
        for dj in -cells..=cells {
            for di in -cells..=cells {
                for plate in seeds_in_cell(seed, ci + di, cj + dj, p) {
                    if nearest.q.dist2(plate.seed_pos) <= reach2 {
                        out.push(plate);
                    }
                }
            }
        }
        out.sort_unstable_by_key(|plate| (plate.id, plate.cell_i, plate.cell_j, plate.index));
        out.dedup_by_key(|plate| plate.id);
        out
    }

    #[test]
    fn plates_near_window_memory_does_not_change_the_answer() {
        let all = [
            Params::defaults(GenVersion::V0, Mode::Gameplay),
            Params::defaults(GenVersion::V1Dev, Mode::Gameplay),
            Params::defaults(GenVersion::V1Dev, Mode::Scientific),
        ];
        // Радиусы и сиды чередуются, точки прыгают между клетками: память
        // на четыре окна успевает и попадать, и вытеснять записи.
        let radii = [0.064, 0.5, 2.43, 12.0];
        let mut checked = 0;
        for round in 0..3 {
            for k in 0..120_u64 {
                let h = splitmix64(k.wrapping_mul(0x9e37_79b9).wrapping_add(round));
                let point = Vec2::new((unit(h) - 0.5) * 160.0, (unit(splitmix64(h)) - 0.5) * 160.0);
                let p = &all[(k % 3) as usize];
                let seed = [42_u64, 7][(k % 2) as usize];
                let radius = radii[((k + round) % 4) as usize];
                // Соседняя точка той же клетки — попадание в память.
                for shift in [0.0, 0.01] {
                    let q = Vec2::new(point.x + shift, point.z);
                    let fast = plates_near(q, radius, seed, p);
                    let plain = plates_near_plain(q, radius, seed, p);
                    assert_eq!(fast, plain, "точка {q:?} радиус {radius} сид {seed}");
                    assert!(!fast.is_empty());
                    checked += 1;
                }
            }
        }
        assert_eq!(checked, 720);
    }

    #[test]
    fn boundary_type_is_symmetric() {
        let p = params();
        let sample = plate_query(Vec2::new(13.0, -7.0), 42, &p).unwrap();
        let (a, b) = (sample.a, sample.b.unwrap());
        let one = boundary_type(&a, &b, sample.q, sample.n_ab, &p);
        let two = boundary_type(&b, &a, sample.q, sample.n_ab.scale(-1.0), &p);
        assert!((one.conv - two.conv).abs() < 1e-12);
        assert!((one.div - two.div).abs() < 1e-12);
        assert!((one.tr - two.tr).abs() < 1e-12);
    }

    #[test]
    fn continent_field_sign_matches_center() {
        let p = params();
        let sample = plate_query(Vec2::new(0.0, 0.0), 7, &p).unwrap();
        let kappa = continent_field(&sample.a, sample.a.center);
        if sample.a.has_continent {
            assert!(kappa > 0.0, "в центре материка κ = {kappa}");
        } else {
            assert!(kappa < 0.0);
        }
        assert_eq!(continent_fraction(-6.0), 0.0);
        assert_eq!(continent_fraction(6.0), 1.0);
    }

    #[test]
    fn plate_colors_are_not_all_the_same() {
        let mut colors = std::collections::BTreeSet::new();
        for k in 0..64_u64 {
            colors.insert(super::plate_color(k.wrapping_mul(0x9E37_79B9_7F4A_7C15)));
        }
        assert!(colors.len() > 50, "уникальных цветов: {}", colors.len());
        let mut channel_varies = false;
        for color in &colors {
            if color[1] != color[0] || color[2] != color[0] {
                channel_varies = true;
            }
        }
        assert!(channel_varies, "все каналы цвета одинаковы");
    }

    #[test]
    fn warp_does_not_fold_the_plane() {
        let p = params();
        for k in 0..200 {
            let x = unit(splitmix64(k)) * 200.0 - 100.0;
            let z = unit(splitmix64(k + 999)) * 200.0 - 100.0;
            let det = warp_jacobian(Vec2::new(x, z), 42, &p);
            // Порог 0,2 из 7.3.2 проверяется слоем `jacobian` в песочнице;
            // здесь проверяем более слабое свойство: отображение не складывается.
            assert!(det > 0.0, "якобиан = {det} в ({x}, {z})");
        }
    }

    /// Порог 0,2 из 7.3.2: на контрольной сетке искажение не должно
    /// приближаться к вырождению ни для одного из тестовых сидов.
    #[test]
    fn warp_jacobian_stays_above_threshold() {
        let p = params();
        let seeds = [42_u64, 1, 12345, u64::MAX - 6];
        let mut lowest = f64::INFINITY;
        for seed in seeds {
            for i in (0..=128).step_by(2) {
                for j in (0..=128).step_by(2) {
                    let x = i as f64 + 0.37;
                    let z = j as f64 + 0.71;
                    let det = warp_jacobian(Vec2::new(x, z), seed, &p);
                    lowest = lowest.min(det);
                    assert!(det > 0.2, "якобиан = {det} при сиде {seed} в ({x}, {z})");
                }
            }
        }
        assert!(lowest > 0.2, "минимум якобиана = {lowest}");
    }
}

/// К4а/часть 2 (Д-110): три ближайших к точке центра плит и расстояния до
/// четырёх ближайших, L. По ним `crust` считает тип деформации у тройного
/// стыка так, что он не зависит от того, какая из плит названа ближайшей.
#[derive(Clone, Copy, Debug)]
pub struct Junction {
    pub plates: [Plate; 3],
    pub dist_l: [f64; 3],
    /// Расстояние до четвёртого центра; бесконечность, если его нет.
    pub fourth_l: f64,
}

/// Три ближайших центра плит вокруг `sample.q`. `None`, если плит меньше трёх.
pub fn junction_query(sample: &PlateSample, seed: u64, params: &Params) -> Option<Junction> {
    sample.b?;
    sample.c?;
    let q = sample.q;
    let mut near: [Option<(f64, usize)>; 4] = [None; 4];
    let g = params.plates.cell_g_l;
    let ci = (q.x / g).floor() as i64;
    let cj = (q.z / g).floor() as i64;
    let cells = params.plates.query_radius_cells.max(2);
    let window = near_window(seed, ci, cj, cells, params);
    for (index, plate) in window.iter().enumerate() {
        let mut entry = (q.dist2(plate.seed_pos), index);
        if near[3].is_some_and(|held| entry.0 >= held.0) {
            continue;
        }
        for slot in near.iter_mut() {
            match slot {
                None => {
                    *slot = Some(entry);
                    break;
                }
                Some(held) if entry.0 < held.0 => std::mem::swap(held, &mut entry),
                Some(_) => {}
            }
        }
    }
    let (a, b, c) = (near[0]?, near[1]?, near[2]?);
    Some(Junction {
        plates: [window[a.1], window[b.1], window[c.1]],
        dist_l: [a.0.sqrt(), b.0.sqrt(), c.0.sqrt()],
        fourth_l: near[3].map_or(f64::INFINITY, |(d2, _)| d2.sqrt()),
    })
}
