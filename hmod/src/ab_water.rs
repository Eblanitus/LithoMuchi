//! Единый бесшовный движок рек и озёр (v10/v12) в мировых координатах.
//!
//! Одна и та же реализация компилируется модом (`hmod`) и песочницей
//! (`crates/litho-sandbox/examples/w2_ab_seamless.rs`) через `#[path]`.
//! Карта мира не режется на тайлы для гидрологии: `HeightStore` строит
//! 32×32 3D-страницы сухого рельефа (`VanillaTerrain::surface_rect_dry`) и
//! грубую 2D-сетку 8 блоков, `WatershedStore` — мировые бассейны с ленивым
//! DAG внутри плиты, `BasinStore` — 3D-чаши снизу вверх. Тайл 256×256 —
//! только окно отображения/выдачи в игру.

#![allow(dead_code)]

use litho_core::channel::{ReachEnd, ReachKind, max_query_radius_l};
use litho_core::hydrology::SurfaceKind;
use litho_core::plates::{Plate, plates_near};
use litho_core::water_profile::{BedMaterial, FlowClass, WaterBody};
use litho_core::{GenVersion, Generator, Mode, Vec2, WaterColumn};

use crate::vanilla_terrain::VanillaTerrain;

use std::cmp::Reverse;
use std::collections::{BTreeSet, BinaryHeap, HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering as AtomicOrdering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Instant;

static T_FINE_PAGE: AtomicU64 = AtomicU64::new(0);
static T_COARSE_PAGE: AtomicU64 = AtomicU64::new(0);
static T_PLATES: AtomicU64 = AtomicU64::new(0);
static T_PLATE_NET: AtomicU64 = AtomicU64::new(0);
static T_PLATE_EXTRACT: AtomicU64 = AtomicU64::new(0);
static T_WATERSHEDS: AtomicU64 = AtomicU64::new(0);
static T_BUILD_WS: AtomicU64 = AtomicU64::new(0);
static T_CHAIN: AtomicU64 = AtomicU64::new(0);
static T_ROUTE_COARSE: AtomicU64 = AtomicU64::new(0);
static T_ROUTE_FINE: AtomicU64 = AtomicU64::new(0);
static T_WS_PROFILE: AtomicU64 = AtomicU64::new(0);
static T_WS_LEVELS: AtomicU64 = AtomicU64::new(0);
static T_WS_HALO: AtomicU64 = AtomicU64::new(0);
static T_CARVE_LAKES: AtomicU64 = AtomicU64::new(0);
static T_BASINS: AtomicU64 = AtomicU64::new(0);
static T_BASIN_PAGE: AtomicU64 = AtomicU64::new(0);
static T_BASIN_SCAN: AtomicU64 = AtomicU64::new(0);
static T_BASIN_FLOOD: AtomicU64 = AtomicU64::new(0);
static T_TILE_HEIGHTS: AtomicU64 = AtomicU64::new(0);
static T_WS_FINE_PREFETCH: AtomicU64 = AtomicU64::new(0);
static T_WS_COARSE_PREFETCH: AtomicU64 = AtomicU64::new(0);
static T_BASIN_PREFETCH: AtomicU64 = AtomicU64::new(0);
static T_TILE_PREFETCH: AtomicU64 = AtomicU64::new(0);
static T_EVAL_RIVER_BLOCK: AtomicU64 = AtomicU64::new(0);
static N_PLATES: AtomicU64 = AtomicU64::new(0);
static N_CHAINS: AtomicU64 = AtomicU64::new(0);
static N_BASINS: AtomicU64 = AtomicU64::new(0);
static N_BASIN_PAGES: AtomicU64 = AtomicU64::new(0);
static N_RF_CALLS: AtomicU64 = AtomicU64::new(0);
static N_RF_PAGES: AtomicU64 = AtomicU64::new(0);
static N_PREF_CALLS: AtomicU64 = AtomicU64::new(0);
static N_PREF_PAGES: AtomicU64 = AtomicU64::new(0);

fn add_ns(counter: &AtomicU64, t0: Instant) {
    counter.fetch_add(t0.elapsed().as_nanos() as u64, AtomicOrdering::Relaxed);
}

/// Сброс встроенных счётчиков профиля (песочница/диагностика).
pub fn reset_profile() {
    for c in [
        &T_FINE_PAGE,
        &T_COARSE_PAGE,
        &T_PLATES,
        &T_PLATE_NET,
        &T_PLATE_EXTRACT,
        &T_WATERSHEDS,
        &T_BUILD_WS,
        &T_CHAIN,
        &T_ROUTE_COARSE,
        &T_ROUTE_FINE,
        &T_WS_PROFILE,
        &T_WS_LEVELS,
        &T_WS_HALO,
        &T_CARVE_LAKES,
        &T_BASINS,
        &T_BASIN_PAGE,
        &T_BASIN_SCAN,
        &T_BASIN_FLOOD,
        &T_TILE_HEIGHTS,
        &T_WS_FINE_PREFETCH,
        &T_WS_COARSE_PREFETCH,
        &T_BASIN_PREFETCH,
        &T_TILE_PREFETCH,
        &T_EVAL_RIVER_BLOCK,
        &N_PLATES,
        &N_CHAINS,
        &N_BASINS,
        &N_BASIN_PAGES,
        &N_RF_CALLS,
        &N_RF_PAGES,
        &N_PREF_CALLS,
        &N_PREF_PAGES,
    ] {
        c.store(0, AtomicOrdering::Relaxed);
    }
}

/// Сводка встроенных счётчиков времени (мс) и числа вызовов.
pub fn profile_summary() -> String {
    let ms = |c: &AtomicU64| c.load(AtomicOrdering::Relaxed) as f64 / 1_000_000.0;
    let n = |c: &AtomicU64| c.load(AtomicOrdering::Relaxed);
    format!(
        "fine_page={:.2}ms coarse_page={:.2}ms plates={:.2}ms(plate_net={:.2}ms plate_extract={:.2}ms n={}) \
         watersheds={:.2}ms build_ws={:.2}ms chain={:.2}ms route_coarse={:.2}ms route_fine={:.2}ms \
         ws_profile={:.2}ms ws_levels={:.2}ms ws_halo={:.2}ms carve_lakes={:.2}ms \
         basins={:.2}ms basin_page={:.2}ms basin_scan={:.2}ms basin_flood={:.2}ms basin_pref={:.2}ms \
         tile_pref={:.2}ms tile_heights={:.2}ms eval_river_block={:.2}ms \
         | chains={} basins={} bpages={} rf_calls={} rf_pages={} pref_calls={} pref_pages={}",
        ms(&T_FINE_PAGE),
        ms(&T_COARSE_PAGE),
        ms(&T_PLATES),
        ms(&T_PLATE_NET),
        ms(&T_PLATE_EXTRACT),
        n(&N_PLATES),
        ms(&T_WATERSHEDS),
        ms(&T_BUILD_WS),
        ms(&T_CHAIN),
        ms(&T_ROUTE_COARSE),
        ms(&T_ROUTE_FINE),
        ms(&T_WS_PROFILE),
        ms(&T_WS_LEVELS),
        ms(&T_WS_HALO),
        ms(&T_CARVE_LAKES),
        ms(&T_BASINS),
        ms(&T_BASIN_PAGE),
        ms(&T_BASIN_SCAN),
        ms(&T_BASIN_FLOOD),
        ms(&T_BASIN_PREFETCH),
        ms(&T_TILE_PREFETCH),
        ms(&T_TILE_HEIGHTS),
        ms(&T_EVAL_RIVER_BLOCK),
        n(&N_CHAINS),
        n(&N_BASINS),
        n(&N_BASIN_PAGES),
        n(&N_RF_CALLS),
        n(&N_RF_PAGES),
        n(&N_PREF_CALLS),
        n(&N_PREF_PAGES),
    )
}

const CELL_BLOCKS: i32 = 2;
const CELL_BLOCKS_F: f64 = 2.0;
const COARSE_MULT: i32 = 4; // 1 грубая клетка = 4 мелких = 8 блоков
const COARSE_BLOCKS_F: f64 = 8.0;

const TILE_BLOCKS: i32 = 256;
const TILE_CELLS: usize = (TILE_BLOCKS / CELL_BLOCKS) as usize; // 128
/// Узлы сетки 2×2-клеток с одной дополнительной строкой/столбцом из ореола.
const GRID_SIDE: usize = TILE_CELLS + 1; // 129
/// Клетки с ореолом -1..=TILE_CELLS для бесшовной проверки углов.
const EXT_SIDE: usize = TILE_CELLS + 2; // 130
const RASTER_HALO: usize = 20; // 40 блоков запаса вокруг тайла
const BUF_SIDE: usize = TILE_CELLS + 2 * RASTER_HALO; // 168

const PAGE_CELLS: i32 = 32; // 64×64 блоков на страницу мелких высот
const SMOOTH_PAD: i32 = 14; // pad страницы сглаживания
const COARSE_PAGE_CELLS: i32 = 32; // 256×256 блоков на страницу грубых высот
const COARSE_SMOOTH_PAD: i32 = 4;

const SEA_LEVEL: f64 = 63.0;
const BANK_MARGIN: f64 = 0.5;
const MAX_BANK_SEAL: f64 = 2.0;

const QUERY_MARGIN: f64 = 220.0;
const ROUTE_MARGIN: f64 = 155.0;
const LAKE_DEP_MARGIN: f64 = 680.0;

const UP_PENALTY: f64 = 20.0;
const OVER_SOURCE_PENALTY: f64 = 10.0;
const OVER_SOURCE_QUAD: f64 = 0.9;
const RIDGE_PENALTY: f64 = 10.0;
const MIN_STEP_COST: f64 = 0.30;
const WIDTH_PINCH_PENALTY: f64 = 3.2;
const WIDTH_SIDE_PENALTY: f64 = 1.0;
const PERCH_PENALTY: f64 = 0.35;
const GUIDE_PULL: f64 = 0.08;

const BASIN_PAGE_CELLS: i32 = 32;
const MAX_BASIN_CELLS: usize = 3600;
const MAX_BASIN_RADIUS_CELLS: i32 = 56;

fn hash2(seed: i64, ix: i64, iz: i64) -> f64 {
    let mut h = ix.wrapping_mul(374_761_393)
        ^ iz.wrapping_mul(668_265_263)
        ^ seed.wrapping_mul(1_442_695_041);
    h = (h ^ (h >> 13)).wrapping_mul(1_274_126_177);
    h ^= h >> 16;
    ((h as u64) & 0x00FF_FFFF) as f64 / 16_777_215.0
}

fn value_noise_2d(seed: i64, x: f64, z: f64, scale: f64) -> f64 {
    let fx = x / scale;
    let fz = z / scale;
    let ix = fx.floor() as i64;
    let iz = fz.floor() as i64;
    let tx = fx - ix as f64;
    let tz = fz - iz as f64;
    let ux = tx * tx * (3.0 - 2.0 * tx);
    let uz = tz * tz * (3.0 - 2.0 * tz);
    let v00 = hash2(seed, ix, iz);
    let v10 = hash2(seed, ix + 1, iz);
    let v01 = hash2(seed, ix, iz + 1);
    let v11 = hash2(seed, ix + 1, iz + 1);
    let a = v00 + (v10 - v00) * ux;
    let b = v01 + (v11 - v01) * ux;
    a + (b - a) * uz
}

fn meander_field(seed: i64, x: f64, z: f64) -> f64 {
    0.72 * value_noise_2d(seed, x, z, 190.0)
        + 0.28 * value_noise_2d(seed, x + 317.0, z - 193.0, 92.0)
}

// ---------------------------------------------------------------------------
// Материалы дна/берега: единая формула для мода (`water.rs`) и песочницы.
// ---------------------------------------------------------------------------

/// Длина волны пятен `disk_sand`/`disk_gravel`/`disk_clay` в блоках.
pub const MATERIAL_PATCH_SCALE: f64 = 10.0;
/// Доля берега с пятном песка/гравия/глины у обычной воды (~50–55 % —
/// мягкий ванильный песчаный берег как в 0.5.4.2).
pub const ORDINARY_SHORE_THRESHOLD: f64 = 0.62;
/// Спецматериалы (соль, болото, кратер, подмыв): рваная кромка.
pub const SPECIAL_SHORE_THRESHOLD: f64 = 0.38;
/// Второй блок суши у спецматериала — реже.
pub const SPECIAL_SHORE_TOP_THRESHOLD: f64 = 0.58;
/// Доля естественного дна, которую пятна не трогают (~35 % родной земли).
pub const BED_PATCH_THRESHOLD: f64 = 0.55;
/// Редкие проплешины родной породы среди гравия/гальки.
pub const ROCKY_NATURAL_THRESHOLD: f64 = 0.18;

const MATERIAL_NOISE_OCTAVE: u64 = 0x9E37_79B9_7F4A_7C15;
const MATERIAL_NOISE_MATERIAL: u64 = 0x51ED_2709_9D1B_8F1C;

/// Порог проплешин родной земли среди мха болота (~11 %).
const SWAMP_NATIVE_THRESHOLD: f64 = 0.30;
/// Порог глиняных проплешин среди мха болота (~13 %).
const SWAMP_CLAY_THRESHOLD: f64 = 0.38;
/// Порог песчаных проплешин среди кальцита солёного озера (~24 %).
const SALT_GAP_THRESHOLD: f64 = 0.38;
/// Глинистое дно стариц: `Some(Clay)` при `patch_noise >= 0.35`.
const OXBOW_CLAY_THRESHOLD: f64 = 0.35;
/// Пятна вади: ~24 % естественного грунта остаётся нетронутым.
const DRYBASIN_PATCH_THRESHOLD: f64 = 0.38;

/// Маска спокойствия по расстоянию от кромки воды в блоках (эталон:
/// `calm_blocks = [1.5, 6.0]` для игрового водного обновления).
pub fn calm_from_edge_blocks(d_blocks: f64) -> f32 {
    if d_blocks <= 1.5 {
        0.0
    } else if d_blocks >= 6.0 {
        1.0
    } else {
        let t = (d_blocks - 1.5) / 4.5;
        (t * t * (3.0 - 2.0 * t)) as f32
    }
}

struct RiverBlockEval {
    wet: bool,
    level: f64,
    bank_level: f64,
    bed: f64,
    flow: FlowClass,
    bed_mat: BedMaterial,
    shore_mat: BedMaterial,
    d_blocks: f64,
    d_wet: f64,
    tgt: f64,
    w: f64,
    calm: f32,
}

fn station_materials(seed: i64, st: &RiverStation, bx: i32, bz: i32) -> (BedMaterial, BedMaterial) {
    let wx = bx as f64 + 0.5;
    let wz = bz as f64 + 0.5;
    match st.flow {
        FlowClass::FallTop => (BedMaterial::Cobble, BedMaterial::Gravel),
        FlowClass::Rapid | FlowClass::Cascade | FlowClass::Plunge => {
            let n = value_noise_2d(seed, wx + 211.0, wz - 133.0, 14.0);
            let bed = if n < 0.55 {
                BedMaterial::Cobble
            } else {
                BedMaterial::Gravel
            };
            (bed, BedMaterial::Gravel)
        }
        FlowClass::Riffle => (BedMaterial::Gravel, BedMaterial::Gravel),
        _ if st.level >= 125.0 => (BedMaterial::Gravel, BedMaterial::Gravel),
        _ if st.dry_climate => (BedMaterial::Clay, BedMaterial::Clay),
        _ => (BedMaterial::Sand, BedMaterial::Sand),
    }
}

/// 1-блочная оценка речной колонки/берега/маски по станциям русла.
/// Чистая функция от мировых координат блока `(wx, wz)`: станции берутся
/// из мировых цепочек, поэтому швы тайлов 256x256 не видны.
fn eval_river_block(
    seed: i64,
    edge_seed: u64,
    bed_seed: u64,
    stations: &[RiverStation],
    buckets: &HashMap<(i32, i32), Vec<usize>>,
    wx: i32,
    wz: i32,
) -> Option<RiverBlockEval> {
    if stations.is_empty() {
        return None;
    }
    let cx = wx as f64 + 0.5;
    let cz = wz as f64 + 0.5;
    const BK: f64 = 16.0;
    let bx = (cx / BK).floor() as i32;
    let bz = (cz / BK).floor() as i32;
    let mut best_d2 = f64::INFINITY;
    let mut best_idx = usize::MAX;
    let mut best_t = 0.0_f64;
    for r in 0..=2_i32 {
        if best_idx != usize::MAX && (f64::from(r) - 1.0) * BK > best_d2.sqrt() + 2.0 {
            break;
        }
        for ddz in -r..=r {
            for ddx in -r..=r {
                if r > 0 && ddx.abs() != r && ddz.abs() != r {
                    continue;
                }
                let Some(list) = buckets.get(&(bx + ddx, bz + ddz)) else {
                    continue;
                };
                for &i in list {
                    let st = &stations[i];
                    let (d2, t) = dist2_point_segment(cx, cz, st.px, st.pz, st.sx, st.sz);
                    if d2 < best_d2 {
                        best_d2 = d2;
                        best_idx = i;
                        best_t = t;
                    }
                }
            }
        }
    }
    if best_idx == usize::MAX {
        return None;
    }
    let st = &stations[best_idx];
    let d_abs = best_d2.sqrt();
    let qx = st.px + (st.sx - st.px) * best_t;
    let qz = st.pz + (st.sz - st.pz) * best_t;
    let lat = (cx - qx) * st.nx + (cz - qz) * st.nz;
    let half_side = if lat >= 0.0 { st.half_l } else { st.half_r };
    let half_base = 0.5 * (st.half_l + st.half_r);
    let amp = 1.5_f64.min(0.22 * half_base);
    let edge_n =
        litho_core::noise::fbm2_unit(edge_seed, cx / 16.0, cz / 16.0, 1.0, 2, 0.5).clamp(-1.0, 1.0);
    let edge_delta = amp * 0.5 * edge_n;
    let half_eff = (half_side + edge_delta).max(1.0);
    let bank_level = if st.guard_step {
        st.level
    } else {
        st.level - 1.0
    };
    if d_abs <= half_eff {
        let mut depth = st.depth;
        let (mut bed_mat, mut shore_mat) = station_materials(seed, st, wx, wz);
        if st.bend_active {
            let inner = (lat >= 0.0) == (st.curv > 0.0);
            if inner {
                depth *= 0.55;
                bed_mat = BedMaterial::Sand;
                shore_mat = BedMaterial::Sand;
            } else {
                depth *= 1.30;
                bed_mat = BedMaterial::Underwash;
                shore_mat = BedMaterial::Underwash;
            }
        }
        let shape = (1.0 - (d_abs / half_base.max(0.5)).powi(2)).max(0.35);
        let n = litho_core::noise::fbm2_unit(bed_seed, cx / 12.0, cz / 12.0, 1.0, 2, 0.5)
            .clamp(-1.0, 1.0);
        let carved = (depth * shape + n).clamp(1.0, 5.0);
        let bed = (st.level - carved).min(st.level - 1.0);
        return Some(RiverBlockEval {
            wet: true,
            level: st.level,
            bank_level,
            bed,
            flow: st.flow,
            bed_mat,
            shore_mat,
            d_blocks: 0.0,
            d_wet: 0.0,
            tgt: bed,
            w: 1.0,
            calm: 0.0,
        });
    }
    let d_wet = d_abs - half_eff;
    let d_blocks = d_abs - half_side;
    if d_wet > 14.0 || d_blocks > 14.0 {
        return None;
    }
    let fp = st.fp_w * (st.half_l + st.half_r).max(1.0);
    let dp = d_wet - 2.0;
    let bank_base = if st.guard_step { 1.0 } else { 0.0 };
    let outer_bend = st.bend_active && !((lat >= 0.0) == (st.curv > 0.0));
    let wall_slope = if outer_bend {
        st.wall_slope * 1.35
    } else {
        st.wall_slope
    };
    let tgt = if dp <= 0.0 {
        bank_level
    } else if dp <= fp {
        let t = (dp / fp.max(1e-6)).clamp(0.0, 1.0);
        let s = t * t * (3.0 - 2.0 * t);
        bank_level + (st.level + bank_base - bank_level) * s
    } else {
        st.level + bank_base + wall_slope * (dp - fp)
    };
    let t_out = ((d_wet - 2.0) / (st.reach_blocks - 2.0).max(1.0)).clamp(0.0, 1.0);
    let w_detail = t_out * t_out * (3.0 - 2.0 * t_out);
    let w = 1.0 - w_detail;
    let (bed_mat, shore_mat) = station_materials(seed, st, wx, wz);
    Some(RiverBlockEval {
        wet: false,
        level: st.level,
        bank_level,
        bed: st.level,
        flow: st.flow,
        bed_mat,
        shore_mat,
        d_blocks,
        d_wet,
        tgt,
        w,
        calm: calm_from_edge_blocks(d_wet),
    })
}

fn mat_hash_unit(seed: u64, x: i32, z: i32) -> f64 {
    let mut h = seed
        ^ (i64::from(x) as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15)
        ^ (i64::from(z) as u64).wrapping_mul(0xC2B2_AE3D_27D4_EB4F);
    h ^= h >> 30;
    h = h.wrapping_mul(0xBF58_476D_1CE4_E5B9);
    h ^= h >> 27;
    h = h.wrapping_mul(0x94D0_49BB_1331_11EB);
    h ^= h >> 31;
    (h >> 11) as f64 * (1.0 / (1u64 << 53) as f64)
}

fn mat_smooth_step(t: f64) -> f64 {
    t * t * (3.0 - 2.0 * t)
}

/// Гладкий 2D value-шум на решётке с шагом `scale` блоков.
pub fn material_value_noise(seed: u64, x: f64, z: f64, scale: f64) -> f64 {
    let fx = x / scale;
    let fz = z / scale;
    let ix = fx.floor();
    let iz = fz.floor();
    let tx = mat_smooth_step(fx - ix);
    let tz = mat_smooth_step(fz - iz);
    let ix = ix as i32;
    let iz = iz as i32;
    let a = mat_hash_unit(seed, ix, iz);
    let b = mat_hash_unit(seed, ix + 1, iz);
    let c = mat_hash_unit(seed, ix, iz + 1);
    let d = mat_hash_unit(seed, ix + 1, iz + 1);
    let top = a + (b - a) * tx;
    let bottom = c + (d - c) * tx;
    top + (bottom - top) * tz
}

/// fbm из двух октав, λ ≈ 8–12 блоков.
pub fn patch_noise(seed: u64, x: i32, z: i32) -> f64 {
    let x = f64::from(x);
    let z = f64::from(z);
    material_value_noise(seed, x, z, MATERIAL_PATCH_SCALE) * 0.65
        + material_value_noise(
            seed ^ MATERIAL_NOISE_OCTAVE,
            x,
            z,
            MATERIAL_PATCH_SCALE * 0.5,
        ) * 0.35
}

/// Материал пятна в точке при `patch_noise >= threshold`.
pub fn patch_material(
    seed: u64,
    x: i32,
    z: i32,
    threshold: f64,
    rocky: bool,
) -> Option<BedMaterial> {
    let cutoff = if rocky {
        ROCKY_NATURAL_THRESHOLD
    } else {
        threshold
    };
    if patch_noise(seed, x, z) < cutoff {
        return None;
    }
    let pick = material_value_noise(
        seed ^ MATERIAL_NOISE_MATERIAL,
        f64::from(x),
        f64::from(z),
        MATERIAL_PATCH_SCALE * 0.7,
    );
    Some(if rocky {
        if pick < 0.65 {
            BedMaterial::Gravel
        } else {
            BedMaterial::Sand
        }
    } else if pick < 0.33 {
        BedMaterial::Clay
    } else if pick < 0.66 {
        BedMaterial::Sand
    } else {
        BedMaterial::Gravel
    })
}

/// Порожистое/горное русло, где гравий и галька преобладают.
pub fn is_rocky_column(column: &WaterColumn) -> bool {
    matches!(
        column.flow,
        FlowClass::Riffle
            | FlowClass::Rapid
            | FlowClass::Cascade
            | FlowClass::FallTop
            | FlowClass::Plunge
    ) || (column.kind != SurfaceKind::River && matches!(column.bed_mat, BedMaterial::Gravel))
}

/// Спецматериал, который сохраняет свою раскладку (болото, соль, туф, подмыв).
pub fn is_special_bed_column(column: &WaterColumn) -> bool {
    matches!(
        column.bed_mat,
        BedMaterial::Mud
            | BedMaterial::Moss
            | BedMaterial::Tuff
            | BedMaterial::Salt
            | BedMaterial::Underwash
    ) || matches!(
        column.body,
        WaterBody::Swamp | WaterBody::SaltLake | WaterBody::DryBasin | WaterBody::Crater
    )
}

/// Берег спецтипа, где материал кроет широко, но рвано.
pub fn is_special_shore_column(column: &WaterColumn) -> bool {
    matches!(
        column.shore_mat,
        BedMaterial::Mud
            | BedMaterial::Moss
            | BedMaterial::Tuff
            | BedMaterial::Salt
            | BedMaterial::Underwash
    ) || matches!(
        column.body,
        WaterBody::Swamp | WaterBody::SaltLake | WaterBody::DryBasin | WaterBody::Crater
    )
}

/// Что положить на дно под нижним источником, `None` — оставить грунт.
pub fn resolved_bed_material(
    seed: u64,
    x: i32,
    z: i32,
    column: &WaterColumn,
) -> Option<BedMaterial> {
    if column.body == WaterBody::DryBasin || column.kind == SurfaceKind::DryBasin {
        if patch_noise(seed, x, z) < DRYBASIN_PATCH_THRESHOLD {
            return None;
        }
        return Some(match column.bed_mat {
            BedMaterial::None => BedMaterial::Gravel,
            bed => bed,
        });
    }
    if column.body == WaterBody::Oxbow {
        return if patch_noise(seed, x, z) >= OXBOW_CLAY_THRESHOLD {
            Some(BedMaterial::Clay)
        } else {
            None
        };
    }
    if column.body == WaterBody::SaltLake || column.kind == SurfaceKind::SaltLake {
        return if patch_noise(seed, x, z) < SALT_GAP_THRESHOLD {
            Some(BedMaterial::Sand)
        } else {
            Some(BedMaterial::Salt)
        };
    }
    if column.body == WaterBody::Swamp || column.kind == SurfaceKind::Swamp {
        let n = patch_noise(seed, x, z);
        if n < SWAMP_NATIVE_THRESHOLD {
            return None;
        }
        if n < SWAMP_CLAY_THRESHOLD {
            return Some(BedMaterial::Clay);
        }
        return Some(match column.bed_mat {
            BedMaterial::None => BedMaterial::Mud,
            bed => bed,
        });
    }
    match column.bed_mat {
        BedMaterial::None => None,
        bed if is_special_bed_column(column) => Some(bed),
        _ => patch_material(seed, x, z, BED_PATCH_THRESHOLD, is_rocky_column(column)),
    }
}

/// Порог пятна береговой раскраски (верхний/нижний блок суши).
pub fn shore_material_threshold(column: &WaterColumn, is_top: bool) -> f64 {
    if is_special_shore_column(column) {
        if is_top {
            SPECIAL_SHORE_TOP_THRESHOLD
        } else {
            SPECIAL_SHORE_THRESHOLD
        }
    } else {
        ORDINARY_SHORE_THRESHOLD
    }
}

/// Что положить на сухой берег в точке, `None` — оставить родной грунт.
pub fn resolved_shore_material(
    seed: u64,
    x: i32,
    z: i32,
    column: &WaterColumn,
    is_top: bool,
) -> Option<BedMaterial> {
    if column.body == WaterBody::DryBasin || column.kind == SurfaceKind::DryBasin {
        return Some(BedMaterial::Sand);
    }
    if column.shore_mat == BedMaterial::None {
        return None;
    }
    if !is_special_shore_column(column) && column.shore_mat == BedMaterial::Clay {
        return None;
    }
    if patch_noise(seed, x, z) < shore_material_threshold(column, is_top) {
        return None;
    }
    Some(column.shore_mat)
}

/// Единая формула пятен для игры и песочницы: `(дно, берег)`.
pub fn resolved_bed_and_shore_material(
    seed: u64,
    x: i32,
    z: i32,
    column: &WaterColumn,
) -> (Option<BedMaterial>, Option<BedMaterial>) {
    (
        resolved_bed_material(seed, x, z, column),
        resolved_shore_material(seed, x, z, column, false),
    )
}

/// Климатические и глубинные материалы озёр.
///
/// `shore_dist` — расстояние от берега в клетках (0 у кромки).
/// Возвращает `(bed_mat, shore_mat)`.
#[allow(clippy::too_many_arguments)]
pub fn lake_materials(
    seed: i64,
    gx: i32,
    gz: i32,
    lake_lvl: f64,
    shore_dist: u32,
    t_c: f64,
    aridity_ratio: f64,
    is_salt: bool,
    is_oxbow: bool,
) -> (BedMaterial, BedMaterial) {
    if is_salt {
        return (BedMaterial::Salt, BedMaterial::Salt);
    }
    if is_oxbow {
        return (BedMaterial::Clay, BedMaterial::Sand);
    }
    let wx = gx as f64 * CELL_BLOCKS_F;
    let wz = gz as f64 * CELL_BLOCKS_F;
    let noise = value_noise_2d(seed, wx + 71.0, wz - 113.0, 21.0);
    if t_c < 2.0 || lake_lvl >= 105.0 {
        // Холодные и горные озёра: гравий/галька, никакого жёлтого песка.
        let bed = if shore_dist >= 3 && noise > 0.62 {
            BedMaterial::Cobble
        } else {
            BedMaterial::Gravel
        };
        return (bed, BedMaterial::Gravel);
    }
    if aridity_ratio >= 1.35 && t_c >= 10.0 {
        // Тёплые/сухие озёра: песок и глина.
        let bed = if noise < 0.30 {
            BedMaterial::Clay
        } else {
            BedMaterial::Sand
        };
        return (bed, BedMaterial::Sand);
    }
    // Умеренные и влажные лесные/равнинные озёра.
    if shore_dist >= 3 {
        let bed = if noise < 0.25 {
            BedMaterial::Mud
        } else if noise < 0.50 {
            BedMaterial::Clay
        } else if noise < 0.70 {
            BedMaterial::Gravel
        } else {
            BedMaterial::None
        };
        let shore = if noise < 0.55 {
            BedMaterial::Sand
        } else {
            BedMaterial::Gravel
        };
        (bed, shore)
    } else {
        let bed = if noise < 0.45 {
            BedMaterial::Sand
        } else if noise < 0.65 {
            BedMaterial::Gravel
        } else {
            BedMaterial::None
        };
        let shore = if noise < 0.55 {
            BedMaterial::Sand
        } else {
            BedMaterial::Gravel
        };
        (bed, shore)
    }
}

struct LruMap<K, V> {
    map: HashMap<K, V>,
    order: VecDeque<K>,
    cap: usize,
}

impl<K: Eq + std::hash::Hash + Clone, V: Clone> LruMap<K, V> {
    fn new(cap: usize) -> Self {
        Self {
            map: HashMap::with_capacity(cap.min(64)),
            order: VecDeque::with_capacity(cap.min(64)),
            cap,
        }
    }
    fn get(&mut self, key: &K) -> Option<V> {
        let value = self.map.get(key).cloned();
        if value.is_some()
            && let Some(pos) = self.order.iter().position(|k| k == key)
        {
            self.order.remove(pos);
            self.order.push_back(key.clone());
        }
        value
    }
    fn contains_key(&self, key: &K) -> bool {
        self.map.contains_key(key)
    }
    fn insert(&mut self, key: K, value: V) {
        if let Some(slot) = self.map.get_mut(&key) {
            *slot = value;
            return;
        }
        if self.order.len() >= self.cap
            && let Some(oldest) = self.order.pop_front()
        {
            self.map.remove(&oldest);
        }
        self.order.push_back(key.clone());
        self.map.insert(key, value);
    }
}

fn add_fine_pages_for_box(set: &mut BTreeSet<(i32, i32)>, gx0: i32, gz0: i32, gx1: i32, gz1: i32) {
    let px0 = gx0.div_euclid(PAGE_CELLS);
    let px1 = gx1.div_euclid(PAGE_CELLS);
    let pz0 = gz0.div_euclid(PAGE_CELLS);
    let pz1 = gz1.div_euclid(PAGE_CELLS);
    for pz in pz0..=pz1 {
        for px in px0..=px1 {
            set.insert((px, pz));
        }
    }
}

// ---------------------------------------------------------------------------
// Слой 0: Мировой кеш сухого рельефа и мирового сглаживания.
// ---------------------------------------------------------------------------

struct FineSmoothPage {
    routing: Vec<f32>,
    smooth: Vec<f32>,
}

struct CoarseSmoothPage {
    routing: Vec<f32>,
    smooth: Vec<f32>,
}

fn sample_fine_page_raw(
    g: &Generator,
    mode: Mode,
    vt: &VanillaTerrain,
    px: i32,
    pz: i32,
) -> Vec<f32> {
    let t_page = Instant::now();
    let side = PAGE_CELLS as usize;
    let x0 = px * PAGE_CELLS * CELL_BLOCKS;
    let z0 = pz * PAGE_CELLS * CELL_BLOCKS;
    let mut data = vec![SEA_LEVEL as f32; side * side];
    let ys = vt.surface_rect_dry(g, mode, x0, z0, side, side, CELL_BLOCKS);
    for (dst, y) in data.iter_mut().zip(ys) {
        *dst = y as f32;
    }
    add_ns(&T_FINE_PAGE, t_page);
    data
}

fn sample_coarse_page_raw(g: &Generator, px: i32, pz: i32) -> Vec<f32> {
    let t_page = Instant::now();
    let side = COARSE_PAGE_CELLS as usize;
    let cell_blocks = CELL_BLOCKS * COARSE_MULT;
    let x0 = px * COARSE_PAGE_CELLS * cell_blocks;
    let z0 = pz * COARSE_PAGE_CELLS * cell_blocks;
    let mut data = vec![SEA_LEVEL as f32; side * side];
    for lz in 0..side {
        let wz = f64::from(z0 + (lz as i32) * cell_blocks);
        for lx in 0..side {
            let wx = f64::from(x0 + (lx as i32) * cell_blocks);
            data[lz * side + lx] =
                g.dry_surface_at(wx, wz).ok().flatten().unwrap_or(SEA_LEVEL) as f32;
        }
    }
    add_ns(&T_COARSE_PAGE, t_page);
    data
}

const FINE_RAW_CAP: usize = 2048;
const FINE_SMOOTH_CAP: usize = 512;
const COARSE_RAW_CAP: usize = 512;
const COARSE_SMOOTH_CAP: usize = 512;
const OCEAN_CACHE_CAP: usize = 32768;

struct HeightStore {
    g: Arc<Generator>,
    vt: Arc<VanillaTerrain>,
    mode: Mode,
    fine_raw: LruMap<(i32, i32), Arc<Vec<f32>>>,
    fine_smooth: LruMap<(i32, i32), Arc<FineSmoothPage>>,
    coarse_raw: LruMap<(i32, i32), Arc<Vec<f32>>>,
    coarse_smooth: LruMap<(i32, i32), Arc<CoarseSmoothPage>>,
    fine_pages_built: usize,
    coarse_pages_built: usize,
    ocean_coarse_cache: HashMap<(i32, i32), bool>,
    ocean_fine_cache: HashMap<(i32, i32), bool>,
    last_fine_key: Option<(i32, i32)>,
    last_fine_page: Option<Arc<Vec<f32>>>,
    last_fine_smooth_key: Option<(i32, i32)>,
    last_fine_smooth_page: Option<Arc<FineSmoothPage>>,
    last_coarse_key: Option<(i32, i32)>,
    last_coarse_page: Option<Arc<Vec<f32>>>,
    last_coarse_smooth_key: Option<(i32, i32)>,
    last_coarse_smooth_page: Option<Arc<CoarseSmoothPage>>,
}

impl HeightStore {
    fn new(g: Arc<Generator>, vt: Arc<VanillaTerrain>, mode: Mode) -> Self {
        Self {
            g,
            vt,
            mode,
            fine_raw: LruMap::new(FINE_RAW_CAP),
            fine_smooth: LruMap::new(FINE_SMOOTH_CAP),
            coarse_raw: LruMap::new(COARSE_RAW_CAP),
            coarse_smooth: LruMap::new(COARSE_SMOOTH_CAP),
            fine_pages_built: 0,
            coarse_pages_built: 0,
            ocean_coarse_cache: HashMap::new(),
            ocean_fine_cache: HashMap::new(),
            last_fine_key: None,
            last_fine_page: None,
            last_fine_smooth_key: None,
            last_fine_smooth_page: None,
            last_coarse_key: None,
            last_coarse_page: None,
            last_coarse_smooth_key: None,
            last_coarse_smooth_page: None,
        }
    }

    fn prefetch_fine_pages(&mut self, pages: impl IntoIterator<Item = (i32, i32)>) {
        let mut todo: Vec<(i32, i32)> = pages
            .into_iter()
            .filter(|p| !self.fine_raw.contains_key(p))
            .collect();
        todo.sort_unstable();
        todo.dedup();
        if todo.is_empty() {
            return;
        }
        N_PREF_CALLS.fetch_add(1, AtomicOrdering::Relaxed);
        N_PREF_PAGES.fetch_add(todo.len() as u64, AtomicOrdering::Relaxed);
        let threads = std::thread::available_parallelism()
            .map(|v| v.get())
            .unwrap_or(4)
            .min(12)
            .min(todo.len());
        if threads <= 1 {
            for (px, pz) in todo {
                let data = sample_fine_page_raw(&self.g, self.mode, &self.vt, px, pz);
                self.fine_raw.insert((px, pz), Arc::new(data));
                self.fine_pages_built += 1;
            }
            return;
        }
        let g_ref = Arc::clone(&self.g);
        let vt_ref = Arc::clone(&self.vt);
        let mode = self.mode;
        let next = AtomicUsize::new(0);
        #[allow(clippy::type_complexity)]
        let results: Vec<Vec<((i32, i32), Arc<Vec<f32>>)>> = std::thread::scope(|scope| {
            let mut handles = Vec::with_capacity(threads);
            for _ in 0..threads {
                let todo_ref = &todo;
                let next_ref = &next;
                let g_local = Arc::clone(&g_ref);
                let vt_local = Arc::clone(&vt_ref);
                handles.push(scope.spawn(move || {
                    let mut local = Vec::new();
                    loop {
                        let i = next_ref.fetch_add(1, AtomicOrdering::Relaxed);
                        if i >= todo_ref.len() {
                            break;
                        }
                        let (px, pz) = todo_ref[i];
                        let data = sample_fine_page_raw(&g_local, mode, &vt_local, px, pz);
                        local.push(((px, pz), Arc::new(data)));
                    }
                    local
                }));
            }
            handles
                .into_iter()
                .map(|h| h.join().expect("fine page worker"))
                .collect()
        });
        for chunk in results {
            for (key, page) in chunk {
                self.fine_raw.insert(key, page);
                self.fine_pages_built += 1;
            }
        }
    }

    fn prefetch_coarse_pages(&mut self, pages: impl IntoIterator<Item = (i32, i32)>) {
        let mut todo: Vec<(i32, i32)> = pages
            .into_iter()
            .filter(|p| !self.coarse_raw.contains_key(p))
            .collect();
        todo.sort_unstable();
        todo.dedup();
        if todo.is_empty() {
            return;
        }
        let threads = std::thread::available_parallelism()
            .map(|v| v.get())
            .unwrap_or(4)
            .min(12)
            .min(todo.len());
        if threads <= 1 {
            for (px, pz) in todo {
                let data = sample_coarse_page_raw(&self.g, px, pz);
                self.coarse_raw.insert((px, pz), Arc::new(data));
                self.coarse_pages_built += 1;
            }
            return;
        }
        let g_ref = Arc::clone(&self.g);
        let next = AtomicUsize::new(0);
        #[allow(clippy::type_complexity)]
        let results: Vec<Vec<((i32, i32), Arc<Vec<f32>>)>> = std::thread::scope(|scope| {
            let mut handles = Vec::with_capacity(threads);
            for _ in 0..threads {
                let todo_ref = &todo;
                let next_ref = &next;
                let g_local = Arc::clone(&g_ref);
                handles.push(scope.spawn(move || {
                    let mut local = Vec::new();
                    loop {
                        let i = next_ref.fetch_add(1, AtomicOrdering::Relaxed);
                        if i >= todo_ref.len() {
                            break;
                        }
                        let (px, pz) = todo_ref[i];
                        let data = sample_coarse_page_raw(&g_local, px, pz);
                        local.push(((px, pz), Arc::new(data)));
                    }
                    local
                }));
            }
            handles
                .into_iter()
                .map(|h| h.join().expect("coarse page worker"))
                .collect()
        });
        for chunk in results {
            for (key, page) in chunk {
                self.coarse_raw.insert(key, page);
                self.coarse_pages_built += 1;
            }
        }
    }

    fn prefetch_fine_pages_for_cells_expanded(
        &mut self,
        cells: impl IntoIterator<Item = (i32, i32)>,
        expand: i32,
    ) {
        let mut smooth_pages: BTreeSet<(i32, i32)> = BTreeSet::new();
        for (gx, gz) in cells {
            let px0 = ((gx - expand) - SMOOTH_PAD).div_euclid(PAGE_CELLS);
            let px1 = ((gx + expand) - SMOOTH_PAD).div_euclid(PAGE_CELLS);
            let pz0 = ((gz - expand) - SMOOTH_PAD).div_euclid(PAGE_CELLS);
            let pz1 = ((gz + expand) - SMOOTH_PAD).div_euclid(PAGE_CELLS);
            for pz in pz0..=pz1 {
                for px in px0..=px1 {
                    smooth_pages.insert((px, pz));
                }
            }
        }
        let mut raw_pages: BTreeSet<(i32, i32)> = BTreeSet::new();
        for &(px, pz) in &smooth_pages {
            for dz in 0..=1 {
                for dx in 0..=1 {
                    raw_pages.insert((px + dx, pz + dz));
                }
            }
        }
        self.prefetch_fine_pages(raw_pages);
    }

    fn prefetch_fine_pages_for_cells_per_cell_expand(
        &mut self,
        cells: impl IntoIterator<Item = (i32, i32, i32)>,
    ) {
        let mut smooth_pages: BTreeSet<(i32, i32)> = BTreeSet::new();
        for (gx, gz, expand) in cells {
            let px0 = ((gx - expand) - SMOOTH_PAD).div_euclid(PAGE_CELLS);
            let px1 = ((gx + expand) - SMOOTH_PAD).div_euclid(PAGE_CELLS);
            let pz0 = ((gz - expand) - SMOOTH_PAD).div_euclid(PAGE_CELLS);
            let pz1 = ((gz + expand) - SMOOTH_PAD).div_euclid(PAGE_CELLS);
            for pz in pz0..=pz1 {
                for px in px0..=px1 {
                    smooth_pages.insert((px, pz));
                }
            }
        }
        let mut raw_pages: BTreeSet<(i32, i32)> = BTreeSet::new();
        for &(px, pz) in &smooth_pages {
            for dz in 0..=1 {
                for dx in 0..=1 {
                    raw_pages.insert((px + dx, pz + dz));
                }
            }
        }
        self.prefetch_fine_pages(raw_pages);
    }

    fn prefetch_coarse_pages_for_cells_per_cell_expand(
        &mut self,
        cells: impl IntoIterator<Item = (i32, i32, i32)>,
    ) {
        let mut smooth_pages: BTreeSet<(i32, i32)> = BTreeSet::new();
        for (cx, cz, expand) in cells {
            let px0 = ((cx - expand) - COARSE_SMOOTH_PAD).div_euclid(COARSE_PAGE_CELLS);
            let px1 = ((cx + expand) - COARSE_SMOOTH_PAD).div_euclid(COARSE_PAGE_CELLS);
            let pz0 = ((cz - expand) - COARSE_SMOOTH_PAD).div_euclid(COARSE_PAGE_CELLS);
            let pz1 = ((cz + expand) - COARSE_SMOOTH_PAD).div_euclid(COARSE_PAGE_CELLS);
            for pz in pz0..=pz1 {
                for px in px0..=px1 {
                    smooth_pages.insert((px, pz));
                }
            }
        }
        let mut raw_pages: BTreeSet<(i32, i32)> = BTreeSet::new();
        for &(px, pz) in &smooth_pages {
            for dz in 0..=1 {
                for dx in 0..=1 {
                    raw_pages.insert((px + dx, pz + dz));
                }
            }
        }
        self.prefetch_coarse_pages(raw_pages);
    }

    fn prefetch_fine_cells_box(&mut self, gx0: i32, gz0: i32, gx1: i32, gz1: i32) {
        let mut pages = BTreeSet::new();
        add_fine_pages_for_box(&mut pages, gx0, gz0, gx1, gz1);
        self.prefetch_fine_pages(pages);
    }

    fn get_fine_page(&mut self, px: i32, pz: i32) -> Arc<Vec<f32>> {
        if let Some(p) = self.fine_raw.get(&(px, pz)) {
            return p;
        }
        let data = sample_fine_page_raw(&self.g, self.mode, &self.vt, px, pz);
        let arc = Arc::new(data);
        self.fine_raw.insert((px, pz), Arc::clone(&arc));
        self.fine_pages_built += 1;
        arc
    }

    fn fine_h(&mut self, gx: i32, gz: i32) -> f64 {
        let px = gx.div_euclid(PAGE_CELLS);
        let pz = gz.div_euclid(PAGE_CELLS);
        let lx = gx.rem_euclid(PAGE_CELLS) as usize;
        let lz = gz.rem_euclid(PAGE_CELLS) as usize;
        let key = (px, pz);
        if self.last_fine_key != Some(key) {
            let page = self.get_fine_page(px, pz);
            self.last_fine_key = Some(key);
            self.last_fine_page = Some(page);
        }
        let page = self.last_fine_page.as_ref().unwrap();
        f64::from(page[lz * (PAGE_CELLS as usize) + lx])
    }

    fn get_fine_smooth_page(&mut self, px: i32, pz: i32) -> Arc<FineSmoothPage> {
        if let Some(p) = self.fine_smooth.get(&(px, pz)) {
            return p;
        }
        let pad = SMOOTH_PAD;
        let side = PAGE_CELLS as usize;
        let big = 2 * PAGE_CELLS as usize;
        let mut raw = vec![0.0_f64; big * big];
        for npz in pz..=(pz + 1) {
            for npx in px..=(px + 1) {
                let page = self.get_fine_page(npx, npz);
                let dst_x = ((npx - px) * PAGE_CELLS) as usize;
                let dst_z = ((npz - pz) * PAGE_CELLS) as usize;
                for lz in 0..side {
                    let dst_row = (dst_z + lz) * big + dst_x;
                    let src_row = lz * side;
                    for lx in 0..side {
                        raw[dst_row + lx] = f64::from(page[src_row + lx]);
                    }
                }
            }
        }
        let b11 = box_blur_2d(&raw, big, big, 11);
        let b14 = box_blur_2d(&raw, big, big, 14);
        let mut routing = vec![0.0_f32; side * side];
        let mut smooth = vec![0.0_f32; side * side];
        let p_u = pad as usize;
        for lz in 0..side {
            for lx in 0..side {
                let src = (lz + p_u) * big + (lx + p_u);
                let dst = lz * side + lx;
                routing[dst] = b11[src] as f32;
                smooth[dst] = b14[src] as f32;
            }
        }
        let arc = Arc::new(FineSmoothPage { routing, smooth });
        self.fine_smooth.insert((px, pz), Arc::clone(&arc));
        arc
    }

    fn fine_routing_smooth(&mut self, gx: i32, gz: i32) -> (f64, f64) {
        let sx = gx - SMOOTH_PAD;
        let sz = gz - SMOOTH_PAD;
        let px = sx.div_euclid(PAGE_CELLS);
        let pz = sz.div_euclid(PAGE_CELLS);
        let lx = sx.rem_euclid(PAGE_CELLS) as usize;
        let lz = sz.rem_euclid(PAGE_CELLS) as usize;
        let key = (px, pz);
        if self.last_fine_smooth_key != Some(key) {
            let page = self.get_fine_smooth_page(px, pz);
            self.last_fine_smooth_key = Some(key);
            self.last_fine_smooth_page = Some(page);
        }
        let page = self.last_fine_smooth_page.as_ref().unwrap();
        let idx = lz * (PAGE_CELLS as usize) + lx;
        (f64::from(page.routing[idx]), f64::from(page.smooth[idx]))
    }

    fn get_coarse_page(&mut self, px: i32, pz: i32) -> Arc<Vec<f32>> {
        if let Some(p) = self.coarse_raw.get(&(px, pz)) {
            return p;
        }
        let data = sample_coarse_page_raw(&self.g, px, pz);
        let arc = Arc::new(data);
        self.coarse_raw.insert((px, pz), Arc::clone(&arc));
        self.coarse_pages_built += 1;
        arc
    }

    fn coarse_h(&mut self, cx: i32, cz: i32) -> f64 {
        let px = cx.div_euclid(COARSE_PAGE_CELLS);
        let pz = cz.div_euclid(COARSE_PAGE_CELLS);
        let lx = cx.rem_euclid(COARSE_PAGE_CELLS) as usize;
        let lz = cz.rem_euclid(COARSE_PAGE_CELLS) as usize;
        let key = (px, pz);
        if self.last_coarse_key != Some(key) {
            let page = self.get_coarse_page(px, pz);
            self.last_coarse_key = Some(key);
            self.last_coarse_page = Some(page);
        }
        let page = self.last_coarse_page.as_ref().unwrap();
        f64::from(page[lz * (COARSE_PAGE_CELLS as usize) + lx])
    }

    fn get_coarse_smooth_page(&mut self, px: i32, pz: i32) -> Arc<CoarseSmoothPage> {
        if let Some(p) = self.coarse_smooth.get(&(px, pz)) {
            return p;
        }
        let pad = COARSE_SMOOTH_PAD;
        let side = COARSE_PAGE_CELLS as usize;
        let big = 2 * COARSE_PAGE_CELLS as usize;
        let mut raw = vec![0.0_f64; big * big];
        for npz in pz..=(pz + 1) {
            for npx in px..=(px + 1) {
                let page = self.get_coarse_page(npx, npz);
                let dst_x = ((npx - px) * COARSE_PAGE_CELLS) as usize;
                let dst_z = ((npz - pz) * COARSE_PAGE_CELLS) as usize;
                for lz in 0..side {
                    let dst_row = (dst_z + lz) * big + dst_x;
                    let src_row = lz * side;
                    for lx in 0..side {
                        raw[dst_row + lx] = f64::from(page[src_row + lx]);
                    }
                }
            }
        }
        let b3 = box_blur_2d(&raw, big, big, 3);
        let b4 = box_blur_2d(&raw, big, big, 4);
        let mut routing = vec![0.0_f32; side * side];
        let mut smooth = vec![0.0_f32; side * side];
        let p_u = pad as usize;
        for lz in 0..side {
            for lx in 0..side {
                let src = (lz + p_u) * big + (lx + p_u);
                let dst = lz * side + lx;
                routing[dst] = b3[src] as f32;
                smooth[dst] = b4[src] as f32;
            }
        }
        let arc = Arc::new(CoarseSmoothPage { routing, smooth });
        self.coarse_smooth.insert((px, pz), Arc::clone(&arc));
        arc
    }

    fn coarse_routing_smooth(&mut self, cx: i32, cz: i32) -> (f64, f64) {
        let sx = cx - COARSE_SMOOTH_PAD;
        let sz = cz - COARSE_SMOOTH_PAD;
        let px = sx.div_euclid(COARSE_PAGE_CELLS);
        let pz = sz.div_euclid(COARSE_PAGE_CELLS);
        let lx = sx.rem_euclid(COARSE_PAGE_CELLS) as usize;
        let lz = sz.rem_euclid(COARSE_PAGE_CELLS) as usize;
        let key = (px, pz);
        if self.last_coarse_smooth_key != Some(key) {
            let page = self.get_coarse_smooth_page(px, pz);
            self.last_coarse_smooth_key = Some(key);
            self.last_coarse_smooth_page = Some(page);
        }
        let page = self.last_coarse_smooth_page.as_ref().unwrap();
        let idx = lz * (COARSE_PAGE_CELLS as usize) + lx;
        (f64::from(page.routing[idx]), f64::from(page.smooth[idx]))
    }

    fn is_ocean_coarse(&mut self, cx: i32, cz: i32) -> bool {
        if let Some(&v) = self.ocean_coarse_cache.get(&(cx, cz)) {
            return v;
        }
        if self.coarse_h(cx, cz) >= SEA_LEVEL {
            if self.ocean_coarse_cache.len() >= OCEAN_CACHE_CAP {
                self.ocean_coarse_cache.clear();
            }
            self.ocean_coarse_cache.insert((cx, cz), false);
            return false;
        }
        let mut q = Vec::with_capacity(32);
        let mut vis = HashSet::with_capacity(32);
        q.push((cx, cz));
        vis.insert((cx, cz));
        let mut head = 0;
        let mut is_ocean = false;
        while head < q.len() {
            if q.len() >= 20 {
                is_ocean = true;
                break;
            }
            let (ux, uz) = q[head];
            head += 1;
            for (dx, dz) in [(-1, 0), (1, 0), (0, -1), (0, 1)] {
                let (nx, nz) = (ux + dx, uz + dz);
                if vis.contains(&(nx, nz)) {
                    continue;
                }
                if let Some(&cached) = self.ocean_coarse_cache.get(&(nx, nz)) {
                    if cached {
                        is_ocean = true;
                        break;
                    }
                    continue;
                }
                if self.coarse_h(nx, nz) < SEA_LEVEL {
                    vis.insert((nx, nz));
                    q.push((nx, nz));
                }
            }
            if is_ocean {
                break;
            }
        }
        if self.ocean_coarse_cache.len() + q.len() >= OCEAN_CACHE_CAP {
            self.ocean_coarse_cache.clear();
        }
        for c in q {
            self.ocean_coarse_cache.insert(c, is_ocean);
        }
        is_ocean
    }

    fn is_ocean_fine(&mut self, gx: i32, gz: i32) -> bool {
        if let Some(&v) = self.ocean_fine_cache.get(&(gx, gz)) {
            return v;
        }
        if self.fine_h(gx, gz) >= SEA_LEVEL {
            if self.ocean_fine_cache.len() >= OCEAN_CACHE_CAP {
                self.ocean_fine_cache.clear();
            }
            self.ocean_fine_cache.insert((gx, gz), false);
            return false;
        }
        let cx = gx.div_euclid(COARSE_MULT);
        let cz = gz.div_euclid(COARSE_MULT);
        let mut is_ocean = false;
        'outer: for dz in -1..=1 {
            for dx in -1..=1 {
                if self.is_ocean_coarse(cx + dx, cz + dz) {
                    is_ocean = true;
                    break 'outer;
                }
            }
        }
        if self.ocean_fine_cache.len() >= OCEAN_CACHE_CAP {
            self.ocean_fine_cache.clear();
        }
        self.ocean_fine_cache.insert((gx, gz), is_ocean);
        is_ocean
    }
}

fn box_blur_2d(src: &[f64], w: usize, h: usize, radius: usize) -> Vec<f64> {
    let mut tmp = vec![0.0_f64; w * h];
    let mut out = vec![0.0_f64; w * h];
    let r = radius as i32;
    for iy in 0..h {
        let row = iy * w;
        let (mut sum, mut cnt) = (0.0_f64, 0usize);
        for dx in 0..=radius.min(w - 1) {
            sum += src[row + dx];
            cnt += 1;
        }
        for ix in 0..w {
            tmp[row + ix] = sum / cnt as f64;
            let rem = ix as i32 - r;
            if rem >= 0 {
                sum -= src[row + rem as usize];
                cnt -= 1;
            }
            let add = ix as i32 + r + 1;
            if add < w as i32 {
                sum += src[row + add as usize];
                cnt += 1;
            }
        }
    }
    for ix in 0..w {
        let (mut sum, mut cnt) = (0.0_f64, 0usize);
        for dy in 0..=radius.min(h - 1) {
            sum += tmp[dy * w + ix];
            cnt += 1;
        }
        for iy in 0..h {
            out[iy * w + ix] = sum / cnt as f64;
            let rem = iy as i32 - r;
            if rem >= 0 {
                sum -= tmp[rem as usize * w + ix];
                cnt -= 1;
            }
            let add = iy as i32 + r + 1;
            if add < h as i32 {
                sum += tmp[add as usize * w + ix];
                cnt += 1;
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Слой 1: Необрезанные макро-русла и полные водосборные деревья.
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct RawReach {
    key: (i64, i64, i64, i64),
    a: (f64, f64),
    b: (f64, f64),
    len: f64,
    discharge: f64,
    guide_pts: Vec<(f64, f64)>,
    guide_q: Vec<f64>,
    guide_half_b: Vec<f64>,
    guide_depth_b: Vec<f64>,
    min_x: f64,
    max_x: f64,
    min_z: f64,
    max_z: f64,
    kind: ReachKind,
    endorheic: bool,
}

#[derive(Clone, Copy, Debug)]
struct BakedCell {
    gx: i32,
    gz: i32,
    level: f32,
    bed: f32,
    kind: SurfaceKind,
    body: WaterBody,
    flow: FlowClass,
    bed_mat: BedMaterial,
    shore_mat: BedMaterial,
}

/// Лучший кандидат клетки русла: ближайшая станция к оси выигрывает.
#[derive(Clone, Copy)]
struct ReachCell {
    d_norm: f64,
    lvl: f64,
    depth: f64,
    flow: FlowClass,
    bed_mat: BedMaterial,
    shore_mat: BedMaterial,
    /// Низкий островок/коса: клетка сухая, верх срезается до этой высоты.
    island_top: Option<f64>,
}

impl ReachCell {
    fn island(d_norm: f64, lvl: f64, top: f64, mat: BedMaterial) -> Self {
        Self {
            d_norm,
            lvl,
            depth: 1.0,
            flow: FlowClass::Calm,
            bed_mat: mat,
            shore_mat: mat,
            island_top: Some(top),
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct WadiCell {
    gx: i32,
    gz: i32,
    bed: f32,
    /// `true` — не сухой вади, а низкий островок/коса внутри русла: режем
    /// верх до `bed`, но не помечаем клетку как DryBasin.
    island: bool,
}

#[derive(Clone, Copy, Debug)]
struct HaloCell {
    gx: i32,
    gz: i32,
    target: f32,
    weight: f32,
}

struct RoutedRiverWorld {
    pts: Vec<(f64, f64)>,
    levels: Vec<f64>,
    levels_pre_estuary: Vec<f64>,
    half_nom: Vec<f64>,
    left_b: Vec<f64>,
    right_b: Vec<f64>,
    discharge: f64,
}

/// Станция русла в мировых блоках для 1-блочной оценки кромки, дна,
/// берега и маски `calm` (чистая функция от (x,z), бесшовно между тайлами).
#[derive(Clone, Copy, Debug)]
pub struct RiverStation {
    pub px: f64,
    pub pz: f64,
    pub sx: f64,
    pub sz: f64,
    pub nx: f64,
    pub nz: f64,
    pub level: f64,
    pub half_l: f64,
    pub half_r: f64,
    pub depth: f64,
    pub flow: FlowClass,
    pub dry_climate: bool,
    pub curv: f64,
    pub bend_active: bool,
    pub fp_w: f64,
    pub wall_slope: f64,
    pub reach_blocks: f64,
    pub guard_step: bool,
}

struct BakedChain {
    min_gx: i32,
    max_gx: i32,
    min_gz: i32,
    max_gz: i32,
    water_cells: Vec<BakedCell>,
    water_map: HashMap<(i32, i32), usize>,
    halo_cells: Vec<HaloCell>,
    river_next: HashMap<(i32, i32), (i32, i32)>,
    lake_centers: Vec<(f64, f64)>,
    oxbow_centers: Vec<(f64, f64)>,
    wadi_cells: Vec<WadiCell>,
    river_lakes_count: usize,
    narrowed_stations: usize,
    total_stations: usize,
    river_stations: Vec<RiverStation>,
}

impl BakedChain {
    fn empty() -> Self {
        Self {
            min_gx: i32::MAX,
            max_gx: i32::MIN,
            min_gz: i32::MAX,
            max_gz: i32::MIN,
            water_cells: Vec::new(),
            water_map: HashMap::new(),
            halo_cells: Vec::new(),
            river_next: HashMap::new(),
            lake_centers: Vec::new(),
            oxbow_centers: Vec::new(),
            wadi_cells: Vec::new(),
            river_lakes_count: 0,
            narrowed_stations: 0,
            total_stations: 0,
            river_stations: Vec::new(),
        }
    }
}

fn extract_plate_chains(g: &Generator, plate: &Plate) -> Vec<RawReach> {
    let l = g.params().block.l_blocks;
    let shift = g.spawn_shift();
    let t_net = Instant::now();
    let Ok(net) = g.drainage_network(plate) else {
        return Vec::new();
    };
    add_ns(&T_PLATE_NET, t_net);
    let t_ext = Instant::now();
    let channels = net.channels();
    let to_world = |p: Vec2| ((p.x - shift.x) * l, (p.z - shift.z) * l);
    let mut extracted: Vec<RawReach> = Vec::new();
    let mut seen: HashSet<(i64, i64, i64, i64)> = HashSet::new();
    for ri in 0..channels.reaches().len() {
        let reach = &channels.reaches()[ri];
        if !matches!(reach.kind, ReachKind::Channel | ReachKind::Wadi) {
            continue;
        }
        let segs = channels.reach_segments(ri);
        if segs.is_empty() {
            continue;
        }
        let (ax, az) = to_world(segs[0].a.point);
        let (bx, bz) = to_world(segs[segs.len() - 1].b.point);
        let mut guide_pts: Vec<(f64, f64)> = Vec::new();
        let mut guide_q: Vec<f64> = Vec::new();
        let mut guide_half_b: Vec<f64> = Vec::new();
        let mut guide_depth_b: Vec<f64> = Vec::new();
        let mut total_len = 0.0_f64;
        for seg in segs {
            let (sax, saz) = to_world(seg.a.point);
            let (sbx, sbz) = to_world(seg.b.point);
            total_len += ((sbx - sax).powi(2) + (sbz - saz).powi(2)).sqrt();
            let q0 = seg.a.discharge_mm_l2;
            let q1 = seg.b.discharge_mm_l2;
            let h0 = 0.5 * seg.a.core_l * l;
            let h1 = 0.5 * seg.b.core_l * l;
            let d0 = seg.a.depth_blocks;
            let d1 = seg.b.depth_blocks;
            if guide_pts.is_empty() {
                guide_pts.push((sax, saz));
                guide_q.push(q0);
                guide_half_b.push(h0);
                guide_depth_b.push(d0);
            }
            guide_pts.push((sbx, sbz));
            guide_q.push(q1);
            guide_half_b.push(h1);
            guide_depth_b.push(d1);
        }
        let len = total_len;
        if len < 6.0 {
            continue;
        }
        let key = (
            (ax * 2.0).round() as i64,
            (az * 2.0).round() as i64,
            (bx * 2.0).round() as i64,
            (bz * 2.0).round() as i64,
        );
        if !seen.insert(key) {
            continue;
        }
        let q_val = segs[0]
            .a
            .discharge_mm_l2
            .max(segs[segs.len() - 1].b.discharge_mm_l2);
        if guide_pts.len() < 2 {
            guide_pts = vec![(ax, az), (bx, bz)];
            guide_q = vec![
                segs[0].a.discharge_mm_l2,
                segs[segs.len() - 1].b.discharge_mm_l2,
            ];
            guide_half_b = vec![
                0.5 * segs[0].a.core_l * l,
                0.5 * segs[segs.len() - 1].b.core_l * l,
            ];
            guide_depth_b = vec![segs[0].a.depth_blocks, segs[segs.len() - 1].b.depth_blocks];
        }
        let (mut min_x, mut max_x, mut min_z, mut max_z) = (
            f64::INFINITY,
            f64::NEG_INFINITY,
            f64::INFINITY,
            f64::NEG_INFINITY,
        );
        for &(px, pz) in &guide_pts {
            min_x = min_x.min(px);
            max_x = max_x.max(px);
            min_z = min_z.min(pz);
            max_z = max_z.max(pz);
        }
        extracted.push(RawReach {
            key,
            a: (ax, az),
            b: (bx, bz),
            len,
            discharge: q_val,
            guide_pts,
            guide_q,
            guide_half_b,
            guide_depth_b,
            min_x,
            max_x,
            min_z,
            max_z,
            kind: reach.kind,
            endorheic: reach.end == ReachEnd::Endorheic,
        });
    }
    add_ns(&T_PLATE_EXTRACT, t_ext);
    chain_raw_reaches(extracted)
}

struct PlateWatershed {
    chains: Vec<RawReach>,
    built: Vec<Option<Arc<BakedChain>>>,
}

struct WatershedStore {
    plates: HashMap<u64, PlateWatershed>,
    order: VecDeque<u64>,
}

const PLATE_CACHE_CAP: usize = 64;

fn chain_route_overlap(cj: &RawReach, ci: &RawReach) -> bool {
    cj.max_x + 2.0 * ROUTE_MARGIN >= ci.min_x
        && ci.max_x + 2.0 * ROUTE_MARGIN >= cj.min_x
        && cj.max_z + 2.0 * ROUTE_MARGIN >= ci.min_z
        && ci.max_z + 2.0 * ROUTE_MARGIN >= cj.min_z
}

fn chain_lake_overlap(cj: &RawReach, ci: &RawReach) -> bool {
    if cj.discharge < 150.0 || cj.len < 160.0 || ci.discharge < 150.0 || ci.len < 160.0 {
        return false;
    }
    cj.max_x + LAKE_DEP_MARGIN >= ci.min_x
        && ci.max_x + LAKE_DEP_MARGIN >= cj.min_x
        && cj.max_z + LAKE_DEP_MARGIN >= ci.min_z
        && ci.max_z + LAKE_DEP_MARGIN >= cj.min_z
}

impl WatershedStore {
    fn new() -> Self {
        Self {
            plates: HashMap::new(),
            order: VecDeque::new(),
        }
    }

    fn touch_plate(&mut self, id: u64) {
        if let Some(pos) = self.order.iter().position(|&p| p == id) {
            self.order.remove(pos);
        }
        self.order.push_back(id);
    }

    fn insert_plate(&mut self, id: u64, pw: PlateWatershed, protected: &[u64]) {
        self.plates.insert(id, pw);
        self.touch_plate(id);
        while self.plates.len() > PLATE_CACHE_CAP {
            let Some(pos) = self.order.iter().position(|p| !protected.contains(p)) else {
                break;
            };
            if let Some(evict) = self.order.remove(pos) {
                self.plates.remove(&evict);
            }
        }
    }

    fn ensure_plate(&mut self, g: &Generator, plate: &Plate, protected: &[u64]) {
        if self.plates.contains_key(&plate.id) {
            self.touch_plate(plate.id);
            return;
        }
        let t_p = Instant::now();
        N_PLATES.fetch_add(1, AtomicOrdering::Relaxed);
        let chains = extract_plate_chains(g, plate);
        N_CHAINS.fetch_add(chains.len() as u64, AtomicOrdering::Relaxed);
        let built = vec![None; chains.len()];
        add_ns(&T_PLATES, t_p);
        self.insert_plate(plate.id, PlateWatershed { chains, built }, protected);
    }

    fn watersheds_for_box(
        &mut self,
        seed: i64,
        hs: &mut HeightStore,
        xmin: f64,
        zmin: f64,
        xmax: f64,
        zmax: f64,
    ) -> Vec<Arc<BakedChain>> {
        let t_ws = Instant::now();
        let g = Arc::clone(&hs.g);
        let l = g.params().block.l_blocks;
        let cxw = 0.5 * (xmin + xmax);
        let czw = 0.5 * (zmin + zmax);
        let half_diag = 0.5 * ((xmax - xmin).powi(2) + (zmax - zmin).powi(2)).sqrt();
        let radius_blocks = half_diag + QUERY_MARGIN;
        let radius_l = radius_blocks / l + max_query_radius_l(g.params()) + 1.0;
        let center_l = g.macro_point(cxw, czw);
        let mut plates = plates_near(center_l, radius_l, g.seed(), g.params());
        plates.sort_by_key(|p| p.id);
        let plate_ids: Vec<u64> = plates.iter().map(|p| p.id).collect();
        let missing: Vec<usize> = plates
            .iter()
            .enumerate()
            .filter(|(_, p)| !self.plates.contains_key(&p.id))
            .map(|(i, _)| i)
            .collect();
        if missing.len() <= 1 {
            for i in missing {
                let plate = &plates[i];
                self.ensure_plate(g.as_ref(), plate, &plate_ids);
            }
        } else {
            let threads = std::thread::available_parallelism()
                .map(|v| v.get())
                .unwrap_or(4)
                .min(8)
                .min(missing.len());
            let extracted: Vec<(u64, Vec<RawReach>)> = std::thread::scope(|scope| {
                let mut handles = Vec::with_capacity(threads);
                for chunk_idx in 0..threads {
                    let missing_ref = &missing;
                    let plates_ref = &plates;
                    let g_local = Arc::clone(&g);
                    handles.push(scope.spawn(move || {
                        let mut local = Vec::new();
                        let mut k = chunk_idx;
                        while k < missing_ref.len() {
                            let plate = &plates_ref[missing_ref[k]];
                            let t_p = Instant::now();
                            N_PLATES.fetch_add(1, AtomicOrdering::Relaxed);
                            let chains = extract_plate_chains(g_local.as_ref(), plate);
                            N_CHAINS.fetch_add(chains.len() as u64, AtomicOrdering::Relaxed);
                            add_ns(&T_PLATES, t_p);
                            local.push((plate.id, chains));
                            k += threads;
                        }
                        local
                    }));
                }
                handles
                    .into_iter()
                    .flat_map(|h| h.join().expect("plate worker"))
                    .collect()
            });
            for (id, chains) in extracted {
                let built = vec![None; chains.len()];
                self.insert_plate(id, PlateWatershed { chains, built }, &plate_ids);
            }
        }
        for &id in &plate_ids {
            self.touch_plate(id);
        }

        let mut out: Vec<Arc<BakedChain>> = Vec::new();
        for plate in &plates {
            let Some(pw) = self.plates.get_mut(&plate.id) else {
                continue;
            };
            let n_chains = pw.chains.len();
            let mut in_needed = vec![false; n_chains];
            let mut needed: Vec<usize> = Vec::new();
            for (i, ch) in pw.chains.iter().enumerate() {
                if ch.max_x + QUERY_MARGIN >= xmin
                    && ch.min_x - QUERY_MARGIN <= xmax
                    && ch.max_z + QUERY_MARGIN >= zmin
                    && ch.min_z - QUERY_MARGIN <= zmax
                {
                    in_needed[i] = true;
                    needed.push(i);
                }
            }
            if needed.is_empty() {
                continue;
            }
            loop {
                let mut changed = false;
                let snapshot = needed.clone();
                for &i in &snapshot {
                    let ci = &pw.chains[i];
                    for (j, flag) in in_needed.iter_mut().enumerate().take(i) {
                        if *flag {
                            continue;
                        }
                        let cj = &pw.chains[j];
                        if chain_route_overlap(cj, ci) || chain_lake_overlap(cj, ci) {
                            *flag = true;
                            needed.push(j);
                            changed = true;
                        }
                    }
                }
                if !changed {
                    break;
                }
            }
            needed.sort_unstable();
            for idx in needed {
                if pw.built[idx].is_some() {
                    continue;
                }
                let chain = pw.chains[idx].clone();
                let mut water_check: HashMap<(i32, i32), BakedCell> = HashMap::new();
                let mut existing_fine: HashSet<(i32, i32)> = HashSet::new();
                let mut existing_coarse: HashSet<(i32, i32)> = HashSet::new();
                let mut river_next: HashMap<(i32, i32), (i32, i32)> = HashMap::new();
                let mut existing_lake_centers: Vec<(f64, f64)> = Vec::new();
                let mut existing_oxbow_centers: Vec<(f64, f64)> = Vec::new();
                for j in 0..idx {
                    let Some(bc) = pw.built[j].as_ref() else {
                        continue;
                    };
                    let cj = &pw.chains[j];
                    let route_hit = chain_route_overlap(cj, &chain);
                    let lake_hit = chain_lake_overlap(cj, &chain);
                    if !route_hit && !lake_hit {
                        continue;
                    }
                    for (&k, &vi) in &bc.water_map {
                        water_check.insert(k, bc.water_cells[vi]);
                    }
                    if route_hit {
                        for (&k, &v) in &bc.river_next {
                            river_next.entry(k).or_insert(v);
                        }
                    }
                    existing_lake_centers.extend_from_slice(&bc.lake_centers);
                    existing_oxbow_centers.extend_from_slice(&bc.oxbow_centers);
                }
                for &(gx, gz) in water_check.keys() {
                    existing_fine.insert((gx, gz));
                    existing_coarse
                        .insert((gx.div_euclid(COARSE_MULT), gz.div_euclid(COARSE_MULT)));
                }
                let bc = build_chain(
                    seed,
                    hs,
                    &chain,
                    &existing_coarse,
                    &existing_fine,
                    &river_next,
                    &water_check,
                    &existing_lake_centers,
                    &existing_oxbow_centers,
                );
                pw.built[idx] = Some(Arc::new(bc));
            }
            for idx in 0..pw.chains.len() {
                if let Some(bc) = pw.built[idx].as_ref() {
                    if bc.min_gx > bc.max_gx || bc.min_gz > bc.max_gz {
                        continue;
                    }
                    if (bc.max_gx as f64) * CELL_BLOCKS_F >= xmin
                        && (bc.min_gx as f64) * CELL_BLOCKS_F <= xmax
                        && (bc.max_gz as f64) * CELL_BLOCKS_F >= zmin
                        && (bc.min_gz as f64) * CELL_BLOCKS_F <= zmax
                    {
                        out.push(Arc::clone(bc));
                    }
                }
            }
        }
        add_ns(&T_WATERSHEDS, t_ws);
        out
    }
}

fn chain_raw_reaches(mut reaches: Vec<RawReach>) -> Vec<RawReach> {
    reaches.sort_by(|p, q| {
        q.discharge
            .total_cmp(&p.discharge)
            .then(q.len.total_cmp(&p.len))
            .then(p.key.cmp(&q.key))
    });
    let n = reaches.len();
    if n <= 1 {
        return reaches;
    }
    let mut next_of: Vec<Option<usize>> = vec![None; n];
    let mut prev_of: Vec<Option<usize>> = vec![None; n];
    for j in 0..n {
        let mut best_i: Option<usize> = None;
        let mut best_q = -1.0_f64;
        for i in 0..n {
            if i == j || next_of[i].is_some() {
                continue;
            }
            let d2 = (reaches[i].b.0 - reaches[j].a.0).powi(2)
                + (reaches[i].b.1 - reaches[j].a.1).powi(2);
            if d2 <= 14.0 * 14.0 && reaches[i].discharge > best_q {
                best_q = reaches[i].discharge;
                best_i = Some(i);
            }
        }
        if let Some(i) = best_i {
            let mut cur = Some(j);
            let mut cycle = false;
            while let Some(c) = cur {
                if c == i {
                    cycle = true;
                    break;
                }
                cur = next_of[c];
            }
            if !cycle {
                next_of[i] = Some(j);
                prev_of[j] = Some(i);
            }
        }
    }
    let mut used = vec![false; n];
    let mut out = Vec::new();
    for start in 0..n {
        if prev_of[start].is_some() || used[start] {
            continue;
        }
        let (mut pts, mut qs, mut halfs, mut depths) =
            (Vec::new(), Vec::new(), Vec::new(), Vec::new());
        let (mut total_len, mut max_q) = (0.0_f64, 0.0_f64);
        let a = reaches[start].a;
        let mut b = reaches[start].b;
        let mut chain_kind = reaches[start].kind;
        let mut chain_endorheic = reaches[start].endorheic;
        let (mut min_x, mut max_x, mut min_z, mut max_z) = (
            f64::INFINITY,
            f64::NEG_INFINITY,
            f64::INFINITY,
            f64::NEG_INFINITY,
        );
        let mut cur = Some(start);
        while let Some(idx) = cur {
            if used[idx] {
                break;
            }
            used[idx] = true;
            let r = &reaches[idx];
            b = r.b;
            chain_kind = r.kind;
            chain_endorheic = r.endorheic;
            total_len += r.len;
            max_q = max_q.max(r.discharge);
            let skip = usize::from(!pts.is_empty());
            for k in skip..r.guide_pts.len() {
                let p = r.guide_pts[k];
                pts.push(p);
                qs.push(r.guide_q[k]);
                halfs.push(r.guide_half_b[k]);
                depths.push(r.guide_depth_b[k]);
                min_x = min_x.min(p.0);
                max_x = max_x.max(p.0);
                min_z = min_z.min(p.1);
                max_z = max_z.max(p.1);
            }
            cur = next_of[idx];
        }
        if pts.len() >= 2 {
            let (mut rh, mut rd) = (0.75_f64, 1.0_f64);
            for k in 0..halfs.len() {
                rh = rh.max(halfs[k].clamp(0.75, 18.0));
                rd = rd.max(depths[k].clamp(1.0, 5.5));
                halfs[k] = rh;
                depths[k] = rd;
            }
            let key = (
                (a.0 * 2.0).round() as i64,
                (a.1 * 2.0).round() as i64,
                (b.0 * 2.0).round() as i64,
                (b.1 * 2.0).round() as i64,
            );
            out.push(RawReach {
                key,
                a,
                b,
                len: total_len,
                discharge: max_q,
                guide_pts: pts,
                guide_q: qs,
                guide_half_b: halfs,
                guide_depth_b: depths,
                min_x,
                max_x,
                min_z,
                max_z,
                kind: chain_kind,
                endorheic: chain_endorheic,
            });
        }
    }
    out.sort_by(|p, q| {
        q.discharge
            .total_cmp(&p.discharge)
            .then(q.len.total_cmp(&p.len))
            .then(p.key.cmp(&q.key))
    });
    out
}

fn dist2_point_segment(px: f64, pz: f64, ax: f64, az: f64, bx: f64, bz: f64) -> (f64, f64) {
    let (dx, dz) = (bx - ax, bz - az);
    let len2 = dx * dx + dz * dz;
    let t = if len2 <= 1e-18 {
        0.0
    } else {
        (((px - ax) * dx + (pz - az) * dz) / len2).clamp(0.0, 1.0)
    };
    let (qx, qz) = (ax + dx * t, az + dz * t);
    ((px - qx) * (px - qx) + (pz - qz) * (pz - qz), t)
}

fn nearest_guide_info(reach: &RawReach, wx: f64, wz: f64) -> (f64, f64) {
    let mut best_d2 = f64::INFINITY;
    let mut best_half = 1.5_f64;
    for i in 0..(reach.guide_pts.len() - 1) {
        let (a, b) = (reach.guide_pts[i], reach.guide_pts[i + 1]);
        let (d2, t) = dist2_point_segment(wx, wz, a.0, a.1, b.0, b.1);
        if d2 < best_d2 {
            best_d2 = d2;
            best_half =
                reach.guide_half_b[i] + (reach.guide_half_b[i + 1] - reach.guide_half_b[i]) * t;
        }
    }
    (best_d2.sqrt(), best_half)
}

fn sample_guide_profile_by_progress(reach: &RawReach, u: f64) -> (f64, f64, f64) {
    let n = reach.guide_pts.len();
    if n == 0 {
        return (reach.discharge, 2.0, 2.0);
    }
    if n == 1 {
        return (
            reach.guide_q[0],
            reach.guide_half_b[0],
            reach.guide_depth_b[0],
        );
    }
    let mut cum = Vec::with_capacity(n);
    cum.push(0.0_f64);
    for i in 1..n {
        let dx = reach.guide_pts[i].0 - reach.guide_pts[i - 1].0;
        let dz = reach.guide_pts[i].1 - reach.guide_pts[i - 1].1;
        cum.push(cum[i - 1] + (dx * dx + dz * dz).sqrt());
    }
    let total = cum[n - 1];
    if total <= 1e-6 {
        return (
            reach.guide_q[n - 1],
            reach.guide_half_b[n - 1],
            reach.guide_depth_b[n - 1],
        );
    }
    let target = u.clamp(0.0, 1.0) * total;
    for i in 0..(n - 1) {
        if target <= cum[i + 1] || i == n - 2 {
            let seg = (cum[i + 1] - cum[i]).max(1e-6);
            let t = ((target - cum[i]) / seg).clamp(0.0, 1.0);
            return (
                reach.guide_q[i] + (reach.guide_q[i + 1] - reach.guide_q[i]) * t,
                reach.guide_half_b[i] + (reach.guide_half_b[i + 1] - reach.guide_half_b[i]) * t,
                reach.guide_depth_b[i] + (reach.guide_depth_b[i + 1] - reach.guide_depth_b[i]) * t,
            );
        }
    }
    (
        reach.guide_q[n - 1],
        reach.guide_half_b[n - 1],
        reach.guide_depth_b[n - 1],
    )
}

// ---------------------------------------------------------------------------
// Слой 2: Двухэтапный поиск пути с учётом ширины реки (8б -> 2б) в мировых координатах.
// ---------------------------------------------------------------------------

const DIRS8: [(i32, i32, f64); 8] = [
    (-1, 0, 1.0),
    (1, 0, 1.0),
    (0, -1, 1.0),
    (0, 1, 1.0),
    (-1, -1, std::f64::consts::SQRT_2),
    (1, -1, std::f64::consts::SQRT_2),
    (-1, 1, std::f64::consts::SQRT_2),
    (1, 1, std::f64::consts::SQRT_2),
];

fn route_coarse_stage(
    seed: i64,
    hs: &mut HeightStore,
    reach: &RawReach,
    existing_coarse: &HashSet<(i32, i32)>,
) -> Option<Vec<(i32, i32)>> {
    let scx = (reach.a.0 / COARSE_BLOCKS_F).round() as i32;
    let scz = (reach.a.1 / COARSE_BLOCKS_F).round() as i32;
    let gcx = (reach.b.0 / COARSE_BLOCKS_F).round() as i32;
    let gcz = (reach.b.1 / COARSE_BLOCKS_F).round() as i32;
    if scx == gcx && scz == gcz {
        return Some(vec![(scx, scz)]);
    }

    let corr_blocks = 130.0_f64;
    let pad_c = (corr_blocks / COARSE_BLOCKS_F).ceil() as i32 + 2;
    let min_cx = (reach.min_x / COARSE_BLOCKS_F).floor() as i32 - pad_c;
    let max_cx = (reach.max_x / COARSE_BLOCKS_F).ceil() as i32 + pad_c;
    let min_cz = (reach.min_z / COARSE_BLOCKS_F).floor() as i32 - pad_c;
    let max_cz = (reach.max_z / COARSE_BLOCKS_F).ceil() as i32 + pad_c;

    let mut active_cells: Vec<(i32, i32, f64, f64)> = Vec::new();
    for cz in min_cz..=max_cz {
        let wz = f64::from(cz) * COARSE_BLOCKS_F;
        for cx in min_cx..=max_cx {
            let wx = f64::from(cx) * COARSE_BLOCKS_F;
            let (dist_g, w_est) = nearest_guide_info(reach, wx, wz);
            if dist_g > corr_blocks && !((cx == scx && cz == scz) || (cx == gcx && cz == gcz)) {
                continue;
            }
            active_cells.push((cx, cz, w_est, dist_g));
        }
    }

    let t_pref0 = Instant::now();
    hs.prefetch_coarse_pages_for_cells_per_cell_expand(active_cells.iter().map(
        |&(cx, cz, w_est, _)| {
            let expand = if w_est > 3.5 {
                (w_est / COARSE_BLOCKS_F).clamp(1.0, 3.0).ceil() as i32
            } else {
                0
            };
            (cx, cz, expand)
        },
    ));
    add_ns(&T_WS_COARSE_PREFETCH, t_pref0);

    let mut cell_to_id: HashMap<(i32, i32), u32> = HashMap::with_capacity(active_cells.len());
    let mut coords: Vec<(i32, i32)> = Vec::with_capacity(active_cells.len());
    let mut r_heights: Vec<f64> = Vec::with_capacity(active_cells.len());
    let mut s_heights: Vec<f64> = Vec::with_capacity(active_cells.len());
    let mut w_ests: Vec<f64> = Vec::with_capacity(active_cells.len());
    let mut g_dists: Vec<f64> = Vec::with_capacity(active_cells.len());
    let mut is_goal: Vec<bool> = Vec::with_capacity(active_cells.len());

    for &(cx, cz, w_est, dist_g) in &active_cells {
        let id = coords.len() as u32;
        cell_to_id.insert((cx, cz), id);
        coords.push((cx, cz));
        let (rh, sh) = hs.coarse_routing_smooth(cx, cz);
        r_heights.push(rh);
        s_heights.push(sh);
        w_ests.push(w_est);
        g_dists.push(dist_g);
        let d2_start = (cx - scx) * (cx - scx) + (cz - scz) * (cz - scz);
        let river_hit = d2_start >= 16 && existing_coarse.contains(&(cx, cz));
        let ocean_hit = d2_start >= 16 && hs.is_ocean_coarse(cx, cz);
        is_goal.push(river_hit || ocean_hit);
    }

    let goal_count = is_goal.iter().filter(|&&b| b).count();
    let start_id = *cell_to_id.get(&(scx, scz))? as usize;
    if (goal_count == 0 || reach.endorheic)
        && let Some(&gf) = cell_to_id.get(&(gcx, gcz))
    {
        is_goal[gf as usize] = true;
    }

    let n = coords.len();
    let h_start = r_heights[start_id].max(SEA_LEVEL);
    let mut gscore = vec![f64::INFINITY; n];
    let mut came = vec![-2_i32; n];
    let mut closed = vec![0_u8; n];
    let mut heap: BinaryHeap<(Reverse<u64>, u32)> = BinaryHeap::new();
    gscore[start_id] = 0.0;
    came[start_id] = -1;
    heap.push((Reverse(0.0_f64.to_bits()), start_id as u32));

    let mut reached: Option<usize> = None;
    let mut best_fb = start_id;
    let mut best_fb_d = f64::INFINITY;

    while let Some((_, u_u32)) = heap.pop() {
        let u = u_u32 as usize;
        if closed[u] != 0 {
            continue;
        }
        closed[u] = 1;
        if is_goal[u] && u != start_id {
            reached = Some(u);
            break;
        }
        let (ux, uz) = coords[u];
        let d_to_b = (((ux - gcx) * (ux - gcx) + (uz - gcz) * (uz - gcz)) as f64).sqrt();
        if d_to_b < best_fb_d {
            best_fb_d = d_to_b;
            best_fb = u;
        }
        let hu = r_heights[u];
        let gu = gscore[u];

        for &(dx, dz, step) in &DIRS8 {
            let (vx, vz) = (ux + dx, uz + dz);
            let Some(&v_u32) = cell_to_id.get(&(vx, vz)) else {
                continue;
            };
            let v = v_u32 as usize;
            if closed[v] != 0 {
                continue;
            }
            let hv = r_heights[v];
            let climb = (hv - hu).max(0.0);
            let over_src = (hv - h_start).max(0.0);
            let rel = hv - s_heights[v];
            let ridge = rel.max(0.0);
            let valley_discount = (-rel).clamp(0.0, 4.0) * 0.16;
            let flatness = (1.0 - (hv - s_heights[v]).abs() / 2.5).clamp(0.0, 1.0);
            let meander = (0.35 + 0.85 * flatness)
                * meander_field(
                    seed,
                    f64::from(vx) * COARSE_BLOCKS_F,
                    f64::from(vz) * COARSE_BLOCKS_F,
                );
            let base = (1.0 - valley_discount).max(MIN_STEP_COST);

            let w_est = w_ests[v];
            let mut width_cost = 0.0_f64;
            if w_est > 3.5 {
                let norm_x = -(dz as f64) / step;
                let norm_z = (dx as f64) / step;
                let off_c = (w_est / COARSE_BLOCKS_F).clamp(1.0, 3.0);
                let lx = (vx as f64 + norm_x * off_c).round() as i32;
                let lz = (vz as f64 + norm_z * off_c).round() as i32;
                let rx = (vx as f64 - norm_x * off_c).round() as i32;
                let rz = (vz as f64 - norm_z * off_c).round() as i32;
                let hl = cell_to_id
                    .get(&(lx, lz))
                    .map(|&id| r_heights[id as usize])
                    .unwrap_or_else(|| hs.coarse_routing_smooth(lx, lz).0);
                let hr = cell_to_id
                    .get(&(rx, rz))
                    .map(|&id| r_heights[id as usize])
                    .unwrap_or_else(|| hs.coarse_routing_smooth(rx, rz).0);
                let allow = 2.5 + 0.12 * w_est;
                let lw = (hl - (hv + allow)).max(0.0);
                let rw = (hr - (hv + allow)).max(0.0);
                let pinch = lw.min(rw);
                let side_clash = lw + rw;
                let perch = (hv - hl.min(hr) - 2.0).max(0.0);
                let scale = ((w_est - 3.5) / 10.0).clamp(0.15, 1.35);
                width_cost = scale
                    * (WIDTH_PINCH_PENALTY * pinch
                        + WIDTH_SIDE_PENALTY * side_clash
                        + PERCH_PENALTY * perch);
            }

            let cost = step
                * (base
                    + meander
                    + width_cost
                    + GUIDE_PULL * g_dists[v]
                    + UP_PENALTY * climb
                    + RIDGE_PENALTY * ridge
                    + OVER_SOURCE_PENALTY * over_src
                    + OVER_SOURCE_QUAD * over_src * over_src.min(25.0));
            let ng = gu + cost;
            if ng < gscore[v] {
                gscore[v] = ng;
                came[v] = u as i32;
                heap.push((Reverse(ng.to_bits()), v as u32));
            }
        }
    }

    let hit = reached.unwrap_or(best_fb);
    if hit == start_id && reached.is_none() {
        return None;
    }
    let mut path = Vec::new();
    let mut cur = hit as i32;
    while cur >= 0 {
        path.push(coords[cur as usize]);
        cur = came[cur as usize];
    }
    path.reverse();
    Some(path)
}

fn route_fine_stage(
    seed: i64,
    hs: &mut HeightStore,
    reach: &RawReach,
    coarse_path: &[(i32, i32)],
    existing_fine: &HashSet<(i32, i32)>,
) -> Option<Vec<(i32, i32)>> {
    let sgx = (reach.a.0 / CELL_BLOCKS_F).round() as i32;
    let sgz = (reach.a.1 / CELL_BLOCKS_F).round() as i32;

    let mut active_set: HashSet<(i32, i32)> = HashSet::new();
    let sleeve_r_cells: i32 = 12;
    for &(cx, cz) in coarse_path {
        let (bgx, bgz) = (cx * COARSE_MULT, cz * COARSE_MULT);
        for dz in -sleeve_r_cells..=sleeve_r_cells {
            for dx in -sleeve_r_cells..=sleeve_r_cells {
                if dx * dx + dz * dz <= sleeve_r_cells * sleeve_r_cells {
                    active_set.insert((bgx + dx, bgz + dz));
                }
            }
        }
    }
    let last_c = *coarse_path.last()?;
    let (egx, egz) = (last_c.0 * COARSE_MULT, last_c.1 * COARSE_MULT);
    for (bx, bz) in [(sgx, sgz), (egx, egz)] {
        for dz in -4..=4 {
            for dx in -4..=4 {
                active_set.insert((bx + dx, bz + dz));
            }
        }
    }

    let t_pref1 = Instant::now();
    let dbg_before = hs.fine_pages_built;
    N_RF_CALLS.fetch_add(1, AtomicOrdering::Relaxed);
    hs.prefetch_fine_pages_for_cells_per_cell_expand(active_set.iter().map(|&(gx, gz)| {
        let (_, w_est) = nearest_guide_info(
            reach,
            f64::from(gx) * CELL_BLOCKS_F,
            f64::from(gz) * CELL_BLOCKS_F,
        );
        let expand = if w_est > 3.5 {
            ((w_est / CELL_BLOCKS_F).clamp(2.0, 9.0)).ceil() as i32 + 1
        } else {
            0
        };
        (gx, gz, expand)
    }));
    N_RF_PAGES.fetch_add(
        (hs.fine_pages_built - dbg_before) as u64,
        AtomicOrdering::Relaxed,
    );
    add_ns(&T_WS_FINE_PREFETCH, t_pref1);

    let mut coords: Vec<(i32, i32)> = active_set.into_iter().collect();
    coords.sort_unstable();
    let n = coords.len();
    let mut cell_to_id: HashMap<(i32, i32), u32> = HashMap::with_capacity(n);
    let mut r_heights = Vec::with_capacity(n);
    let mut s_heights = Vec::with_capacity(n);
    let mut w_ests = Vec::with_capacity(n);
    let mut is_goal = vec![false; n];

    for (i, &(gx, gz)) in coords.iter().enumerate() {
        cell_to_id.insert((gx, gz), i as u32);
        let (rh, sh) = hs.fine_routing_smooth(gx, gz);
        r_heights.push(rh);
        s_heights.push(sh);
        let (_, w_est) = nearest_guide_info(
            reach,
            f64::from(gx) * CELL_BLOCKS_F,
            f64::from(gz) * CELL_BLOCKS_F,
        );
        w_ests.push(w_est);
        let d2_start = (gx - sgx) * (gx - sgx) + (gz - sgz) * (gz - sgz);
        if d2_start >= 36
            && (existing_fine.contains(&(gx, gz))
                || (hs.fine_h(gx, gz) < SEA_LEVEL && hs.is_ocean_fine(gx, gz)))
        {
            is_goal[i] = true;
        }
    }

    let goal_count = is_goal.iter().filter(|&&b| b).count();
    let start_id = *cell_to_id.get(&(sgx, sgz))? as usize;
    if goal_count == 0
        && let Some(&end_id) = cell_to_id.get(&(egx, egz))
    {
        is_goal[end_id as usize] = true;
    }

    let h_start = r_heights[start_id].max(SEA_LEVEL);
    let mut gscore = vec![f64::INFINITY; n];
    let mut came = vec![-2_i32; n];
    let mut closed = vec![0_u8; n];
    let mut heap: BinaryHeap<(Reverse<u64>, u32)> = BinaryHeap::new();
    gscore[start_id] = 0.0;
    came[start_id] = -1;
    heap.push((Reverse(0.0_f64.to_bits()), start_id as u32));

    let mut reached: Option<usize> = None;
    let mut best_fb = start_id;
    let mut best_fb_d = f64::INFINITY;

    while let Some((_, u_u32)) = heap.pop() {
        let u = u_u32 as usize;
        if closed[u] != 0 {
            continue;
        }
        closed[u] = 1;
        if is_goal[u] && u != start_id {
            reached = Some(u);
            break;
        }
        let (ux, uz) = coords[u];
        let d_end = (((ux - egx) * (ux - egx) + (uz - egz) * (uz - egz)) as f64).sqrt();
        if d_end < best_fb_d {
            best_fb_d = d_end;
            best_fb = u;
        }
        let hu = r_heights[u];
        let gu = gscore[u];

        for &(dx, dz, step) in &DIRS8 {
            let (vx, vz) = (ux + dx, uz + dz);
            let Some(&v_u32) = cell_to_id.get(&(vx, vz)) else {
                continue;
            };
            let v = v_u32 as usize;
            if closed[v] != 0 {
                continue;
            }
            let hv = r_heights[v];
            let climb = (hv - hu).max(0.0);
            let over_src = (hv - h_start).max(0.0);
            let rel = hv - s_heights[v];
            let ridge = rel.max(0.0);
            let valley_discount = (-rel).clamp(0.0, 4.0) * 0.16;
            let flatness = (1.0 - (hv - s_heights[v]).abs() / 2.5).clamp(0.0, 1.0);
            let meander = (0.35 + 0.85 * flatness)
                * meander_field(
                    seed,
                    f64::from(vx) * CELL_BLOCKS_F,
                    f64::from(vz) * CELL_BLOCKS_F,
                );
            let base = (1.0 - valley_discount).max(MIN_STEP_COST);

            let w_est = w_ests[v];
            let mut width_cost = 0.0_f64;
            if w_est > 3.5 {
                let norm_x = -(dz as f64) / step;
                let norm_z = (dx as f64) / step;
                let off_f = (w_est / CELL_BLOCKS_F).clamp(2.0, 9.0);
                let lx = (vx as f64 + norm_x * off_f).round() as i32;
                let lz = (vz as f64 + norm_z * off_f).round() as i32;
                let rx = (vx as f64 - norm_x * off_f).round() as i32;
                let rz = (vz as f64 - norm_z * off_f).round() as i32;
                let hl = cell_to_id
                    .get(&(lx, lz))
                    .map(|&id| r_heights[id as usize])
                    .unwrap_or_else(|| hs.fine_routing_smooth(lx, lz).0);
                let hr = cell_to_id
                    .get(&(rx, rz))
                    .map(|&id| r_heights[id as usize])
                    .unwrap_or_else(|| hs.fine_routing_smooth(rx, rz).0);
                let allow = 2.5 + 0.12 * w_est;
                let lw = (hl - (hv + allow)).max(0.0);
                let rw = (hr - (hv + allow)).max(0.0);
                let pinch = lw.min(rw);
                let side_clash = lw + rw;
                let perch = (hv - hl.min(hr) - 2.0).max(0.0);
                let wall_l = (hs.fine_h(lx, lz) - (hv + 6.0)).clamp(0.0, 14.0);
                let wall_r = (hs.fine_h(rx, rz) - (hv + 6.0)).clamp(0.0, 14.0);
                let scale = ((w_est - 3.5) / 10.0).clamp(0.15, 1.35);
                width_cost = scale
                    * (WIDTH_PINCH_PENALTY * pinch
                        + WIDTH_SIDE_PENALTY * side_clash
                        + PERCH_PENALTY * perch
                        + 0.8 * (wall_l + wall_r));
            }

            let cost = step
                * (base
                    + meander
                    + width_cost
                    + UP_PENALTY * climb
                    + RIDGE_PENALTY * ridge
                    + OVER_SOURCE_PENALTY * over_src
                    + OVER_SOURCE_QUAD * over_src * over_src.min(25.0));
            let ng = gu + cost;
            if ng < gscore[v] {
                gscore[v] = ng;
                came[v] = u as i32;
                heap.push((Reverse(ng.to_bits()), v as u32));
            }
        }
    }

    let hit = reached.unwrap_or(best_fb);
    if hit == start_id && reached.is_none() {
        return None;
    }
    let mut cells = Vec::new();
    let mut cur = hit as i32;
    while cur >= 0 {
        cells.push(coords[cur as usize]);
        cur = came[cur as usize];
    }
    cells.reverse();
    Some(cells)
}

fn smooth_centerline_world(
    seed: i64,
    cells: &[(i32, i32)],
    hs: &mut HeightStore,
) -> Vec<(f64, f64)> {
    let m = cells.len();
    let raw_pts: Vec<(f64, f64)> = cells
        .iter()
        .map(|&(gx, gz)| (f64::from(gx) + 0.5, f64::from(gz) + 0.5))
        .collect();
    if m < 4 {
        return raw_pts;
    }
    let stride = (m / 5).clamp(2, 10);
    let mut ctrl: Vec<(f64, f64)> = Vec::new();
    let mut i = 0usize;
    while i < m - 1 {
        ctrl.push(raw_pts[i]);
        i += stride;
    }
    let last = raw_pts[m - 1];
    if let Some(&prev_last) = ctrl.last() {
        let d = ((last.0 - prev_last.0).powi(2) + (last.1 - prev_last.1).powi(2)).sqrt();
        if d < (stride as f64) * 0.4 && ctrl.len() > 2 {
            ctrl.pop();
        }
    }
    ctrl.push(last);

    // Мягкое детерминированное поперечное смещение на ровных узлах.
    if ctrl.len() >= 3 {
        let orig = ctrl.clone();
        for k in 1..(orig.len() - 1) {
            let (x, z) = orig[k];
            let gx = x.floor() as i32;
            let gz = z.floor() as i32;
            let h = hs.fine_h(gx, gz);
            let (_, sh) = hs.fine_routing_smooth(gx, gz);
            let flat = (1.0 - (h - sh).abs() / 2.5).clamp(0.0, 1.0);
            if flat <= 0.05 {
                continue;
            }
            let tx = orig[k + 1].0 - orig[k - 1].0;
            let tz = orig[k + 1].1 - orig[k - 1].1;
            let tlen = (tx * tx + tz * tz).sqrt();
            if tlen < 1e-6 {
                continue;
            }
            let nx = -tz / tlen;
            let nz = tx / tlen;
            let wx = x * CELL_BLOCKS_F;
            let wz = z * CELL_BLOCKS_F;
            let noise = value_noise_2d(seed, wx + 91.0, wz - 57.0, 85.0);
            let off = (noise - 0.5) * 5.0 * flat;
            let cand = (x + nx * off, z + nz * off);
            let ch = hs.fine_h(cand.0.floor() as i32, cand.1.floor() as i32);
            if ch <= h + 1.5 {
                ctrl[k] = cand;
            }
        }
    }

    let nc = ctrl.len();
    if nc >= 3 {
        let orig_h: Vec<f64> = ctrl
            .iter()
            .map(|&(x, z)| hs.fine_routing_smooth(x.floor() as i32, z.floor() as i32).0)
            .collect();
        let orig_fine: Vec<f64> = ctrl
            .iter()
            .map(|&(x, z)| hs.fine_h(x.floor() as i32, z.floor() as i32))
            .collect();
        for _ in 0..3 {
            let prev = ctrl.clone();
            for k in 1..(nc - 1) {
                let ax = 0.5 * (prev[k - 1].0 + prev[k + 1].0);
                let az = 0.5 * (prev[k - 1].1 + prev[k + 1].1);
                let cand = (
                    prev[k].0 + 0.35 * (ax - prev[k].0),
                    prev[k].1 + 0.35 * (az - prev[k].1),
                );
                let cgx = cand.0.floor() as i32;
                let cgz = cand.1.floor() as i32;
                let ch = hs.fine_routing_smooth(cgx, cgz).0;
                let cf = hs.fine_h(cgx, cgz);
                if ch <= orig_h[k] + 3.0 && cf <= orig_fine[k] + 4.0 {
                    ctrl[k] = cand;
                } else {
                    let fallback = (
                        prev[k].0 + 0.12 * (ax - prev[k].0),
                        prev[k].1 + 0.12 * (az - prev[k].1),
                    );
                    let fgx = fallback.0.floor() as i32;
                    let fgz = fallback.1.floor() as i32;
                    let fch = hs.fine_routing_smooth(fgx, fgz).0;
                    let fcf = hs.fine_h(fgx, fgz);
                    if fch <= orig_h[k] + 3.0 && fcf <= orig_fine[k] + 4.0 {
                        ctrl[k] = fallback;
                    }
                }
            }
        }
    }

    let eval_cr = |p0: (f64, f64),
                   p1: (f64, f64),
                   p2: (f64, f64),
                   p3: (f64, f64),
                   t_norm: f64|
     -> (f64, f64) {
        let dist_a = |a: (f64, f64), b: (f64, f64)| -> f64 {
            ((b.0 - a.0).powi(2) + (b.1 - a.1).powi(2))
                .powf(0.25)
                .max(1e-4)
        };
        let t0 = 0.0;
        let t1 = t0 + dist_a(p0, p1);
        let t2 = t1 + dist_a(p1, p2);
        let t3 = t2 + dist_a(p2, p3);
        let t = t1 + (t2 - t1) * t_norm;
        let lerp2 = |a: (f64, f64), b: (f64, f64), ta: f64, tb: f64| -> (f64, f64) {
            let w = if (tb - ta).abs() < 1e-9 {
                0.0
            } else {
                (t - ta) / (tb - ta)
            };
            (a.0 + (b.0 - a.0) * w, a.1 + (b.1 - a.1) * w)
        };
        let a1 = lerp2(p0, p1, t0, t1);
        let a2 = lerp2(p1, p2, t1, t2);
        let a3 = lerp2(p2, p3, t2, t3);
        let b1 = lerp2(a1, a2, t0, t2);
        let b2 = lerp2(a2, a3, t1, t3);
        lerp2(b1, b2, t1, t2)
    };

    let mut dense = Vec::new();
    let clamp_c = |idx: isize| -> usize { idx.clamp(0, (nc - 1) as isize) as usize };
    for k in 0..(nc - 1) {
        let (p0, p1, p2, p3) = (
            ctrl[clamp_c(k as isize - 1)],
            ctrl[k],
            ctrl[k + 1],
            ctrl[clamp_c(k as isize + 2)],
        );
        let seg_len = ((p2.0 - p1.0).powi(2) + (p2.1 - p1.1).powi(2)).sqrt();
        let steps = ((seg_len / 0.4).ceil() as usize).max(2);
        for s in 0..steps {
            dense.push(eval_cr(p0, p1, p2, p3, s as f64 / steps as f64));
        }
    }
    dense.push(ctrl[nc - 1]);
    dense
}

/// Возвращает (свободный клиренс до берега, есть ли сбоку скальная стена).
#[allow(clippy::too_many_arguments)]
fn probe_bank_clearance(
    hs: &mut HeightStore,
    px_c: f64,
    pz_c: f64,
    nx: f64,
    nz: f64,
    lvl: f64,
    max_dist_b: f64,
    carve_budget: f64,
) -> (f64, bool) {
    let mut last_ok = 0.0_f64;
    let mut blocked_streak = 0usize;
    let mut cliff = false;
    let mut d = 2.0_f64;
    while d <= max_dist_b {
        let fx = px_c + nx * (d / CELL_BLOCKS_F);
        let fz = pz_c + nz * (d / CELL_BLOCKS_F);
        let h = hs.fine_h(fx.floor() as i32, fz.floor() as i32);
        if h < SEA_LEVEL {
            break;
        }
        if h > lvl + 7.0 {
            cliff = true;
        }
        let too_high = h > lvl + carve_budget;
        let too_low = h < lvl - 1.2;
        if too_high || too_low {
            blocked_streak += 1;
            if blocked_streak >= 2 || too_low {
                break;
            }
        } else {
            blocked_streak = 0;
            last_ok = d;
        }
        d += 2.0;
    }
    (last_ok, cliff)
}

fn river_materials(
    seed: i64,
    gx: i32,
    gz: i32,
    lvl: f64,
    flow: FlowClass,
    dry_climate: bool,
) -> (BedMaterial, BedMaterial) {
    let high = lvl >= 125.0;
    match flow {
        FlowClass::FallTop => (BedMaterial::Cobble, BedMaterial::Gravel),
        FlowClass::Rapid | FlowClass::Cascade | FlowClass::Plunge => {
            let wx = gx as f64 * CELL_BLOCKS_F;
            let wz = gz as f64 * CELL_BLOCKS_F;
            let n = value_noise_2d(seed, wx + 211.0, wz - 133.0, 14.0);
            let bed = if n < 0.55 {
                BedMaterial::Cobble
            } else {
                BedMaterial::Gravel
            };
            (bed, BedMaterial::Gravel)
        }
        FlowClass::Riffle => (BedMaterial::Gravel, BedMaterial::Gravel),
        _ if high => (BedMaterial::Gravel, BedMaterial::Gravel),
        // Спокойная река: как в эталоне 0.5.4.2 — в сухом климате глина
        // (берег не перекрашивается, трава доходит до воды), в остальных —
        // песок с редкими пятнами.
        _ if dry_climate => (BedMaterial::Clay, BedMaterial::Clay),
        _ => (BedMaterial::Sand, BedMaterial::Sand),
    }
}

#[allow(clippy::too_many_arguments)]
fn insert_river_water(
    map: &mut HashMap<(i32, i32), BakedCell>,
    gx: i32,
    gz: i32,
    lvl: f64,
    depth_here: f64,
    h: f64,
    flow: FlowClass,
    bed_mat: BedMaterial,
    shore_mat: BedMaterial,
) {
    let target_bed = (lvl - depth_here.min(10.0)).min(h);
    map.entry((gx, gz))
        .and_modify(|cur| {
            let merged_lvl = f64::from(cur.level).max(lvl);
            let merged_depth = (f64::from(cur.level) - f64::from(cur.bed))
                .max(1.0)
                .max(depth_here)
                .min(10.0);
            cur.level = merged_lvl as f32;
            cur.bed = (merged_lvl - merged_depth).min(h) as f32;
            if flow == FlowClass::FallTop
                || flow == FlowClass::Rapid
                || flow == FlowClass::Plunge
                || bed_mat == BedMaterial::Underwash
            {
                // Подмытый яр и котёл не должны теряться при слиянии колонок.
                cur.flow = flow;
                cur.bed_mat = bed_mat;
                cur.shore_mat = shore_mat;
            }
        })
        .or_insert(BakedCell {
            gx,
            gz,
            level: lvl as f32,
            bed: target_bed as f32,
            kind: SurfaceKind::River,
            body: WaterBody::River,
            flow,
            bed_mat,
            shore_mat,
        });
}

#[allow(clippy::too_many_arguments)]
fn insert_lake_water(
    map: &mut HashMap<(i32, i32), BakedCell>,
    gx: i32,
    gz: i32,
    lvl: f64,
    target_bed: f64,
    kind: SurfaceKind,
    body: WaterBody,
    bed_mat: BedMaterial,
    shore_mat: BedMaterial,
) {
    map.entry((gx, gz))
        .and_modify(|cur| {
            cur.level = lvl as f32;
            cur.bed = f64::from(cur.bed).min(target_bed) as f32;
            cur.kind = kind;
            cur.body = body;
            cur.flow = FlowClass::Calm;
            cur.bed_mat = bed_mat;
            cur.shore_mat = shore_mat;
        })
        .or_insert(BakedCell {
            gx,
            gz,
            level: lvl as f32,
            bed: target_bed as f32,
            kind,
            body,
            flow: FlowClass::Calm,
            bed_mat,
            shore_mat,
        });
}

#[allow(clippy::too_many_arguments)]
fn build_chain(
    seed: i64,
    hs: &mut HeightStore,
    chain: &RawReach,
    existing_coarse_in: &HashSet<(i32, i32)>,
    existing_fine_in: &HashSet<(i32, i32)>,
    river_next_prev: &HashMap<(i32, i32), (i32, i32)>,
    water_check_prev: &HashMap<(i32, i32), BakedCell>,
    existing_lake_centers: &[(f64, f64)],
    existing_oxbow_centers: &[(f64, f64)],
) -> BakedChain {
    let t_rc = Instant::now();
    let Some(coarse_path) = route_coarse_stage(seed, hs, chain, existing_coarse_in) else {
        return BakedChain::empty();
    };
    add_ns(&T_ROUTE_COARSE, t_rc);
    let t_rf = Instant::now();
    let Some(mut pr_cells) = route_fine_stage(seed, hs, chain, &coarse_path, existing_fine_in)
    else {
        return BakedChain::empty();
    };
    add_ns(&T_ROUTE_FINE, t_rf);
    if pr_cells.len() < 2 {
        return BakedChain::empty();
    }

    let mut joined_river = {
        let e = *pr_cells.last().unwrap();
        existing_fine_in.contains(&e) && water_check_prev.contains_key(&e)
    };
    let mut reached_ocean = {
        let e = *pr_cells.last().unwrap();
        !joined_river && hs.fine_h(e.0, e.1) < SEA_LEVEL && hs.is_ocean_fine(e.0, e.1)
    };
    // Обрубки на суше без родительской реки/океана/бессточной впадины.
    let is_stub = !joined_river && !reached_ocean && !chain.endorheic;
    if is_stub {
        if pr_cells.len() < 40 {
            return BakedChain::empty();
        }
        let e = *pr_cells.last().unwrap();
        let end_h = hs.fine_h(e.0, e.1);
        if end_h < SEA_LEVEL + 16.0 {
            match extend_stub_route(seed, hs, chain, &pr_cells, existing_fine_in) {
                Some(ext) => {
                    if ext.joined_river {
                        joined_river = true;
                    }
                    if ext.reached_ocean {
                        reached_ocean = true;
                    }
                    pr_cells.extend(ext.cells);
                }
                None => return BakedChain::empty(),
            }
        }
    }
    if joined_river {
        let e = *pr_cells.last().unwrap();
        joined_river = existing_fine_in.contains(&e) && water_check_prev.contains_key(&e);
    }

    let mut existing_coarse = existing_coarse_in.clone();
    let mut existing_fine = existing_fine_in.clone();
    let mut river_next = river_next_prev.clone();
    let mut water_check = water_check_prev.clone();
    let mut own_water: HashMap<(i32, i32), BakedCell> = HashMap::new();
    let mut halo_map: HashMap<(i32, i32), (f64, f64)> = HashMap::new();
    let mut own_river_next: HashMap<(i32, i32), (i32, i32)> = HashMap::new();
    let mut wadi_map: HashMap<(i32, i32), f32> = HashMap::new();
    // Низкие островки/косы: клетка не заливается, верх срезается до цели.
    let mut island_map: HashMap<(i32, i32), f64> = HashMap::new();
    let (mut narrowed_stations, mut total_stations) = (0usize, 0usize);
    let t_lv = Instant::now();

    let end_cell = *pr_cells.last().unwrap();
    let mut cells_for_smooth = pr_cells.clone();
    let orig_cells_len = cells_for_smooth.len();
    let mut tail_end = end_cell;
    if joined_river {
        let mut cur = end_cell;
        for _ in 0..14 {
            let Some(&nxt) = river_next.get(&cur) else {
                break;
            };
            if nxt == cur || cells_for_smooth.iter().rev().take(18).any(|&c| c == nxt) {
                break;
            }
            cells_for_smooth.push(nxt);
            cur = nxt;
            tail_end = nxt;
        }
    }
    let snapped_level = if joined_river {
        water_check.get(&tail_end).map(|c| f64::from(c.level))
    } else {
        None
    };

    // Загрузка страниц вокруг пути для сглаживания.
    hs.prefetch_fine_pages_for_cells_expanded(cells_for_smooth.iter().copied(), 8);
    let smooth_pts = smooth_centerline_world(seed, &cells_for_smooth, hs);
    let mid_wx = 0.5 * (chain.a.0 + chain.b.0);
    let mid_wz = 0.5 * (chain.a.1 + chain.b.1);
    let mid_climate = hs.g.climate_sample(mid_wx, mid_wz);
    let arid = mid_climate.is_some_and(|c| c.precip.ratio >= 2.5);
    let is_wadi = chain.kind == ReachKind::Wadi || (arid && chain.discharge < 400.0);
    let m = smooth_pts.len();
    if m < 2 {
        return BakedChain::empty();
    }
    let orig_m = (((m as f64) * (orig_cells_len as f64)) / (cells_for_smooth.len().max(1) as f64))
        .round()
        .max(2.0) as usize;

    // Батч-предзагрузка страниц вдоль smooth_pts для выборки высот/проб.
    {
        let mut pages = BTreeSet::new();
        for &(px_c, pz_c) in &smooth_pts {
            let ix = px_c.floor() as i32;
            let iz = pz_c.floor() as i32;
            add_fine_pages_for_box(&mut pages, ix - 16, iz - 16, ix + 16, iz + 16);
        }
        hs.prefetch_fine_pages(pages);
    }

    let (mut half_nom, mut depth_nom, mut raw_levels) = (
        Vec::with_capacity(m),
        Vec::with_capacity(m),
        Vec::with_capacity(m),
    );
    let (mut running_half, mut running_depth) = (0.75_f64, 1.0_f64);
    let mut corr_samples: Vec<f64> = Vec::with_capacity(64);
    for (k_pt, &(px_c, pz_c)) in smooth_pts.iter().enumerate() {
        let u = (k_pt as f64 / (orig_m.saturating_sub(1).max(1) as f64)).min(1.0);
        let (_q, h_raw, d_raw) = sample_guide_profile_by_progress(chain, u);
        running_half = running_half.max(h_raw.clamp(0.75, 18.0));
        // Спокойные равнинные реки: мягкая ванильная глубина ~2.0–3.5 блока в центре.
        running_depth = running_depth.max(d_raw.clamp(1.0, 3.5));
        half_nom.push(running_half);
        depth_nom.push(running_depth);

        let r_core_cells = ((running_half * 0.45).clamp(2.0, 5.5) + 2.0) / CELL_BLOCKS_F;
        let r_pad = r_core_cells.ceil() as i32;
        let (ix_c, iz_c) = (px_c.floor() as i32, pz_c.floor() as i32);
        corr_samples.clear();
        for dz in -r_pad..=r_pad {
            for dx in -r_pad..=r_pad {
                let (gx, gz) = (ix_c + dx, iz_c + dz);
                let dist = (((gx as f64 + 0.5) - px_c).powi(2)
                    + ((gz as f64 + 0.5) - pz_c).powi(2))
                .sqrt();
                if dist > r_core_cells {
                    continue;
                }
                let h = hs.fine_h(gx, gz);
                if h >= SEA_LEVEL {
                    corr_samples.push(h);
                }
            }
        }
        let robust_h = if !corr_samples.is_empty() {
            corr_samples.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
            let min_h = corr_samples[0];
            let p20 = corr_samples[((corr_samples.len() - 1) * 20) / 100];
            // Нижний 20-й перцентиль устойчив к одиночным ямкам 3D-шума, но
            // ограничен сверху герметизируемым порогом от абсолютного минимума.
            p20.min(min_h + (MAX_BANK_SEAL - 0.5))
        } else {
            hs.fine_h(ix_c, iz_c)
        };
        raw_levels.push((robust_h.max(SEA_LEVEL) - BANK_MARGIN).max(SEA_LEVEL + 0.5));
    }

    let (raw_h, raw_d) = (half_nom.clone(), depth_nom.clone());
    let win = 12usize;
    for k in 0..m {
        let (lo, hi) = (k.saturating_sub(win), (k + win).min(m - 1));
        let (mut wsum, mut sh, mut sd) = (0.0, 0.0, 0.0);
        for j in lo..=hi {
            let w = 1.0 - (k.abs_diff(j) as f64) / ((win + 1) as f64);
            wsum += w;
            sh += raw_h[j] * w;
            sd += raw_d[j] * w;
        }
        let (mut h_sm, mut d_sm) = (sh / wsum, sd / wsum);
        if k < 14 {
            let t = (k as f64 / 14.0).clamp(0.0, 1.0);
            let s = t * t * (3.0 - 2.0 * t);
            h_sm *= 0.55 + 0.45 * s;
            d_sm *= 0.65 + 0.35 * s;
        }
        half_nom[k] = h_sm.max(0.75);
        depth_nom[k] = d_sm.max(1.0);
    }

    let mut levels = compute_river_levels(&raw_levels, snapped_level);
    let mut normals = Vec::with_capacity(m);
    for k in 0..m {
        let (k0, k1) = (k.saturating_sub(2), (k + 2).min(m - 1));
        let (tx, tz) = (
            smooth_pts[k1].0 - smooth_pts[k0].0,
            smooth_pts[k1].1 - smooth_pts[k0].1,
        );
        let tlen = (tx * tx + tz * tz).sqrt().max(1e-6);
        normals.push((-tz / tlen, tx / tlen));
    }

    let (mut left_raw, mut right_raw) = (vec![0.0_f64; m], vec![0.0_f64; m]);
    let mut cliff_at = vec![false; m];
    for k in 0..m {
        let (px_c, pz_c) = smooth_pts[k];
        let (nx, nz) = normals[k];
        let w_nom = half_nom[k];
        let w_min = (w_nom * 0.35).max(1.5).min(w_nom);
        let w_min_cliff = (w_nom * 0.22).max(1.2).min(w_nom);
        // Эталон режет долину в рельефе по профилю поймы и склона, поэтому
        // высокий берег не должен схлопывать русло до 2–3 блоков.
        let carve_budget = 2.6 + 0.22 * w_nom;
        let max_probe = w_nom * 1.35 + 2.0;
        let (avail_l, cliff_l) =
            probe_bank_clearance(hs, px_c, pz_c, nx, nz, levels[k], max_probe, carve_budget);
        let (avail_r, cliff_r) =
            probe_bank_clearance(hs, px_c, pz_c, -nx, -nz, levels[k], max_probe, carve_budget);
        let min_l = if cliff_l { w_min_cliff } else { w_min };
        let min_r = if cliff_r { w_min_cliff } else { w_min };
        let mut l = avail_l.clamp(min_l, w_nom);
        let mut r = avail_r.clamp(min_r, w_nom);
        let shift = if cliff_l || cliff_r { 0.65 } else { 0.60 };
        let max_wide = if cliff_l || cliff_r { 1.5 } else { 1.35 };
        if l < w_nom && avail_r > w_nom {
            r = (r + (w_nom - l) * shift).min(avail_r).min(w_nom * max_wide);
        } else if r < w_nom && avail_l > w_nom {
            l = (l + (w_nom - r) * shift).min(avail_l).min(w_nom * max_wide);
        }
        cliff_at[k] = cliff_l || cliff_r;
        left_raw[k] = l;
        right_raw[k] = r;
    }

    let (mut left_b, mut right_b, mut depth_b) =
        (vec![0.0_f64; m], vec![0.0_f64; m], vec![0.0_f64; m]);
    let bwin = 10usize;
    for k in 0..m {
        let (lo, hi) = (k.saturating_sub(bwin), (k + bwin).min(m - 1));
        let (mut wsum, mut sl, mut sr) = (0.0, 0.0, 0.0);
        for j in lo..=hi {
            let w = 1.0 - (k.abs_diff(j) as f64) / ((bwin + 1) as f64);
            wsum += w;
            sl += left_raw[j] * w;
            sr += right_raw[j] * w;
        }
        left_b[k] = (sl / wsum).max(0.75);
        right_b[k] = (sr / wsum).max(0.75);
        let actual_w = (left_b[k] + right_b[k]).max(1.5);
        let nom_w = 2.0 * half_nom[k];
        total_stations += 1;
        if actual_w < nom_w * 0.85 {
            narrowed_stations += 1;
        }
        let mut d = depth_nom[k] * (nom_w / actual_w).clamp(1.0, 2.2).powf(0.28);
        if cliff_at[k] {
            d *= 1.06;
        }
        // Спокойная река остаётся в ванильном диапазоне; глубже только крупные русла и Plunge.
        let depth_cap = if nom_w >= 18.0 { 4.8 } else { 3.5 };
        depth_b[k] = d.min(depth_cap);
    }

    let mut raw_levels2 = raw_levels.clone();
    let mut edge_samples: Vec<f64> = Vec::with_capacity(64);
    for k in 0..m {
        let (px_c, pz_c) = smooth_pts[k];
        let (nx, nz) = normals[k];
        edge_samples.clear();
        let mut s = -(right_b[k] + 4.0);
        let pos_end = left_b[k] + 4.0;
        while s <= pos_end {
            let ex = (px_c + nx * (s / CELL_BLOCKS_F)).floor() as i32;
            let ez = (pz_c + nz * (s / CELL_BLOCKS_F)).floor() as i32;
            let h = hs.fine_h(ex, ez);
            if h >= SEA_LEVEL {
                edge_samples.push(h);
            }
            s += 1.0;
        }
        if !edge_samples.is_empty() {
            edge_samples.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
            let min_edge = edge_samples[0];
            let p20 = edge_samples[((edge_samples.len() - 1) * 20) / 100];
            let robust_edge = p20.min(min_edge + (MAX_BANK_SEAL - 0.5));
            raw_levels2[k] = raw_levels2[k].min((robust_edge - BANK_MARGIN).max(SEA_LEVEL + 0.5));
        }
    }
    levels = compute_river_levels(&raw_levels2, snapped_level);

    // Локальный береговой калибр: уровень не имеет права стоять выше
    // рельефа, кольцом окружающего русло (следующее кольцо за кромкой
    // берега). Без калибра река, идущая по кромке обрыва, нависает над
    // низиной и протекает в сухие клетки, которые герметизация уже не
    // прикроет (аудит 0_5_2).
    {
        let mut edge_caps = vec![f64::INFINITY; m];
        for k in 0..m {
            let (px_c, pz_c) = smooth_pts[k];
            let (nx, nz) = normals[k];
            let (tx, tz) = (nz, -nx);
            let w_cells = (left_b[k].max(right_b[k]) / CELL_BLOCKS_F).max(1.0);
            let mut edge_min = f64::INFINITY;
            for dir in [-1.0_f64, 1.0] {
                for ring in [1.5_f64, 2.5] {
                    for lon in [-1.5_f64, 0.0, 1.5] {
                        let ex = (px_c + nx * (dir * (w_cells + ring)) + tx * lon).floor() as i32;
                        let ez = (pz_c + nz * (dir * (w_cells + ring)) + tz * lon).floor() as i32;
                        let h = hs.fine_h(ex, ez);
                        if h >= SEA_LEVEL {
                            edge_min = edge_min.min(h);
                        }
                    }
                }
            }
            if edge_min.is_finite() {
                edge_caps[k] = edge_min + LEVEL_EDGE_MARGIN;
            }
        }
        // Сглаживание всех конечных значений калибра (окно ±4 станции)
        // в отдельный буфер, чтобы одиночные ямки не выкусывали уровень.
        let win = 4_usize;
        let mut smoothed_caps = vec![f64::INFINITY; m];
        for k in 0..m {
            let (lo, hi) = (k.saturating_sub(win), (k + win).min(m - 1));
            let mut sum = 0.0_f64;
            let mut n = 0_usize;
            for &cap in &edge_caps[lo..=hi] {
                if cap.is_finite() {
                    sum += cap;
                    n += 1;
                }
            }
            if n > 0 {
                let avg = sum / n as f64;
                smoothed_caps[k] = if edge_caps[k].is_finite() {
                    avg.min(edge_caps[k] + 0.5)
                } else {
                    avg
                };
            }
        }
        for k in 0..m {
            let cap = smoothed_caps[k];
            if !cap.is_finite() {
                continue;
            }
            if snapped_level.is_some() && k + 10 >= m {
                continue;
            }
            if levels[k] > cap {
                levels[k] = cap;
            }
        }
        // Строгое восстановление монотонности после edge_caps.
        for k in 1..m {
            if levels[k] > levels[k - 1] {
                levels[k] = levels[k - 1];
            }
        }
        // Повторное склеивание в плоские плёсы на спокойных участках.
        flatten_to_pools(&mut levels, &vec![false; m], true);
    }

    let levels_pre_estuary = levels.clone();
    // Плавные устья: расширение и опускание уровня до моря на последних 45–90 блоках.
    let estuary = reached_ocean
        && !is_wadi
        && (chain.discharge >= 350.0 || half_nom.last().copied().unwrap_or(0.0) >= 3.5);
    // Развитость устья по станциям (0 — не устье, 1 — ровное море): по ней
    // ниже раскладываются песчаные островки в центральной трети.
    let mut estuary_s = vec![0.0_f64; m];
    if estuary {
        let mut dist_from_end = vec![0.0_f64; m];
        for k in (0..m.saturating_sub(1)).rev() {
            let dx = smooth_pts[k + 1].0 - smooth_pts[k].0;
            let dz = smooth_pts[k + 1].1 - smooth_pts[k].1;
            dist_from_end[k] = dist_from_end[k + 1] + (dx * dx + dz * dz).sqrt() * CELL_BLOCKS_F;
        }
        let l_est = 45.0 + 45.0 * ((chain.discharge - 350.0) / 1200.0).clamp(0.0, 1.0);
        for k in 0..m {
            let d_end = dist_from_end[k];
            if d_end > l_est {
                continue;
            }
            let t = (1.0 - d_end / l_est).clamp(0.0, 1.0);
            // Последняя треть устья выходит на ровное море (level = SEA_LEVEL),
            // чтобы устьевая секция была честным морским руслом, а не точкой.
            let u = (t * 1.45).min(1.0);
            let s = u * u * (3.0 - 2.0 * u);
            estuary_s[k] = s;
            let flare = 1.0 + s;
            let (px_c, pz_c) = smooth_pts[k];
            let (nx, nz) = normals[k];
            let max_probe = half_nom[k] * flare + 2.0;
            let carve_budget = 2.6 + 0.22 * half_nom[k];
            let (avail_l, _) =
                probe_bank_clearance(hs, px_c, pz_c, nx, nz, levels[k], max_probe, carve_budget);
            let (avail_r, _) =
                probe_bank_clearance(hs, px_c, pz_c, -nx, -nz, levels[k], max_probe, carve_budget);
            let cap = half_nom[k] * 2.2;
            left_b[k] = (left_b[k] * flare).min(avail_l.max(left_b[k])).min(cap);
            right_b[k] = (right_b[k] * flare).min(avail_r.max(right_b[k])).min(cap);
            if s >= 0.999 {
                levels[k] = SEA_LEVEL;
            } else {
                levels[k] += (SEA_LEVEL - levels[k]) * s;
                if levels[k] < SEA_LEVEL {
                    levels[k] = SEA_LEVEL;
                }
            }
            depth_b[k] = depth_b[k].max(4.0 + 2.0 * s).min(6.5);
        }
        // Прямой монотонный кламп в устье: никогда не поднимаем уровень
        // вверх по течению (без водяных горбов на входе в устье).
        let k_est_start = estuary_s.iter().position(|&s| s > 0.0).unwrap_or(m).max(1);
        for k in k_est_start..m {
            if levels[k] > levels[k - 1] {
                levels[k] = levels[k - 1];
            }
            if levels[k] < SEA_LEVEL {
                levels[k] = SEA_LEVEL;
            }
        }
    }
    add_ns(&T_WS_LEVELS, t_lv);
    let t_prof = Instant::now();

    // --- Часть 3: сглаженная знаковая кривизна оси ---------------------------
    // `signed_curv[k] > 0` — поворот к +нормали: внутренний берег на `lat > 0`,
    // внешний (подмытый яр) — на `lat < 0`.
    let mut signed_curv = vec![0.0_f64; m];
    {
        let raw_curv: Vec<f64> = (0..m)
            .map(|k| {
                let (ka, kb) = (k.saturating_sub(3), (k + 3).min(m - 1));
                let d1x = smooth_pts[k].0 - smooth_pts[ka].0;
                let d1z = smooth_pts[k].1 - smooth_pts[ka].1;
                let d2x = smooth_pts[kb].0 - smooth_pts[k].0;
                let d2z = smooth_pts[kb].1 - smooth_pts[k].1;
                let (l1, l2) = (
                    (d1x * d1x + d1z * d1z).sqrt().max(1e-6),
                    (d2x * d2x + d2z * d2z).sqrt().max(1e-6),
                );
                ((d1x * d2z - d1z * d2x) / (l1 * l2)).clamp(-1.0, 1.0)
            })
            .collect();
        let win = 6_usize;
        for (k, slot) in signed_curv.iter_mut().enumerate().take(m) {
            let (lo, hi) = (k.saturating_sub(win), (k + win).min(m - 1));
            let (mut wsum, mut acc) = (0.0_f64, 0.0_f64);
            for (j, &rc) in raw_curv.iter().enumerate().take(hi + 1).skip(lo) {
                let w = 1.0 - (k.abs_diff(j) as f64) / ((win + 1) as f64);
                wsum += w;
                acc += rc * w;
            }
            *slot = ((acc / wsum) * 2.6).clamp(-1.0, 1.0);
        }
    }

    // --- Часть 3: градация потоков ------------------------------------------
    // Уклон по станциям (окно ±8): единичная 1-блоковая ступенька между
    // равнинными плёсами не переводит протяжённый участок в Riffle.
    // Calm < 0.08 < Riffle < 0.12 < Rapid < 0.22 < Cascade.
    let mut flows = vec![FlowClass::Calm; m];
    let mut slope_vec = vec![0.0_f64; m];
    for k in 0..m {
        let (k0, k1) = (k.saturating_sub(8), (k + 8).min(m - 1));
        let dx = (smooth_pts[k1].0 - smooth_pts[k0].0) * CELL_BLOCKS_F;
        let dz = (smooth_pts[k1].1 - smooth_pts[k0].1) * CELL_BLOCKS_F;
        let drop_here = levels[k0] - levels[k1];
        let slope_here = drop_here / (dx * dx + dz * dz).sqrt().max(2.0);
        slope_vec[k] = slope_here;
        flows[k] = if slope_here >= 0.22 {
            FlowClass::Cascade
        } else if slope_here >= 0.12 {
            FlowClass::Rapid
        } else if slope_here >= 0.08 && drop_here >= 2.0 {
            FlowClass::Riffle
        } else {
            FlowClass::Calm
        };
    }
    // Кромки водопадов и котлы под ними. Серия близких уступов — каскад.
    let mut plunge_dist = vec![0_usize; m];
    {
        let mut fall_at: Vec<usize> = Vec::new();
        for k in 0..m.saturating_sub(1) {
            if levels[k] - levels[k + 1] >= 3.0 {
                fall_at.push(k);
            }
        }
        for (i, &k) in fall_at.iter().enumerate() {
            let close_prev = i > 0 && k - fall_at[i - 1] <= 6;
            let close_next = i + 1 < fall_at.len() && fall_at[i + 1] - k <= 6;
            let cascade_series = close_prev || close_next;
            flows[k] = if cascade_series {
                FlowClass::Cascade
            } else {
                FlowClass::FallTop
            };
            let n_plunge = ((half_nom[k] + 4.0).round() as usize).max(3);
            for j in 1..=n_plunge {
                if k + j >= m {
                    break;
                }
                plunge_dist[k + j] = plunge_dist[k + j].max(n_plunge - j + 1);
            }
        }
        for k in 0..m {
            if plunge_dist[k] > 0 && flows[k] == FlowClass::Calm {
                flows[k] = FlowClass::Plunge;
            }
        }
    }

    // --- Часть 3: переплетённые реки (Braided) -------------------------------
    // Широкие предгорные/полузасушливые участки: русло шире в 1.4–1.6×,
    // мельче (~2 бл.), внутри — гравийные косы, протоки вдоль берегов
    // остаются непрерывными.
    let mut braided_k = vec![false; m];
    let mut climate_ratio = vec![1.0_f64; m];
    {
        let mut idx = 0_usize;
        while idx < m {
            let (px_c, pz_c) = smooth_pts[idx];
            let ratio =
                hs.g.climate_sample(px_c * CELL_BLOCKS_F, pz_c * CELL_BLOCKS_F)
                    .map_or(1.0, |c| c.precip.ratio);
            let end = (idx + 24).min(m);
            for slot in &mut climate_ratio[idx..end] {
                *slot = ratio;
            }
            idx += 24;
        }
        for k in 0..m {
            if is_wadi || estuary_s[k] > 0.0 || half_nom[k] < 5.0 {
                continue;
            }
            let slope = slope_vec[k];
            if !(0.01..=0.06).contains(&slope) {
                continue;
            }
            let dryish = climate_ratio[k] >= 1.5
                || ((75.0..=125.0).contains(&levels[k]) && chain.discharge >= 450.0);
            if !dryish {
                continue;
            }
            braided_k[k] = true;
            let (px_c, pz_c) = smooth_pts[k];
            let (nx, nz) = normals[k];
            let wx_c = px_c * CELL_BLOCKS_F;
            let wz_c = pz_c * CELL_BLOCKS_F;
            let flare = 1.4 + 0.2 * value_noise_2d(seed, wx_c + 61.0, wz_c - 73.0, 21.0);
            let max_probe = half_nom[k] * flare + 2.0;
            let carve_budget = 2.6 + 0.22 * half_nom[k];
            let (avail_l, _) =
                probe_bank_clearance(hs, px_c, pz_c, nx, nz, levels[k], max_probe, carve_budget);
            let (avail_r, _) =
                probe_bank_clearance(hs, px_c, pz_c, -nx, -nz, levels[k], max_probe, carve_budget);
            let cap = half_nom[k] * 1.8;
            left_b[k] = (left_b[k] * flare).min(avail_l.max(left_b[k])).min(cap);
            right_b[k] = (right_b[k] * flare).min(avail_r.max(right_b[k])).min(cap);
            depth_b[k] = depth_b[k].clamp(1.6, 2.2);
        }
    }

    // --- Часть 3: котлы Plunge — глубокая неровная чаша ----------------------
    // `+2.5..4.5` блока глубины (максимум 8) и шумовое расширение
    // `+1.5..2.5` блока — расширение применяется только там, где берег
    // не ниже уровня воды (`h_cell >= lvl` проверяется в растре ниже).
    let mut plunge_extra_w = vec![0.0_f64; m];
    for k in 0..m {
        if flows[k] != FlowClass::Plunge {
            continue;
        }
        let (px_c, pz_c) = smooth_pts[k];
        let wx_c = px_c * CELL_BLOCKS_F;
        let wz_c = pz_c * CELL_BLOCKS_F;
        let n1 = value_noise_2d(seed, wx_c + 3.0, wz_c - 9.0, 9.0);
        depth_b[k] = (depth_b[k] + 2.5 + 2.0 * n1).min(8.0);
        let n2 = value_noise_2d(seed, wx_c - 5.0, wz_c + 11.0, 8.0);
        plunge_extra_w[k] = 1.5 + 1.0 * n2;
    }

    // --- Растр русла: живая кромка, повороты, островки -----------------------
    let mut dry_climate_vec = vec![false; m];
    let mut reach_best: HashMap<(i32, i32), ReachCell> = HashMap::new();
    let mut eff_lb_c_vec = vec![0.75_f64; m];
    let mut eff_rb_c_vec = vec![0.75_f64; m];
    let river_edge_seed = litho_core::seed::subseed(seed as u64, "water.river.edge");
    for k in 0..m {
        let (px_c, pz_c) = smooth_pts[k];
        let (nx, nz) = normals[k];
        let (tx, tz) = (nz, -nx);
        let lvl = levels[k];
        if lvl < SEA_LEVEL - 1e-6 {
            continue;
        }
        let wx_c = px_c * CELL_BLOCKS_F;
        let wz_c = pz_c * CELL_BLOCKS_F;
        let dry_climate = climate_ratio[k] < 1.0;
        dry_climate_vec[k] = dry_climate;
        // Живая кромка как в эталоне (height.rs:1065-1097): 2D-шум
        // `water.river.edge` (λ ≈ 16 бл.) с нулевым средним смещает кромку
        // в обе стороны, амплитуда min(0.22 * half, 1.5) блока.
        let half_base = 0.5 * (left_b[k] + right_b[k]);
        let amp = 1.5_f64.min(0.22 * half_base);
        let edge_n =
            litho_core::noise::fbm2_unit(river_edge_seed, wx_c / 16.0, wz_c / 16.0, 1.0, 2, 0.5)
                .clamp(-1.0, 1.0);
        let edge_delta = amp * 0.5 * edge_n;
        let lb_nom_c = (left_b[k] / CELL_BLOCKS_F).max(0.75);
        let rb_nom_c = (right_b[k] / CELL_BLOCKS_F).max(0.75);
        let lb_c = ((left_b[k] + edge_delta) / CELL_BLOCKS_F).max(0.75);
        let rb_c = ((right_b[k] + edge_delta) / CELL_BLOCKS_F).max(0.75);
        let plunge_c = plunge_extra_w[k] / CELL_BLOCKS_F;
        let lon_lim_c = 0.5 * (lb_c + rb_c);
        let lon_lim_nom_c = 0.5 * (lb_nom_c + rb_nom_c);
        let is_plunge = flows[k] == FlowClass::Plunge;
        eff_lb_c_vec[k] = lb_c + if is_plunge { plunge_c } else { 0.0 };
        eff_rb_c_vec[k] = rb_c + if is_plunge { plunge_c } else { 0.0 };
        // Асимметрия поворотов: только у спокойных рек заметной кривизны.
        let bend_active =
            flows[k] == FlowClass::Calm && half_nom[k] >= 2.5 && signed_curv[k].abs() > 0.25;
        let curv = signed_curv[k];
        // Островки в устьях: центральная треть широкого развитого устья.
        let est_half_blocks = 0.5 * (left_b[k] + right_b[k]);
        let est_islands = estuary_s[k] >= 0.55 && lvl <= SEA_LEVEL + 0.5 && est_half_blocks >= 5.0;
        let is_braided = braided_k[k];
        let r_pad = (lb_c.max(rb_c) + plunge_c).ceil() as i32 + 1;
        let (ix_c, iz_c) = (px_c.floor() as i32, pz_c.floor() as i32);
        for dz in -r_pad..=r_pad {
            let gz = iz_c + dz;
            for dx in -r_pad..=r_pad {
                let gx = ix_c + dx;
                let (rx, rz) = ((gx as f64 + 0.5) - px_c, (gz as f64 + 0.5) - pz_c);
                let lat = rx * nx + rz * nz;
                let lon = rx * tx + rz * tz;
                let (lat_nom, lat_ext) = if lat >= 0.0 {
                    (lb_nom_c, lb_c + if is_plunge { plunge_c } else { 0.0 })
                } else {
                    (rb_nom_c, rb_c + if is_plunge { plunge_c } else { 0.0 })
                };
                let d_norm = ((lat / lat_ext).powi(2) + (lon / lon_lim_c).powi(2)).sqrt();
                if d_norm > 1.0 {
                    continue;
                }
                let h_cell = hs.fine_h(gx, gz);
                // Высокая клетка внутри русла вырезается, а не пропускается:
                // пропуск рвал реку на сухие куски (аудит 0_5_2: разрывы
                // 15–17 блоков на X=3054..3069). Бережение берега делает
                // `probe_bank_clearance`, ограничивая эллипс ширины.
                if h_cell < SEA_LEVEL {
                    continue;
                }
                let d_norm_nom = ((lat / lat_nom).powi(2) + (lon / lon_lim_nom_c).powi(2)).sqrt();
                if d_norm_nom > 1.0 {
                    // Клетка вне номинального русла: она могла попасть сюда
                    // только расширением. Кромка ширины растёт наружу лишь на
                    // пологом берегу (0 протечек, без вреза в скалы); котёл
                    // Plunge расширяется там, где берег не ниже уровня.
                    let plunge_ring = is_plunge && lat.abs() > lat_nom && h_cell >= lvl;
                    let width_ring = edge_delta > 0.0;
                    if !plunge_ring && !width_ring {
                        continue;
                    }
                }
                let wx = gx as f64 * CELL_BLOCKS_F;
                let wz = gz as f64 * CELL_BLOCKS_F;
                // Низкие песчаные островки в устьях и гравийные косы
                // переплетённых рек. Уже занятая водой клетка (другая цепь)
                // островом становиться не может.
                let occupied =
                    water_check.contains_key(&(gx, gz)) || existing_fine.contains(&(gx, gz));
                if !occupied && d_norm_nom <= 1.0 && h_cell >= lvl {
                    if est_islands
                        && (lat.abs() * CELL_BLOCKS_F) <= 0.35 * est_half_blocks
                        && value_noise_2d(seed, wx + 29.0, wz + 41.0, 14.0) > 0.60
                    {
                        let n_top = value_noise_2d(seed, wx + 5.0, wz - 3.0, 7.0);
                        let top = lvl.max(SEA_LEVEL) + 0.5 + 0.5 * n_top;
                        reach_best
                            .entry((gx, gz))
                            .and_modify(|e| {
                                if d_norm < e.d_norm {
                                    *e = ReachCell::island(d_norm, lvl, top, BedMaterial::Sand);
                                }
                            })
                            .or_insert(ReachCell::island(d_norm, lvl, top, BedMaterial::Sand));
                        continue;
                    }
                    if is_braided
                        && (lat.abs() * CELL_BLOCKS_F) <= 0.72 * est_half_blocks
                        && value_noise_2d(seed, wx - 31.0, wz + 47.0, 10.0) > 0.62
                    {
                        let n_top = value_noise_2d(seed, wx + 5.0, wz - 3.0, 7.0);
                        let top = lvl + 0.5 + 0.5 * n_top;
                        reach_best
                            .entry((gx, gz))
                            .and_modify(|e| {
                                if d_norm < e.d_norm {
                                    *e = ReachCell::island(d_norm, lvl, top, BedMaterial::Gravel);
                                }
                            })
                            .or_insert(ReachCell::island(d_norm, lvl, top, BedMaterial::Gravel));
                        continue;
                    }
                }
                // Материалы и глубина: асимметрия поворотов (коса внутри,
                // подмытый яр снаружи).
                let (mut bed_mat, mut shore_mat) =
                    river_materials(seed, gx, gz, lvl, flows[k], dry_climate);
                let mut cell_depth = depth_b[k];
                if bend_active {
                    let inner = (lat >= 0.0) == (curv > 0.0);
                    if inner {
                        // Внутренняя отмель: мельче + песчаная коса.
                        cell_depth *= 0.55;
                        bed_mat = BedMaterial::Sand;
                        shore_mat = BedMaterial::Sand;
                    } else {
                        // Внешний берег: глубже + подмытый яр (coarse_dirt).
                        cell_depth *= 1.30;
                        bed_mat = BedMaterial::Underwash;
                        shore_mat = BedMaterial::Underwash;
                    }
                }
                let entry = ReachCell {
                    d_norm,
                    lvl,
                    depth: cell_depth,
                    flow: flows[k],
                    bed_mat,
                    shore_mat,
                    island_top: None,
                };
                reach_best
                    .entry((gx, gz))
                    .and_modify(|e| {
                        if d_norm < e.d_norm {
                            *e = entry;
                        }
                    })
                    .or_insert(entry);
            }
        }
    }

    for ((gx, gz), best) in reach_best {
        let h = hs.fine_h(gx, gz);
        if let Some(top) = best.island_top {
            island_map
                .entry((gx, gz))
                .and_modify(|t| *t = (*t).min(top))
                .or_insert(top);
            continue;
        }
        // Параболический профиль дна как в эталоне (height.rs:839-858):
        // глубина умножается на форму, у кромки `shape = 0.35` и дно
        // прижимается к 1 блоку; шум дна ±1 затухает к кромке.
        let shape = (1.0 - best.d_norm * best.d_norm).max(0.35);
        let depth_here = best.depth * shape;
        let wx = gx as f64 * CELL_BLOCKS_F;
        let wz = gz as f64 * CELL_BLOCKS_F;
        let dn = value_noise_2d(seed, wx + 13.0, wz - 7.0, 12.0);
        let depth_here = (depth_here + (dn - 0.5) * 2.0).clamp(1.0, best.depth.max(1.0));
        if is_wadi {
            // Сухое вади не ныряет под уровень моря: иначе ванильный аквайфер
            // заливает дно «колодцем» на Y=62 (аудит 0_5_2).
            let target_bed = (best.lvl - (depth_here * 0.55).min(6.0))
                .min(h)
                .max(SEA_LEVEL + 0.5);
            wadi_map
                .entry((gx, gz))
                .and_modify(|b| *b = b.min(target_bed as f32))
                .or_insert(target_bed as f32);
            continue;
        }
        insert_river_water(
            &mut own_water,
            gx,
            gz,
            best.lvl,
            depth_here,
            h,
            best.flow,
            best.bed_mat,
            best.shore_mat,
        );
        insert_river_water(
            &mut water_check,
            gx,
            gz,
            best.lvl,
            depth_here,
            h,
            best.flow,
            best.bed_mat,
            best.shore_mat,
        );
        existing_fine.insert((gx, gz));
        existing_coarse.insert((gx.div_euclid(COARSE_MULT), gz.div_euclid(COARSE_MULT)));
    }
    add_ns(&T_WS_PROFILE, t_prof);
    let t_halo = Instant::now();

    let guard_step_at: Vec<bool> = (0..m)
        .map(|k| {
            let cur_l = levels[k].round() as i32;
            let near_step = (k > 0 && (levels[k - 1].round() as i32) > cur_l)
                || (k + 1 < m && (levels[k + 1].round() as i32) < cur_l)
                || (k > 1 && (levels[k - 2].round() as i32) > cur_l)
                || (k + 2 < m && (levels[k + 2].round() as i32) < cur_l);
            flows[k] != FlowClass::Calm || near_step
        })
        .collect();

    for k in 0..m {
        if is_wadi {
            break;
        }
        let (px_c, pz_c) = smooth_pts[k];
        let (nx, nz) = normals[k];
        let (tx, tz) = (nz, -nx);
        let lvl = levels[k];
        let lb_c = eff_lb_c_vec[k].max(0.75);
        let rb_c = eff_rb_c_vec[k].max(0.75);
        let sh_here = hs
            .fine_routing_smooth(px_c.floor() as i32, pz_c.floor() as i32)
            .1;
        // Профиль долины как в эталоне 0.5.4.2 (height.rs:756-948):
        // узкая кромка `bank_edge = 2 бл.` на отметке зеркала, мягкая пойма
        // `floodplain_w * w_blocks` с подъёмом на 1 блок, затем склон
        // `wall_slope` (0.5 на равнинах) с плавным возвратом 3D-детализации.
        let bank_h_center = (sh_here - lvl).max(0.0);
        let (fp_w, wall_slope) = if lvl < 100.0 && bank_h_center < 15.0 {
            (3.0_f64, 0.5_f64)
        } else if bank_h_center < 26.0 {
            (1.0, 1.0)
        } else {
            (0.0, 1.5)
        };
        let w_blocks = (left_b[k] + right_b[k]).max(1.0);
        let fp = fp_w * w_blocks;
        let bank_edge = 2.0_f64;
        let reach_blocks = (2.5 * w_blocks + 32.0).max(bank_edge + fp + 12.0);
        let reach_c = reach_blocks / CELL_BLOCKS_F;
        // Асимметрия поворотов: у внешнего берега откос круче.
        let bend_halo =
            flows[k] == FlowClass::Calm && half_nom[k] >= 2.5 && signed_curv[k].abs() > 0.25;
        let curv_halo = signed_curv[k];
        let r_pad = (lb_c.max(rb_c) + reach_c).ceil() as i32 + 1;
        let (ix_c, iz_c) = (px_c.floor() as i32, pz_c.floor() as i32);
        for dz in -r_pad..=r_pad {
            let gz = iz_c + dz;
            for dx in -r_pad..=r_pad {
                let gx = ix_c + dx;
                let (rx, rz) = ((gx as f64 + 0.5) - px_c, (gz as f64 + 0.5) - pz_c);
                let lat = rx * nx + rz * nz;
                let lon = rx * tx + rz * tz;
                let lat_lim = if lat >= 0.0 { lb_c } else { rb_c };
                let lon_lim = 0.5 * (lb_c + rb_c);
                let d_in = ((lat / lat_lim).powi(2) + (lon / lon_lim).powi(2)).sqrt();
                if d_in <= 1.0 {
                    continue;
                }
                // Расстояние от кромки воды в блоках (эллипс станции).
                let d_blocks = (d_in - 1.0) * lat_lim.min(lon_lim) * CELL_BLOCKS_F;
                if d_blocks > reach_blocks {
                    continue;
                }
                let dp = d_blocks - bank_edge;
                let guard_step = guard_step_at[k];
                let bank_level = if guard_step { lvl } else { lvl - 1.0 };
                let bank_base = if guard_step { 1.0 } else { 0.0 };
                let slope_here = if bend_halo && !((lat >= 0.0) == (curv_halo > 0.0)) {
                    wall_slope * 1.35
                } else {
                    wall_slope
                };
                let tgt = if dp <= 0.0 {
                    bank_level
                } else if dp <= fp {
                    let t = (dp / fp.max(1e-6)).clamp(0.0, 1.0);
                    let s = t * t * (3.0 - 2.0 * t);
                    bank_level + (lvl + bank_base - bank_level) * s
                } else {
                    lvl + bank_base + slope_here * (dp - fp)
                };
                // Вес 1 у кромки (полный срез рельефа), к краю радиуса
                // плавно возвращается 3D-детализация.
                let t_out =
                    ((d_blocks - bank_edge) / (reach_blocks - bank_edge).max(1.0)).clamp(0.0, 1.0);
                let w_detail = t_out * t_out * (3.0 - 2.0 * t_out);
                let w = 1.0 - w_detail;
                if w < 0.02 {
                    continue;
                }
                let h_here = hs.fine_h(gx, gz);
                if h_here < SEA_LEVEL || tgt >= h_here - 0.01 {
                    continue;
                }
                halo_map
                    .entry((gx, gz))
                    .and_modify(|e| {
                        if w > e.1 + 1e-6 || ((w - e.1).abs() <= 1e-6 && tgt < e.0) {
                            *e = (tgt, w);
                        }
                    })
                    .or_insert((tgt, w));
            }
        }
    }

    for j in 0..if is_wadi {
        0
    } else {
        pr_cells.len().saturating_sub(1)
    } {
        let (cx_i, cz_i) = pr_cells[j];
        let nxt = pr_cells[j + 1];
        for dz in -4_i32..=4 {
            for dx in -4_i32..=4 {
                let p = (cx_i + dx, cz_i + dz);
                if existing_fine.contains(&p) {
                    river_next.entry(p).or_insert(nxt);
                    if own_water.contains_key(&p) {
                        own_river_next.entry(p).or_insert(nxt);
                    }
                }
            }
        }
    }

    add_ns(&T_WS_HALO, t_halo);

    let mut river_stations: Vec<RiverStation> = Vec::with_capacity(if is_wadi { 0 } else { m });
    if !is_wadi {
        for k in 0..m {
            let (px_c, pz_c) = smooth_pts[k];
            let lvl = levels[k];
            let sh_here = hs
                .fine_routing_smooth(px_c.floor() as i32, pz_c.floor() as i32)
                .1;
            let bank_h_center = (sh_here - lvl).max(0.0);
            let (fp_w, wall_slope) = if lvl < 100.0 && bank_h_center < 15.0 {
                (3.0_f64, 0.5_f64)
            } else if bank_h_center < 26.0 {
                (1.0, 1.0)
            } else {
                (0.0, 1.5)
            };
            let w_blocks = (left_b[k] + right_b[k]).max(1.0);
            let fp = fp_w * w_blocks;
            let reach_blocks = (2.5 * w_blocks + 32.0).max(2.0 + fp + 12.0);
            let (nx, nz) = normals[k];
            let (px, pz) = (px_c * CELL_BLOCKS_F, pz_c * CELL_BLOCKS_F);
            let (sx, sz) = if k + 1 < m {
                (
                    smooth_pts[k + 1].0 * CELL_BLOCKS_F,
                    smooth_pts[k + 1].1 * CELL_BLOCKS_F,
                )
            } else {
                (px, pz)
            };
            river_stations.push(RiverStation {
                px,
                pz,
                sx,
                sz,
                nx,
                nz,
                level: lvl,
                half_l: left_b[k],
                half_r: right_b[k],
                depth: depth_b[k],
                flow: flows[k],
                dry_climate: dry_climate_vec[k],
                curv: signed_curv[k],
                bend_active: flows[k] == FlowClass::Calm
                    && half_nom[k] >= 2.5
                    && signed_curv[k].abs() > 0.25,
                fp_w,
                wall_slope,
                reach_blocks,
                guard_step: guard_step_at[k],
            });
        }
    }

    let river = RoutedRiverWorld {
        pts: smooth_pts,
        levels,
        levels_pre_estuary,
        half_nom,
        left_b,
        right_b,
        discharge: chain.discharge,
    };
    if !is_wadi && reached_ocean && chain.discharge >= 1100.0 {
        carve_delta_branches(
            seed,
            hs,
            &river,
            &mut own_water,
            &mut water_check,
            &mut halo_map,
            &mut existing_fine,
            &mut existing_coarse,
        );
    }
    let mut lake_centers: Vec<(f64, f64)> = Vec::new();
    let river_lakes_count = if !is_wadi && m >= 52 {
        let t_cl = Instant::now();
        let n = carve_world_river_lakes_for_chain(
            seed,
            hs,
            &river,
            &mut own_water,
            &mut water_check,
            &mut halo_map,
            existing_lake_centers,
            &mut lake_centers,
        );
        add_ns(&T_CARVE_LAKES, t_cl);
        n
    } else {
        0
    };
    let mut oxbow_centers: Vec<(f64, f64)> = Vec::new();
    if !is_wadi && m >= 20 {
        carve_world_oxbows_for_chain(
            seed,
            hs,
            &river,
            &mut own_water,
            &mut water_check,
            &mut halo_map,
            existing_oxbow_centers,
            &mut oxbow_centers,
        );
    }

    let (mut min_gx, mut max_gx, mut min_gz, mut max_gz) = (i32::MAX, i32::MIN, i32::MAX, i32::MIN);
    let mut water_cells: Vec<BakedCell> = own_water.into_values().collect();
    water_cells.sort_unstable_by_key(|c| (c.gz, c.gx));
    let mut water_map = HashMap::with_capacity(water_cells.len());
    for (i, c) in water_cells.iter().enumerate() {
        water_map.insert((c.gx, c.gz), i);
        min_gx = min_gx.min(c.gx);
        max_gx = max_gx.max(c.gx);
        min_gz = min_gz.min(c.gz);
        max_gz = max_gz.max(c.gz);
    }
    let mut halo_cells: Vec<HaloCell> = halo_map
        .into_iter()
        .map(|((gx, gz), (t, w))| {
            min_gx = min_gx.min(gx);
            max_gx = max_gx.max(gx);
            min_gz = min_gz.min(gz);
            max_gz = max_gz.max(gz);
            HaloCell {
                gx,
                gz,
                target: t as f32,
                weight: w as f32,
            }
        })
        .collect();
    halo_cells.sort_unstable_by_key(|c| (c.gz, c.gx));
    let mut wadi_cells: Vec<WadiCell> = wadi_map
        .into_iter()
        .map(|((gx, gz), bed)| {
            min_gx = min_gx.min(gx);
            max_gx = max_gx.max(gx);
            min_gz = min_gz.min(gz);
            max_gz = max_gz.max(gz);
            WadiCell {
                gx,
                gz,
                bed,
                island: false,
            }
        })
        .collect();
    for ((gx, gz), top) in island_map {
        min_gx = min_gx.min(gx);
        max_gx = max_gx.max(gx);
        min_gz = min_gz.min(gz);
        max_gz = max_gz.max(gz);
        wadi_cells.push(WadiCell {
            gx,
            gz,
            bed: top as f32,
            island: true,
        });
    }
    wadi_cells.sort_unstable_by_key(|c| (c.gz, c.gx));

    BakedChain {
        min_gx,
        max_gx,
        min_gz,
        max_gz,
        water_cells,
        water_map,
        halo_cells,
        river_next: own_river_next,
        lake_centers,
        oxbow_centers,
        wadi_cells,
        river_lakes_count,
        narrowed_stations,
        total_stations,
        river_stations,
    }
}

struct StubExtension {
    cells: Vec<(i32, i32)>,
    joined_river: bool,
    reached_ocean: bool,
}

/// Расширение сухого обрубка вниз к океану или родительской реке.
fn extend_stub_route(
    seed: i64,
    hs: &mut HeightStore,
    _chain: &RawReach,
    path: &[(i32, i32)],
    existing_fine: &HashSet<(i32, i32)>,
) -> Option<StubExtension> {
    let from = *path.last()?;
    // `hs.fine_h` лениво подгружает страницы сам: не префетчим весь
    // квадрат 210×210 клеток, а считаем только те страницы, куда заходит A*.
    let radius: i32 = 105;

    let mut gscore: HashMap<(i32, i32), f64> = HashMap::new();
    let mut came: HashMap<(i32, i32), (i32, i32)> = HashMap::new();
    let mut closed: HashSet<(i32, i32)> = HashSet::new();
    let mut heap: BinaryHeap<(Reverse<u64>, (i32, i32))> = BinaryHeap::new();
    let h_start = hs.fine_h(from.0, from.1).max(SEA_LEVEL);
    gscore.insert(from, 0.0);
    heap.push((Reverse(0.0_f64.to_bits()), from));
    let mut expanded = 0usize;
    let mut goal: Option<((i32, i32), bool)> = None;
    while let Some((_, u)) = heap.pop() {
        if closed.contains(&u) {
            continue;
        }
        closed.insert(u);
        expanded += 1;
        if expanded > 26000 {
            break;
        }
        if u != from {
            let h = hs.fine_h(u.0, u.1);
            if h < SEA_LEVEL && hs.is_ocean_fine(u.0, u.1) {
                goal = Some((u, false));
                break;
            }
            if existing_fine.contains(&u) {
                goal = Some((u, true));
                break;
            }
        }
        let gu = gscore[&u];
        let hu = hs.fine_h(u.0, u.1).max(SEA_LEVEL);
        let (ru, _su) = hs.fine_routing_smooth(u.0, u.1);
        let hu = hu.max(ru);
        for &(dx, dz, step) in &DIRS8 {
            let v = (u.0 + dx, u.1 + dz);
            if closed.contains(&v) || (v.0 - from.0).abs() > radius || (v.1 - from.1).abs() > radius
            {
                continue;
            }
            let hv_raw = hs.fine_h(v.0, v.1);
            if hv_raw < SEA_LEVEL && !(existing_fine.contains(&v) || hs.is_ocean_fine(v.0, v.1)) {
                continue;
            }
            let (rv, sv) = hs.fine_routing_smooth(v.0, v.1);
            let hv = hv_raw.max(SEA_LEVEL).max(rv);
            let climb = (hv - hu).max(0.0);
            let rel = rv - sv;
            let ridge = rel.max(0.0);
            let valley_discount = (-rel).clamp(0.0, 4.0) * 0.16;
            let flatness = (1.0 - (rv - sv).abs() / 2.5).clamp(0.0, 1.0);
            let meander = (0.35 + 0.85 * flatness)
                * meander_field(
                    seed,
                    f64::from(v.0) * CELL_BLOCKS_F,
                    f64::from(v.1) * CELL_BLOCKS_F,
                );
            let over_src = (hv - h_start).max(0.0);
            // Разрешаем прорезать короткие невысокие перемычки (до 5 блоков)
            // на пути к океану или главной реке без заградительного штрафа.
            let (over_lin, over_quad) = if over_src <= 5.0 {
                (OVER_SOURCE_PENALTY * 0.25, OVER_SOURCE_QUAD * 0.15)
            } else {
                (OVER_SOURCE_PENALTY, OVER_SOURCE_QUAD)
            };
            let climb_pen = if over_src <= 5.0 {
                UP_PENALTY * 0.5
            } else {
                UP_PENALTY
            };
            let base = (1.0 - valley_discount).max(MIN_STEP_COST);
            let cost = step
                * (base
                    + meander
                    + climb_pen * climb
                    + RIDGE_PENALTY * ridge
                    + over_lin * over_src
                    + over_quad * over_src * over_src.min(25.0));
            let ng = gu + cost;
            if ng < *gscore.get(&v).unwrap_or(&f64::INFINITY) {
                gscore.insert(v, ng);
                came.insert(v, u);
                heap.push((Reverse(ng.to_bits()), v));
            }
        }
    }
    let (goal_cell, joined_river) = goal?;
    let mut cells = Vec::new();
    let mut cur = goal_cell;
    while cur != from {
        cells.push(cur);
        cur = *came.get(&cur)?;
    }
    cells.reverse();
    if cells.is_empty() {
        return None;
    }
    Some(StubExtension {
        cells,
        joined_river,
        reached_ocean: !joined_river,
    })
}

#[allow(clippy::too_many_arguments)]
fn carve_delta_branches(
    seed: i64,
    hs: &mut HeightStore,
    r: &RoutedRiverWorld,
    own_water: &mut HashMap<(i32, i32), BakedCell>,
    water_check: &mut HashMap<(i32, i32), BakedCell>,
    halo_map: &mut HashMap<(i32, i32), (f64, f64)>,
    existing_fine: &mut HashSet<(i32, i32)>,
    existing_coarse: &mut HashSet<(i32, i32)>,
) {
    let m = r.pts.len();
    if m < 12 {
        return;
    }
    let mut arc = vec![0.0_f64; m];
    for i in 1..m {
        let dx = r.pts[i].0 - r.pts[i - 1].0;
        let dz = r.pts[i].1 - r.pts[i - 1].1;
        arc[i] = arc[i - 1] + (dx * dx + dz * dz).sqrt() * CELL_BLOCKS_F;
    }
    let total_len = *arc.last().unwrap_or(&0.0);
    if total_len < 90.0 {
        return;
    }
    let find_by_arc = |target: f64| -> usize {
        match arc.binary_search_by(|v| v.partial_cmp(&target).unwrap_or(std::cmp::Ordering::Equal))
        {
            Ok(i) => i,
            Err(i) => i.min(m - 1),
        }
    };
    let k80 = find_by_arc((total_len - 80.0).max(0.0));
    let slope80 = ((r.levels_pre_estuary[k80] - r.levels_pre_estuary[m - 1]) / 80.0).max(0.0);
    if slope80 >= 0.015 {
        return;
    }
    let mouth = r.pts[m - 1];
    let seed_hash = value_noise_2d(
        seed,
        mouth.0 * CELL_BLOCKS_F + 19.0,
        mouth.1 * CELL_BLOCKS_F - 43.0,
        37.0,
    );
    let num_arms = if seed_hash > 0.45 { 2 } else { 1 };
    let start_dist = 60.0 + 40.0 * seed_hash;
    let k_start = find_by_arc((total_len - start_dist).max(0.0));
    if k_start + 3 >= m {
        return;
    }
    let tx = r.pts[k_start + 3].0 - r.pts[k_start].0;
    let tz = r.pts[k_start + 3].1 - r.pts[k_start].1;
    let tlen = (tx * tx + tz * tz).sqrt().max(1e-6);
    let (tx, tz) = (tx / tlen, tz / tlen);
    let start_lvl = r.levels[k_start].max(SEA_LEVEL);
    let main_half = 0.5 * (r.left_b[k_start] + r.right_b[k_start]);
    let main_depth = 0.5 * (r.levels[k_start] - (r.levels[k_start] - 5.0)).max(1.5);

    for arm in 0..num_arms {
        let sign = if num_arms == 1 {
            if seed_hash > 0.22 { 1.0 } else { -1.0 }
        } else if arm == 0 {
            1.0
        } else {
            -1.0
        };
        let ang_deg = 20.0
            + 10.0
                * value_noise_2d(
                    seed,
                    mouth.0 * CELL_BLOCKS_F + arm as f64 * 97.0,
                    mouth.1 * CELL_BLOCKS_F + 31.0,
                    23.0,
                );
        let ang = sign * ang_deg.to_radians();
        let (sa, ca) = (ang.sin(), ang.cos());
        let mut dir = (tx * ca - tz * sa, tx * sa + tz * ca);
        let mut pos = r.pts[k_start];
        let factor = 0.35
            + 0.20
                * value_noise_2d(
                    seed,
                    pos.0 * CELL_BLOCKS_F + 7.0 * arm as f64,
                    pos.1 * CELL_BLOCKS_F - 11.0,
                    29.0,
                );
        let half_w = (main_half * factor).clamp(1.2, (main_half * 0.55).max(1.2));

        let mut branch_cells: HashMap<(i32, i32), BakedCell> = HashMap::new();
        let mut branch_halo: HashMap<(i32, i32), (f64, f64)> = HashMap::new();
        let mut branch_fine: HashSet<(i32, i32)> = HashSet::new();
        let max_steps = 95usize;
        let mut reached_sea = false;
        let mut valid_steps = 0usize;
        for step_i in 0..max_steps {
            let npos = (pos.0 + dir.0 * 1.0, pos.1 + dir.1 * 1.0);
            let gx = npos.0.floor() as i32;
            let gz = npos.1.floor() as i32;
            let h = hs.fine_h(gx, gz);
            if h < SEA_LEVEL && hs.is_ocean_fine(gx, gz) {
                reached_sea = true;
                break;
            }
            if h > start_lvl + 16.0 {
                break;
            }
            pos = npos;
            valid_steps += 1;
            let t = ((step_i as f64 + 1.0) / 95.0).clamp(0.0, 1.0);
            let sstep = t * t * (3.0 - 2.0 * t);
            let lvl = start_lvl + (SEA_LEVEL - start_lvl) * sstep;
            let depth = (main_depth * 0.8 * (1.0 - 0.5 * sstep)).clamp(1.2, 4.5);

            let pad = half_w.ceil() as i32 + 1;
            let cx = pos.0.floor() as i32;
            let cz = pos.1.floor() as i32;
            for dz in -pad..=pad {
                for dx in -pad..=pad {
                    let (qx, qz) = (cx + dx, cz + dz);
                    let (rx, rz) = (qx as f64 + 0.5 - pos.0, qz as f64 + 0.5 - pos.1);
                    let d = (rx * rx + rz * rz).sqrt();
                    if d > half_w / CELL_BLOCKS_F {
                        continue;
                    }
                    let qh = hs.fine_h(qx, qz);
                    if qh < SEA_LEVEL {
                        continue;
                    }
                    let d_norm = (d * CELL_BLOCKS_F / half_w).clamp(0.0, 1.0);
                    let depth_here = (depth * (0.25 + 0.75 * (1.0 - d_norm * d_norm))).max(1.0);
                    let (bed_mat, shore_mat) =
                        river_materials(seed, qx, qz, lvl, FlowClass::Calm, false);
                    insert_river_water(
                        &mut branch_cells,
                        qx,
                        qz,
                        lvl,
                        depth_here,
                        qh,
                        FlowClass::Calm,
                        bed_mat,
                        shore_mat,
                    );
                    branch_fine.insert((qx, qz));
                    for (ox, oz) in [(-1, 0), (1, 0), (0, -1), (0, 1)] {
                        let nx = qx + ox;
                        let nz = qz + oz;
                        let nrx = nx as f64 + 0.5 - pos.0;
                        let nrz = nz as f64 + 0.5 - pos.1;
                        let nd = (nrx * nrx + nrz * nrz).sqrt() * CELL_BLOCKS_F;
                        if nd > half_w && nd <= half_w + 2.5 && hs.fine_h(nx, nz) >= SEA_LEVEL {
                            let w = (1.0 - (nd - half_w) / 2.5).clamp(0.0, 1.0).powf(2.0);
                            let tgt = lvl + 0.8 + (nd - half_w) * 0.9;
                            branch_halo
                                .entry((nx, nz))
                                .and_modify(|e| {
                                    if w > e.1 {
                                        *e = (tgt, w);
                                    }
                                })
                                .or_insert((tgt, w));
                        }
                    }
                }
            }
            // Плавное наведение вниз по рельефу.
            let gx0 = pos.0.floor() as i32;
            let gz0 = pos.1.floor() as i32;
            let hx = hs.fine_h(gx0 + 1, gz0) - hs.fine_h(gx0 - 1, gz0);
            let hz = hs.fine_h(gx0, gz0 + 1) - hs.fine_h(gx0, gz0 - 1);
            let steer = 0.10;
            let ndx = dir.0 - steer * hx;
            let ndz = dir.1 - steer * hz;
            let nl = (ndx * ndx + ndz * ndz).sqrt().max(1e-6);
            dir = (
                dir.0 * 0.55 + (ndx / nl) * 0.45,
                dir.1 * 0.55 + (ndz / nl) * 0.45,
            );
            let dl = (dir.0 * dir.0 + dir.1 * dir.1).sqrt().max(1e-6);
            dir = (dir.0 / dl, dir.1 / dl);
        }
        if valid_steps < 18 || (!reached_sea && valid_steps < 30) {
            continue;
        }
        for (k, c) in branch_cells {
            own_water.insert(k, c);
            water_check.insert(k, c);
        }
        for (k, (t, w)) in branch_halo {
            halo_map
                .entry(k)
                .and_modify(|e| {
                    if w > e.1 {
                        *e = (t, w);
                    }
                })
                .or_insert((t, w));
        }
        for (qx, qz) in branch_fine {
            existing_fine.insert((qx, qz));
            existing_coarse.insert((qx.div_euclid(COARSE_MULT), qz.div_euclid(COARSE_MULT)));
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn carve_world_oxbows_for_chain(
    seed: i64,
    hs: &mut HeightStore,
    r: &RoutedRiverWorld,
    own_water: &mut HashMap<(i32, i32), BakedCell>,
    water_map: &mut HashMap<(i32, i32), BakedCell>,
    halo_map: &mut HashMap<(i32, i32), (f64, f64)>,
    existing_oxbow_centers: &[(f64, f64)],
    oxbow_centers_out: &mut Vec<(f64, f64)>,
) {
    let m = r.pts.len();
    if m < 20 {
        return;
    }
    let mut arc = vec![0.0_f64; m];
    for i in 1..m {
        let dx = r.pts[i].0 - r.pts[i - 1].0;
        let dz = r.pts[i].1 - r.pts[i - 1].1;
        arc[i] = arc[i - 1] + (dx * dx + dz * dz).sqrt() * CELL_BLOCKS_F;
    }
    let total_len = *arc.last().unwrap_or(&0.0);
    if total_len < 120.0 {
        return;
    }
    let find_by_arc = |target: f64| -> usize {
        match arc.binary_search_by(|v| v.partial_cmp(&target).unwrap_or(std::cmp::Ordering::Equal))
        {
            Ok(i) => i,
            Err(i) => i.min(m - 1),
        }
    };
    let mut normals = Vec::with_capacity(m);
    for k in 0..m {
        let (k0, k1) = (k.saturating_sub(2), (k + 2).min(m - 1));
        let (tx, tz) = (r.pts[k1].0 - r.pts[k0].0, r.pts[k1].1 - r.pts[k0].1);
        let tl = (tx * tx + tz * tz).sqrt().max(1e-6);
        normals.push((-tz / tl, tx / tl));
    }
    let mut last_s = -1e9_f64;
    let mut s = 48.0_f64;
    while s + 48.0 < total_len {
        if s - last_s < 240.0 {
            s += 8.0;
            continue;
        }
        let k_mid = find_by_arc(s);
        if k_mid < 8 || k_mid + 8 >= m {
            s += 8.0;
            continue;
        }
        let lvl = r.levels[k_mid];
        if lvl <= SEA_LEVEL + 1.5 || r.half_nom[k_mid] < 3.0 {
            s += 8.0;
            continue;
        }
        let k_lo = find_by_arc((s - 32.0).max(0.0));
        let k_hi = find_by_arc((s + 32.0).min(total_len));
        let slope = ((r.levels[k_lo] - r.levels[k_hi]).max(0.0)) / 64.0;
        if slope > 0.02 {
            s += 8.0;
            continue;
        }
        let k_back = k_mid.saturating_sub(20);
        let k_fwd = (k_mid + 20).min(m - 1);
        let (t0x, t0z) = (
            r.pts[k_mid].0 - r.pts[k_back].0,
            r.pts[k_mid].1 - r.pts[k_back].1,
        );
        let (t1x, t1z) = (
            r.pts[k_fwd].0 - r.pts[k_mid].0,
            r.pts[k_fwd].1 - r.pts[k_mid].1,
        );
        let l0 = (t0x * t0x + t0z * t0z).sqrt().max(1e-6);
        let l1 = (t1x * t1x + t1z * t1z).sqrt().max(1e-6);
        let (t0x, t0z) = (t0x / l0, t0z / l0);
        let (t1x, t1z) = (t1x / l1, t1z / l1);
        let cross = t0x * t1z - t0z * t1x;
        let dot = (t0x * t1x + t0z * t1z).clamp(-1.0, 1.0);
        let angle = cross.abs().atan2(dot).abs();
        if angle < 0.16 {
            s += 8.0;
            continue;
        }
        let inner_sign = if cross > 0.0 { 1.0 } else { -1.0 };
        let (px, pz) = r.pts[k_mid];
        if existing_oxbow_centers
            .iter()
            .any(|&(cx, cz)| (px - cx).powi(2) + (pz - cz).powi(2) < 120.0 * 120.0)
        {
            s += 8.0;
            continue;
        }

        // Дуга старицы: ±48 блоков вдоль русла (в индексах плотной кривой).
        let k_a = find_by_arc((s - 48.0).max(0.0));
        let k_b = find_by_arc((s + 48.0).min(total_len));
        let mut min_gx = i32::MAX;
        let mut max_gx = i32::MIN;
        let mut min_gz = i32::MAX;
        let mut max_gz = i32::MIN;
        for k in k_a..=k_b {
            min_gx = min_gx.min(r.pts[k].0.floor() as i32);
            max_gx = max_gx.max(r.pts[k].0.ceil() as i32);
            min_gz = min_gz.min(r.pts[k].1.floor() as i32);
            max_gz = max_gz.max(r.pts[k].1.ceil() as i32);
        }
        let pad = 12i32;
        let bx0 = min_gx - pad;
        let bx1 = max_gx + pad;
        let bz0 = min_gz - pad;
        let bz1 = max_gz + pad;
        let (bw, bh) = ((bx1 - bx0 + 1) as usize, (bz1 - bz0 + 1) as usize);
        let bn = bw * bh;
        let mut loc_h = vec![SEA_LEVEL; bn];
        {
            let mut pages = BTreeSet::new();
            add_fine_pages_for_box(&mut pages, bx0, bz0, bx1, bz1);
            hs.prefetch_fine_pages(pages);
        }
        for gz in bz0..=bz1 {
            for gx in bx0..=bx1 {
                loc_h[(gz - bz0) as usize * bw + (gx - bx0) as usize] = hs.fine_h(gx, gz);
            }
        }
        let arc_start = arc[k_a];
        let arc_end = arc[k_b];
        let arc_span = (arc_end - arc_start).max(1.0);
        let ox_w_cells = 2.0 + 1.2 * value_noise_2d(seed, px * 2.0 + 77.0, pz * 2.0 - 19.0, 31.0);
        let mut cand = vec![false; bn];
        let seed_li: Option<usize> = None;
        let mut seed_rank: Option<(usize, usize)> = None;
        for gz in bz0..=bz1 {
            for gx in bx0..=bx1 {
                let li = (gz - bz0) as usize * bw + (gx - bx0) as usize;
                let h = loc_h[li];
                if h < SEA_LEVEL || (h - lvl).abs() > 2.2 || water_map.contains_key(&(gx, gz)) {
                    continue;
                }
                let (fx, fz) = (gx as f64 + 0.5, gz as f64 + 0.5);
                let (mut best_d2, mut best_k) = (f64::INFINITY, k_a);
                let mut k = k_a;
                while k <= k_b {
                    let d2 = (fx - r.pts[k].0).powi(2) + (fz - r.pts[k].1).powi(2);
                    if d2 < best_d2 {
                        best_d2 = d2;
                        best_k = k;
                    }
                    k += 1;
                }
                let (rx, rz) = (fx - r.pts[best_k].0, fz - r.pts[best_k].1);
                let (nx, nz) = normals[best_k];
                let lat = rx * nx + rz * nz;
                if lat * inner_sign <= 0.0 {
                    continue;
                }
                let d_spine = best_d2.sqrt();
                let half_c = 0.5 * (r.left_b[best_k] + r.right_b[best_k]) / CELL_BLOCKS_F;
                let off = d_spine - half_c;
                if off < 1.1 || off > 1.1 + ox_w_cells {
                    continue;
                }
                let t = ((arc[best_k] - arc_start) / arc_span).clamp(0.0, 1.0);
                let taper = (std::f64::consts::PI * t).sin().max(0.0).powf(0.8);
                if off - 1.1 > ox_w_cells * taper {
                    continue;
                }
                cand[li] = true;
                let dk = best_k.abs_diff(k_mid);
                if off >= 1.0 && seed_rank.is_none_or(|(best_dk, _)| dk < best_dk) {
                    seed_rank = Some((dk, li));
                }
            }
        }
        let seed_li = seed_li.or_else(|| seed_rank.map(|(_, li)| li));
        let Some(seed_li) = seed_li else {
            s += 8.0;
            continue;
        };
        if !cand[seed_li] {
            s += 8.0;
            continue;
        }
        // Компонента связности вокруг seed.
        let mut comp = vec![seed_li];
        let mut vis = vec![false; bn];
        vis[seed_li] = true;
        let mut head = 0;
        while head < comp.len() {
            let cur = comp[head];
            head += 1;
            let (lx, lz) = ((cur % bw) as i32, (cur / bw) as i32);
            for (dx, dz) in [(-1, 0), (1, 0), (0, -1), (0, 1)] {
                let (nlx, nlz) = (lx + dx, lz + dz);
                if nlx < 0 || nlz < 0 || nlx >= bw as i32 || nlz >= bh as i32 {
                    continue;
                }
                let nli = nlz as usize * bw + nlx as usize;
                if cand[nli] && !vis[nli] {
                    vis[nli] = true;
                    comp.push(nli);
                }
            }
        }
        if comp.len() < 16 {
            s += 8.0;
            continue;
        }
        let mut in_ox = vec![false; bn];
        for &c in &comp {
            in_ox[c] = true;
        }
        // Защита от протечек: убираем кромку с крутым/низким сухим соседом.
        let mut changed = true;
        while changed {
            changed = false;
            let snapshot = comp.clone();
            for &c in &snapshot {
                if !in_ox[c] {
                    continue;
                }
                let (lx, lz) = ((c % bw) as i32, (c / bw) as i32);
                let (gx, gz) = (bx0 + lx, bz0 + lz);
                let mut bad = false;
                for (dx, dz) in [(-1, 0), (1, 0), (0, -1), (0, 1)] {
                    let (nlx, nlz) = (lx + dx, lz + dz);
                    if nlx < 0 || nlz < 0 || nlx >= bw as i32 || nlz >= bh as i32 {
                        bad = true;
                        break;
                    }
                    let nli = nlz as usize * bw + nlx as usize;
                    if in_ox[nli] {
                        continue;
                    }
                    if let Some(wc) = water_map.get(&(gx + dx, gz + dz)) {
                        if f64::from(wc.level) < lvl - 1.5 {
                            bad = true;
                            break;
                        }
                    } else if loc_h[nli] < SEA_LEVEL || loc_h[nli] < lvl - 1.5 {
                        bad = true;
                        break;
                    }
                }
                if bad {
                    in_ox[c] = false;
                    changed = true;
                }
            }
        }
        comp.retain(|&c| in_ox[c]);
        if comp.len() < 14 {
            s += 8.0;
            continue;
        }
        // Прорезь старицы и мягкая кромка.
        let mut ring: HashMap<(i32, i32), f64> = HashMap::new();
        for &c in &comp {
            let (lx, lz) = ((c % bw) as i32, (c / bw) as i32);
            let (gx, gz) = (bx0 + lx, bz0 + lz);
            let h = loc_h[c];
            let depth = 1.5
                + 1.5 * value_noise_2d(seed, gx as f64 * 2.0 + 41.0, gz as f64 * 2.0 - 67.0, 17.0);
            let target_bed = (lvl - depth).min(h);
            insert_lake_water(
                own_water,
                gx,
                gz,
                lvl,
                target_bed,
                SurfaceKind::Lake,
                WaterBody::Oxbow,
                BedMaterial::Clay,
                BedMaterial::Sand,
            );
            insert_lake_water(
                water_map,
                gx,
                gz,
                lvl,
                target_bed,
                SurfaceKind::Lake,
                WaterBody::Oxbow,
                BedMaterial::Clay,
                BedMaterial::Sand,
            );
            for (dx, dz) in [(-1, 0), (1, 0), (0, -1), (0, 1)] {
                let nx = gx + dx;
                let nz = gz + dz;
                if !in_ox[(nz - bz0) as usize * bw + (nx - bx0) as usize] {
                    ring.insert((nx, nz), 1.0);
                }
            }
        }
        for ((gx, gz), _) in ring {
            if water_map.contains_key(&(gx, gz)) {
                continue;
            }
            let h = hs.fine_h(gx, gz);
            if h < SEA_LEVEL {
                continue;
            }
            halo_map
                .entry((gx, gz))
                .and_modify(|e| {
                    let w = 0.65_f64;
                    if w > e.1 {
                        *e = (lvl + 0.9, w);
                    }
                })
                .or_insert((lvl + 0.9, 0.65));
            for (dx, dz) in [(-1, 0), (1, 0), (0, -1), (0, 1)] {
                let nx = gx + dx;
                let nz = gz + dz;
                if water_map.contains_key(&(nx, nz)) || !water_map.contains_key(&(gx, gz)) {
                    // только внешний контур: не трогаем уже добавленные
                }
                let nh = hs.fine_h(nx, nz);
                if nh >= SEA_LEVEL && !water_map.contains_key(&(nx, nz)) {
                    halo_map
                        .entry((nx, nz))
                        .and_modify(|e| {
                            if 0.25 > e.1 {
                                *e = (lvl + 1.6, 0.25);
                            }
                        })
                        .or_insert((lvl + 1.6, 0.25));
                }
            }
        }
        oxbow_centers_out.push((px, pz));
        last_s = s;
        s += 8.0;
    }
}

/// Резкий уступ: падение >= 4 блоков на коротком участке (~6 блоков) с
/// настоящим скачком внутри (>= `LEDGE_STEP` блока между соседними
/// станциями). Ровный крутой склон без скачка уступом не считается —
/// он остаётся пандусом (Rapid/Cascade по уклону).
const LEDGE_MIN_DROP: f64 = 4.0;
/// Длина окна поиска уступа в станциях (~6 блоков русла).
const LEDGE_SPAN: usize = 7;
/// Скачок между соседними станциями, отличающий стену от склона.
const LEDGE_STEP: f64 = 1.15;
/// Очень большой перепад, который разбивается на 2–3 уступа (каскад).
const LEDGE_SPLIT_DROP: f64 = 12.0;

/// Полуокно заполнения узких провалов `raw` в станциях (~0.8 бл./станция):
/// локальная яма шириной до ~3.2 блока не ныряет водой в колодец.
const LEVEL_DIP_RADIUS: usize = 4;
/// Предельная глубина заполнения провала (<= герметизируемого MAX_BANK_SEAL).
const LEVEL_DIP_FILL_MAX: f64 = 1.5;
/// Предельный врез ниже рельефа на крутых подъёмах.
/// Согласован с `CLEAR_ABOVE` в `water.rs`.
const LEVEL_MAX_CUT: f64 = 9.0;
/// Запас берегового калибра: уровень может стоять выше ближнего кольца
/// сухого рельефа не больше чем на эту величину, иначе протечка.
const LEVEL_EDGE_MARGIN: f64 = 1.5;
/// Допуск удержания плоского плёса на спокойных равнинах над `levels[k]`,
/// пока берега остаются герметизируемыми (<= MAX_BANK_SEAL - BANK_MARGIN).
const POOL_OVER_TOL: f64 = 0.75;

/// Склеивает спокойные равнинные участки в длинные плоские плёсы с целым
/// уровнем `L`, сохраняя строгую монотонность и замороженные водопады.
/// При `keep_above_sea = true` не схлопывает внутриматериковую реку
/// с `raw >= 63.5` до `SEA_LEVEL = 63.0` (63.0 — только для устья).
fn flatten_to_pools(levels: &mut [f64], frozen: &[bool], keep_above_sea: bool) {
    let m = levels.len();
    if m == 0 {
        return;
    }
    let min_l = if keep_above_sea {
        SEA_LEVEL + 1.0
    } else {
        SEA_LEVEL
    };
    let mut pool_l = levels[0].floor();
    if keep_above_sea && levels[0] >= SEA_LEVEL + 0.4 {
        pool_l = pool_l.max(min_l);
    }
    for k in 0..m {
        if frozen[k] {
            if k > 0 && levels[k] > levels[k - 1] {
                levels[k] = levels[k - 1];
            }
            if keep_above_sea && levels[k] >= SEA_LEVEL + 0.4 {
                levels[k] = levels[k].max(min_l);
            }
            pool_l = levels[k].floor();
            if keep_above_sea && levels[k] >= SEA_LEVEL + 0.4 {
                pool_l = pool_l.max(min_l);
            }
            continue;
        }
        let raw_k = levels[k];
        // Если река резко ушла вниз, не тянем высокий плёс над ямой.
        if raw_k < pool_l - POOL_OVER_TOL {
            let mut next_l = (raw_k + 0.4).floor();
            if keep_above_sea && raw_k >= SEA_LEVEL + 0.4 {
                next_l = next_l.max(min_l);
            }
            pool_l = next_l.min(pool_l - 1.0);
            if keep_above_sea && raw_k >= SEA_LEVEL + 0.4 {
                pool_l = pool_l.max(min_l);
            }
        }
        let target = if k > 0 {
            pool_l.min(levels[k - 1])
        } else {
            pool_l
        };
        levels[k] = target;
        pool_l = target.floor();
    }
}

fn compute_river_levels(raw_levels: &[f64], snapped_level: Option<f64>) -> Vec<f64> {
    let m = raw_levels.len();
    if m == 0 {
        return Vec::new();
    }
    // Проход 0: заполнение узких провалов. Точка поднимается до
    // `min(max слева, max справа)` только если ОБЕ стороны окна выше —
    // монотонные спуски (водопады, склоны) не трогаются.
    let filled = {
        let r = LEVEL_DIP_RADIUS;
        let side_max = |k: usize, from: usize, to: usize| -> f64 {
            let lo = k.saturating_sub(from);
            let hi = (k + to).min(m - 1);
            raw_levels[lo..=hi]
                .iter()
                .copied()
                .fold(f64::NEG_INFINITY, f64::max)
        };
        (0..m)
            .map(|k| {
                let rim = side_max(k, r, 0).min(side_max(k, 0, r));
                let fill = (rim - raw_levels[k]).clamp(0.0, LEVEL_DIP_FILL_MAX);
                raw_levels[k] + fill
            })
            .collect::<Vec<f64>>()
    };
    let cap_at = |k: usize| -> f64 {
        if k + 10 >= m {
            snapped_level.map_or(filled[k], |sl| filled[k].max(sl))
        } else {
            filled[k]
        }
    };

    // Проход 1: строго монотонная трасса вниз по течению (`trace[k] <= trace[k-1]`).
    let trace = {
        let mut trace = vec![0.0_f64; m];
        trace[0] = cap_at(0);
        for k in 1..m {
            trace[k] = trace[k - 1].min(cap_at(k));
        }
        trace
    };
    let mut levels = trace.clone();

    // Проход 2: найти и заморозить резкие уступы, чтобы сглаживание не
    // размазывало водопады в пандусы. Очень большие перепады разбиваются
    // на 2–3 ступени (каскад).
    let mut frozen = vec![false; m];
    let mut a = 0_usize;
    while a + 1 < m {
        let b = (a + LEDGE_SPAN).min(m - 1);
        let drop = filled[a] - filled[b];
        if drop >= LEDGE_MIN_DROP {
            let mut step_max = 0.0_f64;
            for t in a..b {
                step_max = step_max.max(filled[t] - filled[t + 1]);
            }
            if step_max >= LEDGE_STEP {
                let span = b - a;
                if drop >= LEDGE_SPLIT_DROP && span >= 3 {
                    let n = ((drop / 6.0).ceil() as usize).clamp(2, 3).max(2);
                    for t in a..=b {
                        let u = (t - a) as f64 / span as f64;
                        let q = (u * n as f64).ceil().min(n as f64);
                        let stair = filled[a] - drop * q / n as f64;
                        levels[t] = stair.min(cap_at(t)).min(trace[t]);
                        frozen[t] = true;
                    }
                } else {
                    for t in a..=b {
                        levels[t] = trace[t].min(cap_at(t));
                        frozen[t] = true;
                    }
                }
                a = b + 1;
                continue;
            }
        }
        a += 1;
    }

    // Проход 3: мягкое сглаживание со строгим монотонным клампом,
    // не трогающее замороженные уступы.
    for _ in 0..4 {
        let prev = levels.clone();
        for k in 1..(m.saturating_sub(1)) {
            if frozen[k] {
                if levels[k] > levels[k - 1] {
                    levels[k] = levels[k - 1];
                }
                continue;
            }
            let avg = 0.25 * prev[k - 1] + 0.5 * prev[k] + 0.25 * prev[k + 1];
            levels[k] = avg.min(cap_at(k)).min(levels[k - 1]);
        }
        if m >= 2 && levels[m - 1] > levels[m - 2] {
            levels[m - 1] = levels[m - 2];
        }
    }

    // Проход 4: длинные плоские плёсы на равнинах вместо «лесенки» по 1 бл.
    flatten_to_pools(&mut levels, &frozen, true);

    levels
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn monotonic_levels_preserve_sharp_ledges() {
        // Ровное русло на 70, на станции 21 резкий уступ до 60: кромка
        // водопада должна остаться резкой, а не размазаться в пандус.
        let raw = {
            let mut raw = vec![70.0_f64; 40];
            for v in raw.iter_mut().skip(21) {
                *v = 60.0;
            }
            raw
        };
        let levels = compute_river_levels(&raw, None);
        assert!((levels[19] - 70.0).abs() < 1e-9, "{:?}", &levels[15..25]);
        assert!((levels[20] - 70.0).abs() < 1e-9, "{:?}", &levels[15..25]);
        assert!(levels[21] <= 60.0 + 1e-9, "{:?}", &levels[15..25]);
        assert!(levels[22] <= 60.0 + 1e-9);
        // Монотонность вниз по течению.
        for k in 1..levels.len() {
            assert!(levels[k] <= levels[k - 1] + 1e-9);
        }
    }

    #[test]
    fn monotonic_levels_split_huge_drops_into_cascade() {
        // Перепад 50 блоков на коротком участке: 2–3 уступа (каскад),
        // не один обрыв и не пандус.
        let raw = vec![80.0_f64, 80.0, 80.0, 55.0, 30.0, 30.0, 30.0];
        let levels = compute_river_levels(&raw, None);
        assert!((levels[0] - 80.0).abs() < 1e-9);
        // Ступени: не меньше двух реальных перепадов > 5 блоков.
        let steps = levels.windows(2).filter(|w| w[0] - w[1] > 5.0).count();
        assert!((2..=3).contains(&steps), "steps={steps}, levels={levels:?}");
        for k in 1..levels.len() {
            assert!(levels[k] <= levels[k - 1] + 1e-9);
        }
    }

    #[test]
    fn monotonic_levels_smooth_gentle_slopes() {
        // Ровный крутой склон без скачка: пандус остаётся плавным,
        // водопад из него не выдумывается.
        let raw: Vec<f64> = (0..60).map(|k| 90.0 - 0.4 * k as f64).collect();
        let levels = compute_river_levels(&raw, None);
        for k in 1..levels.len() {
            let step = levels[k - 1] - levels[k];
            assert!((-1e-9..3.0).contains(&step), "step={step} at {k}");
        }
    }

    #[test]
    fn levels_follow_flat_plateau_after_local_bowl() {
        // Строгая монотонность: локальная чаша до плато не даёт воде
        // подниматься вверх по течению (`levels[k] <= levels[k - 1]`).
        // Защита от траншей 6+ блоков теперь обеспечивается робастным
        // 20-м перцентилем в `raw_levels` и роутингом.
        let mut raw = vec![70.5_f64; 80];
        for v in raw.iter_mut().take(40).skip(20) {
            *v = 63.0;
        }
        let levels = compute_river_levels(&raw, None);
        for k in 1..levels.len() {
            assert!(
                levels[k] <= levels[k - 1] + 1e-9,
                "подъём уровня на {k}: {} -> {}",
                levels[k - 1],
                levels[k]
            );
        }
        assert!(levels[0] >= 70.0 - 1e-9);
        assert!(levels[79] <= 64.5 + 1e-9, "levels[79]={}", levels[79]);
    }

    #[test]
    fn levels_fill_narrow_dips_without_wells() {
        // Одиночная микровпадина на 1–2 станции: уровень поднимается над
        // дном лишь на герметизируемую глубину (<= LEVEL_DIP_FILL_MAX) —
        // не перехлёстывает соседние сухие клетки и не даёт протечек,
        // но и не ныряет полноразмерным колодцем на дно шума.
        let mut raw = vec![70.0_f64; 40];
        raw[20] = 62.5;
        raw[21] = 62.5;
        let levels = compute_river_levels(&raw, None);
        let min_lvl = levels.iter().copied().fold(f64::INFINITY, f64::min);
        assert!(
            (62.0..=(62.5 + LEVEL_DIP_FILL_MAX + 1.0)).contains(&min_lvl),
            "уровень в микровпадине {min_lvl:.2}: колодец или протечка"
        );
        // Вдали от провала уровень остаётся у рельефа.
        assert!((levels[5] - 70.0).abs() < 1e-9);
    }

    #[test]
    fn levels_cut_in_steep_climb_is_bounded() {
        // Строгая монотонность: на подъёме вода не лезет вверх по течению,
        // а остаётся на уровне начала подъёма (плоским плёсом).
        let raw: Vec<f64> = (0..200).map(|k| 70.0 + 0.5 * k as f64).collect();
        let levels = compute_river_levels(&raw, None);
        for k in 1..levels.len() {
            assert!(
                levels[k] <= levels[k - 1] + 1e-9,
                "подъём уровня на {k}: {} -> {}",
                levels[k - 1],
                levels[k]
            );
        }
        assert!((levels[0] - 70.0).abs() < 1e-9);
        assert!((levels[199] - 70.0).abs() < 1e-9);
    }

    #[test]
    fn levels_snap_tail_to_joined_river() {
        // Строгая монотонность сохраняется даже при более высоком уровне
        // реки-приёмника (`max(level)` на клетке слияния).
        let raw = vec![70.0_f64; 60];
        let levels = compute_river_levels(&raw, Some(84.9));
        assert!((levels[20] - 70.0).abs() < 1e-9);
        for k in 1..levels.len() {
            assert!(
                levels[k] <= levels[k - 1] + 1e-9,
                "подъём уровня на {k}: {} -> {}",
                levels[k - 1],
                levels[k]
            );
        }
        assert!(levels[55] <= 70.0 + 1e-9, "хвост взлетел: {}", levels[55]);
    }

    #[test]
    fn levels_form_long_flat_pools_on_gentle_slope() {
        // Пологий склон (0.1 бл/станция): вода должна держаться длинными
        // целыми плёсами без дрожания и строго монотонно спускаться.
        let raw: Vec<f64> = (0..80).map(|k| 75.0 - 0.1 * k as f64).collect();
        let levels = compute_river_levels(&raw, None);
        let steps = levels
            .windows(2)
            .filter(|w| (w[0] - w[1]).abs() > 1e-9)
            .count();
        assert!(
            steps <= 10,
            "слишком много ступенек: {steps}, levels={levels:?}"
        );
        for k in 1..levels.len() {
            assert!(levels[k] <= levels[k - 1] + 1e-9);
            assert!((levels[k] - levels[k].round()).abs() < 1e-9);
        }
    }

    #[test]
    fn lake_materials_are_climate_aware() {
        // Холодное горное озеро — гравий/галька, никакого песка.
        let (bed, shore) = lake_materials(7, 10, 10, 120.0, 4, -5.0, 1.0, false, false);
        assert!(matches!(bed, BedMaterial::Gravel | BedMaterial::Cobble));
        assert_eq!(shore, BedMaterial::Gravel);
        // Солёное озеро — соль.
        let (bed, _) = lake_materials(7, 10, 10, 90.0, 0, 25.0, 3.0, true, false);
        assert_eq!(bed, BedMaterial::Salt);
        // Старица — глина.
        let (bed, shore) = lake_materials(7, 10, 10, 80.0, 0, 12.0, 1.0, false, true);
        assert_eq!(bed, BedMaterial::Clay);
        assert_eq!(shore, BedMaterial::Sand);
    }

    #[test]
    fn reach_cell_island_is_dry_with_materials() {
        let cell = ReachCell::island(0.3, 66.0, 66.5, BedMaterial::Gravel);
        assert_eq!(cell.island_top, Some(66.5));
        assert_eq!(cell.bed_mat, BedMaterial::Gravel);
        assert_eq!(cell.shore_mat, BedMaterial::Gravel);
    }

    #[test]
    fn tile_seam_z256_x240_fresh_engines_match() {
        // Регресс шва плиты: соседние тайлы (0,0) и (0,1) на свежих движках
        // должны давать одинаковые поля в общей кромке Z=255/256 около X=240.
        let seed = 42_i64;
        let mode = Mode::Gameplay;
        let version = GenVersion::V1DevW2;
        let tile0 = WorldEngine::new(seed, mode, version)
            .unwrap()
            .build_tile(0, 0);
        let tile1 = WorldEngine::new(seed, mode, version)
            .unwrap()
            .build_tile(0, 1);
        let mut water_mismatch = 0usize;
        let mut terrain_mismatch = 0usize;
        let mut details = Vec::new();
        for gx in 115..=126_i32 {
            let bx = RASTER_HALO + gx as usize;
            for d in -8_i32..=8 {
                // Общая кромка: клетки мира gz = 128 + d.
                let gz = 128 + d;
                let idx0 = (gz + RASTER_HALO as i32) as usize * BUF_SIDE + bx;
                let idx1 = (gz - 128 + RASTER_HALO as i32) as usize * BUF_SIDE + bx;
                let (w0, w1) = (tile0.buf_water[idx0], tile1.buf_water[idx1]);
                let w_diff = match (w0.is_finite(), w1.is_finite()) {
                    (false, false) => 0.0,
                    (true, true) => (w0 - w1).abs(),
                    _ => 999.0,
                };
                if w_diff > 1e-4 || tile0.buf_kind[idx0] != tile1.buf_kind[idx1] {
                    water_mismatch += 1;
                    if details.len() < 12 {
                        details.push(format!(
                            "water gx={gx} gz={gz}: t0={w0:?} {:?} t1={w1:?} {:?}",
                            tile0.buf_kind[idx0], tile1.buf_kind[idx1]
                        ));
                    }
                }
                let t_diff = (tile0.buf_terrain[idx0] - tile1.buf_terrain[idx1]).abs();
                if t_diff > 1e-3 {
                    terrain_mismatch += 1;
                    if details.len() < 12 {
                        details.push(format!(
                            "terrain gx={gx} gz={gz}: t0={:.3} t1={:.3}",
                            tile0.buf_terrain[idx0], tile1.buf_terrain[idx1]
                        ));
                    }
                }
            }
        }
        assert_eq!(
            (water_mismatch, terrain_mismatch),
            (0, 0),
            "seam mismatches: {details:#?}"
        );
        // 1-блочные сетки/угловые поля на общей кромке клеток.
        for gx in 0..GRID_SIDE {
            let a = tile0.surface_grid[128 * GRID_SIDE + gx];
            let b = tile1.surface_grid[gx];
            assert!(
                (a - b).abs() <= 1e-4,
                "surface_grid seam at gx={gx}: t0={a} t1={b}"
            );
            let ca = tile0.calm_grid[128 * GRID_SIDE + gx];
            let cb = tile1.calm_grid[gx];
            assert!(
                (ca - cb).abs() <= 1e-4,
                "calm_grid seam at gx={gx}: t0={ca} t1={cb}"
            );
        }
        for lx in -1_i32..=(TILE_CELLS as i32) {
            let ei0 = ((TILE_CELLS as i32) + 1) as usize * EXT_SIDE + (lx + 1) as usize;
            let ei1 = EXT_SIDE + (lx + 1) as usize;
            assert_eq!(
                tile0.ext_wet[ei0], tile1.ext_wet[ei1],
                "ext_wet seam at lx={lx}"
            );
            assert!(
                (tile0.ext_terrain[ei0] - tile1.ext_terrain[ei1]).abs() <= 1e-4,
                "ext_terrain seam at lx={lx}: t0={} t1={}",
                tile0.ext_terrain[ei0],
                tile1.ext_terrain[ei1]
            );
            assert_eq!(
                tile0.fresh_dist[ei0], tile1.fresh_dist[ei1],
                "fresh_dist seam at lx={lx}"
            );
            assert_eq!(
                tile0.est_dist[ei0], tile1.est_dist[ei1],
                "est_dist seam at lx={lx}"
            );
        }
        // Карстовое озеро на (230..251, 255..256) не должно резаться по
        // границе Z=255..256 из-за дна ниже уровня моря (dry < 63), и на
        // Z=256 не должно стоять каменной стены cave_band до Y=68.
        let gt0 = GameTile::from_snapshot(&tile0);
        let gt1 = GameTile::from_snapshot(&tile1);
        for wx in 230..=251_i32 {
            let cx = wx.div_euclid(CELL_BLOCKS) as usize;
            let c0 = gt0.columns[127 * TILE_CELLS + cx];
            #[allow(clippy::erasing_op)]
            let c1 = gt1.columns[0 * TILE_CELLS + cx];
            assert_eq!(
                c0.kind,
                SurfaceKind::Lake,
                "expected Lake on Z=255 at x={wx}, got {c0:?}"
            );
            assert_eq!(
                c1.kind,
                SurfaceKind::Lake,
                "expected Lake on Z=256 at x={wx}, got {c1:?}"
            );
            assert_eq!(
                c0.level, c1.level,
                "lake level cut across Z=255..256 at x={wx}: {} vs {}",
                c0.level, c1.level
            );
            #[allow(clippy::erasing_op)]
            let band1 = gt1.cave_band[0 * TILE_CELLS + cx];
            assert!(
                band1.is_none_or(|(_, hi)| hi < c1.level - 1),
                "cave_band builds wall up to mirror at ({wx}, 256): {band1:?} vs lvl={}",
                c1.level
            );
        }
    }

    #[test]
    fn calm_river_bank_flush_with_water_and_lat_sign() {
        // Спавн-сечение z = -131: спокойная река не должна раздуваться
        // (как в 0.5.4.5, ~5-10 блоков), а сухие берега у кромки — стоять
        // вровень с верхним блоком воды (`level - 1 = 63`), без бортика +1.
        let seed = 42_i64;
        let mode = Mode::Gameplay;
        let version = GenVersion::V1DevW2;
        let g = Generator::new(seed, mode, version).unwrap();
        let mut wet_xs: Vec<i32> = Vec::new();
        let mut levels: Vec<i32> = Vec::new();
        for x in 40..=76_i32 {
            let col = water_column(seed, mode, version, &g, x, -131);
            if col.level == 64 && col.kind == SurfaceKind::River {
                wet_xs.push(x);
                levels.push(col.level);
            }
        }
        assert!(
            !wet_xs.is_empty(),
            "no river water (level 64) at z=-131 in x=40..76"
        );
        let width = wet_xs.len();
        assert!(
            (3..=14).contains(&width),
            "river width at z=-131 is {width} (expected 3..=14, wet_xs={wet_xs:?})"
        );
        let level = levels[0] as f64;
        let left_x = wet_xs[0] - 1;
        let right_x = *wet_xs.last().unwrap() + 1;
        for bx in [left_x, right_x] {
            let col = water_column(seed, mode, version, &g, bx, -131);
            assert_eq!(
                col.level,
                WaterColumn::NONE,
                "bank cell ({bx}, -131) is unexpectedly wet: {col:?}"
            );
            let (sy, _) = terrain_fields(seed, mode, version, &g, bx, -131);
            assert!(
                sy <= level - 1.0 + 0.15,
                "bank at ({bx}, -131) terrain={sy:.2} expected <= {:.2} (flush with water top)",
                level - 1.0 + 0.15
            );
        }
    }
}

// ---------------------------------------------------------------------------
// Слой 3А: Проточные озёра вдоль одной цепи (100% в мировых координатах).
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn carve_world_river_lakes_for_chain(
    seed: i64,
    hs: &mut HeightStore,
    r: &RoutedRiverWorld,
    own_water: &mut HashMap<(i32, i32), BakedCell>,
    water_map: &mut HashMap<(i32, i32), BakedCell>,
    halo_map: &mut HashMap<(i32, i32), (f64, f64)>,
    existing_lake_centers: &[(f64, f64)],
    lake_centers_out: &mut Vec<(f64, f64)>,
) -> usize {
    let mut arc = vec![0.0_f64; r.pts.len()];
    for i in 1..r.pts.len() {
        arc[i] = arc[i - 1]
            + ((r.pts[i].0 - r.pts[i - 1].0).powi(2) + (r.pts[i].1 - r.pts[i - 1].1).powi(2))
                .sqrt();
    }
    let find_by_arc = |arc: &[f64], target: f64| -> usize {
        match arc.binary_search_by(|v| v.partial_cmp(&target).unwrap_or(std::cmp::Ordering::Equal))
        {
            Ok(i) => i,
            Err(i) => i.min(arc.len().saturating_sub(1)),
        }
    };
    let total_len = *arc.last().unwrap_or(&0.0);
    if total_len < 90.0 || r.discharge < 150.0 {
        return 0;
    }
    let mid_half = 0.5 * (r.left_b[r.pts.len() / 2] + r.right_b[r.pts.len() / 2]);
    let half_len_cells = (26.0 + mid_half * 0.8).clamp(26.0, 38.0);

    struct Potential {
        k_mid: usize,
        k_in: usize,
        k_out: usize,
        px: f64,
        pz: f64,
        slope: f64,
        lake_lvl: f64,
    }
    let mut potentials: Vec<Potential> = Vec::new();
    let mut s = half_len_cells + 12.0;
    while s + half_len_cells + 12.0 < total_len {
        let k = find_by_arc(&arc, s);
        let k_in = find_by_arc(&arc, s - half_len_cells);
        let k_out = find_by_arc(&arc, s + half_len_cells);
        let k_chk0 = find_by_arc(&arc, (s - half_len_cells - 10.0).max(0.0));
        let k_chk1 = find_by_arc(&arc, (s + half_len_cells + 10.0).min(total_len));
        let (px, pz) = r.pts[k];
        if r.levels[k_out] >= SEA_LEVEL + 1.5 {
            let drop = (r.levels[k_chk0] - r.levels[k_chk1]).max(0.0);
            let dist_b = (arc[k_chk1] - arc[k_chk0]).max(10.0) * CELL_BLOCKS_F;
            let slope = drop / dist_b;
            let mut max_local_drop = 0.0_f64;
            let mut sw = arc[k_chk0];
            while sw + 12.0 <= arc[k_chk1] {
                let (j0, j1) = (find_by_arc(&arc, sw), find_by_arc(&arc, sw + 12.0));
                max_local_drop = max_local_drop.max((r.levels[j0] - r.levels[j1]).max(0.0));
                sw += 4.0;
            }
            if slope <= 0.035 && drop <= 4.0 && max_local_drop <= 2.0 {
                potentials.push(Potential {
                    k_mid: k,
                    k_in,
                    k_out,
                    px,
                    pz,
                    slope,
                    lake_lvl: r.levels[k_out],
                });
            }
        }
        s += 10.0;
    }
    if potentials.is_empty() {
        return 0;
    }

    // Батч-предзагрузка страниц под круги кандидатов (радиус 24 клетки).
    {
        let mut pages = BTreeSet::new();
        for p in &potentials {
            let ix0 = p.px.round() as i32;
            let iz0 = p.pz.round() as i32;
            add_fine_pages_for_box(&mut pages, ix0 - 24, iz0 - 24, ix0 + 24, iz0 + 24);
        }
        hs.prefetch_fine_pages(pages);
    }

    struct Cand {
        k_mid: usize,
        k_in: usize,
        k_out: usize,
        px: f64,
        pz: f64,
        score: f64,
    }
    let mut cands: Vec<Cand> = Vec::new();
    for p in &potentials {
        let lake_lvl = p.lake_lvl;
        let (ix0, iz0) = (p.px.round() as i32, p.pz.round() as i32);
        let rad = 24_i32;
        let (mut total, mut below, mut gentle, mut ocean) = (0usize, 0usize, 0usize, 0usize);
        for oz in (-rad..=rad).step_by(2) {
            for ox in (-rad..=rad).step_by(2) {
                if ox * ox + oz * oz > rad * rad {
                    continue;
                }
                let (gx, gz) = (ix0 + ox, iz0 + oz);
                total += 1;
                let h = hs.fine_h(gx, gz);
                if h < SEA_LEVEL {
                    ocean += 1;
                } else if !water_map.contains_key(&(gx, gz)) && h < lake_lvl - 0.5 {
                    below += 1;
                } else if h >= lake_lvl - 0.5 && h <= lake_lvl + 10.0 {
                    gentle += 1;
                }
            }
        }
        if total > 0 && ocean == 0 {
            let below_f = below as f64 / total as f64;
            let gentle_f = gentle as f64 / total as f64;
            if below_f <= 0.18 && gentle_f >= 0.25 {
                let score =
                    gentle_f * 2.2 + (0.035 - p.slope) * 30.0 + r.discharge.ln().max(0.0) * 0.40
                        - below_f * 6.0;
                cands.push(Cand {
                    k_mid: p.k_mid,
                    k_in: p.k_in,
                    k_out: p.k_out,
                    px: p.px,
                    pz: p.pz,
                    score,
                });
            }
        }
    }
    if cands.is_empty() {
        return 0;
    }

    cands.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then(a.px.total_cmp(&b.px))
            .then(a.pz.total_cmp(&b.pz))
    });
    let min_spacing = 180.0_f64;
    let mut chosen: Vec<(f64, f64)> = Vec::new();
    let mut lakes_created = 0usize;

    for cand in &cands {
        if chosen.iter().any(|&(cx, cz)| {
            (cand.px - cx).powi(2) + (cand.pz - cz).powi(2) < min_spacing * min_spacing
        }) {
            continue;
        }
        if existing_lake_centers.iter().any(|&(cx, cz)| {
            (cand.px - cx).powi(2) + (cand.pz - cz).powi(2) < min_spacing * min_spacing
        }) {
            continue;
        }
        let (k_in, k_out) = (cand.k_in, cand.k_out);
        let arc_in = arc[k_in];
        let arc_span = (arc[k_out] - arc_in).max(1.0);
        let lake_lvl = r.levels[k_out];
        if lake_lvl <= SEA_LEVEL + 1.5 {
            continue;
        }
        let base_w = (12.0 + r.half_nom[cand.k_mid] * 0.45).clamp(12.0, 19.0);

        let (mut min_x, mut max_x, mut min_z, mut max_z) = (i32::MAX, i32::MIN, i32::MAX, i32::MIN);
        for k in k_in..=k_out {
            min_x = min_x.min(r.pts[k].0.floor() as i32);
            max_x = max_x.max(r.pts[k].0.ceil() as i32);
            min_z = min_z.min(r.pts[k].1.floor() as i32);
            max_z = max_z.max(r.pts[k].1.ceil() as i32);
        }
        let pad = (base_w * 1.6).ceil() as i32 + 8;
        let bx0 = min_x - pad;
        let bx1 = max_x + pad;
        let bz0 = min_z - pad;
        let bz1 = max_z + pad;
        if bx1 <= bx0 || bz1 <= bz0 {
            continue;
        }
        {
            let mut pages = BTreeSet::new();
            add_fine_pages_for_box(&mut pages, bx0, bz0, bx1, bz1);
            hs.prefetch_fine_pages(pages);
        }
        let (bw, bh) = ((bx1 - bx0 + 1) as usize, (bz1 - bz0 + 1) as usize);
        let bn = bw * bh;
        let mut loc_h = vec![SEA_LEVEL; bn];
        for gz in bz0..=bz1 {
            for gx in bx0..=bx1 {
                loc_h[(gz - bz0) as usize * bw + (gx - bx0) as usize] = hs.fine_h(gx, gz);
            }
        }
        let mut cand_lake = vec![false; bn];
        let mut spine_seed = None;
        for gz in (bz0 + 2)..=(bz1 - 2) {
            for gx in (bx0 + 2)..=(bx1 - 2) {
                let li = (gz - bz0) as usize * bw + (gx - bx0) as usize;
                if loc_h[li] < SEA_LEVEL {
                    continue;
                }
                let (fx, fz) = (gx as f64 + 0.5, gz as f64 + 0.5);
                let (mut best_d2, mut best_k, mut k) = (f64::INFINITY, k_in, k_in);
                while k <= k_out {
                    let d2 = (fx - r.pts[k].0).powi(2) + (fz - r.pts[k].1).powi(2);
                    if d2 < best_d2 {
                        best_d2 = d2;
                        best_k = k;
                    }
                    k += 2;
                }
                let d_spine = best_d2.sqrt();
                let t = ((arc[best_k] - arc_in) / arc_span).clamp(0.0, 1.0);
                let bell = (std::f64::consts::PI * t).sin().max(0.0).powf(0.85);
                let (wx, wz) = (fx * CELL_BLOCKS_F, fz * CELL_BLOCKS_F);
                let noise_f = (1.0
                    + 0.34 * value_noise_2d(seed, wx + 137.0, wz - 291.0, 52.0)
                    + 0.14 * value_noise_2d(seed, wx - 513.0, wz + 89.0, 22.0))
                .clamp(0.50, 1.50);
                let dh = loc_h[li] - lake_lvl;
                let terrain_f = if dh <= 3.0 {
                    1.22
                } else {
                    (1.0 - (dh - 3.0) / 16.0).clamp(0.32, 1.15)
                };
                let r_river = 0.5 * (r.left_b[best_k] + r.right_b[best_k]) / CELL_BLOCKS_F + 0.8;
                if d_spine <= (base_w * bell * noise_f * terrain_f).max(r_river) {
                    cand_lake[li] = true;
                    if best_k.abs_diff(cand.k_mid) <= 3 && d_spine <= 1.5 {
                        spine_seed = Some(li);
                    }
                }
            }
        }

        let mut changed = true;
        while changed {
            changed = false;
            for lz in 1..(bh - 1) {
                for lx in 1..(bw - 1) {
                    let li = lz * bw + lx;
                    if !cand_lake[li] {
                        continue;
                    }
                    let (gx, gz) = (bx0 + lx as i32, bz0 + lz as i32);
                    'nb: for dz in -1_i32..=1 {
                        for dx in -1_i32..=1 {
                            if dx == 0 && dz == 0 {
                                continue;
                            }
                            let (nlx, nlz) = (lx as i32 + dx, lz as i32 + dz);
                            if nlx <= 0 || nlz <= 0 || nlx >= bw as i32 - 1 || nlz >= bh as i32 - 1
                            {
                                cand_lake[li] = false;
                                changed = true;
                                break 'nb;
                            }
                            let nli = nlz as usize * bw + nlx as usize;
                            if cand_lake[nli] {
                                continue;
                            }
                            if let Some(wc) = water_map.get(&(gx + dx, gz + dz)) {
                                if f64::from(wc.level) < lake_lvl - 1.8 {
                                    cand_lake[li] = false;
                                    changed = true;
                                    break 'nb;
                                }
                            } else if loc_h[nli] < SEA_LEVEL || loc_h[nli] < lake_lvl - 0.5 {
                                cand_lake[li] = false;
                                changed = true;
                                break 'nb;
                            }
                        }
                    }
                }
            }
        }

        let seed_li = match spine_seed {
            Some(s) if cand_lake[s] => s,
            _ => {
                let mut found = None;
                for k in k_in..=k_out {
                    let (gx, gz) = (r.pts[k].0.floor() as i32, r.pts[k].1.floor() as i32);
                    if gx >= bx0 && gx <= bx1 && gz >= bz0 && gz <= bz1 {
                        let li = (gz - bz0) as usize * bw + (gx - bx0) as usize;
                        if cand_lake[li] {
                            found = Some(li);
                            break;
                        }
                    }
                }
                match found {
                    Some(s) => s,
                    None => continue,
                }
            }
        };

        let mut comp = vec![seed_li];
        let mut vis = vec![false; bn];
        vis[seed_li] = true;
        let mut head = 0;
        while head < comp.len() {
            let cur = comp[head];
            head += 1;
            let (lx, lz) = ((cur % bw) as i32, (cur / bw) as i32);
            for (dx, dz) in [(-1, 0), (1, 0), (0, -1), (0, 1)] {
                let (nlx, nlz) = (lx + dx, lz + dz);
                if nlx < 0 || nlz < 0 || nlx >= bw as i32 || nlz >= bh as i32 {
                    continue;
                }
                let nli = nlz as usize * bw + nlx as usize;
                if cand_lake[nli] && !vis[nli] {
                    vis[nli] = true;
                    comp.push(nli);
                }
            }
        }
        if comp.len() < 600 {
            continue;
        }

        let mut in_lake = vec![false; bn];
        for &c in &comp {
            in_lake[c] = true;
        }
        let (mut shore_dist, mut halo_dist) = (vec![u32::MAX; bn], vec![u32::MAX; bn]);
        let (mut sbfs, mut hbfs) = (Vec::new(), Vec::new());
        for &c in &comp {
            let (lx, lz) = ((c % bw) as i32, (c / bw) as i32);
            let (gx, gz) = (bx0 + lx, bz0 + lz);
            let mut is_shore = false;
            for (dx, dz) in [(-1, 0), (1, 0), (0, -1), (0, 1)] {
                let (nlx, nlz) = (lx + dx, lz + dz);
                if nlx < 0 || nlz < 0 || nlx >= bw as i32 || nlz >= bh as i32 {
                    is_shore = true;
                    continue;
                }
                let nli = nlz as usize * bw + nlx as usize;
                if !in_lake[nli] && !water_map.contains_key(&(gx + dx, gz + dz)) {
                    is_shore = true;
                    if halo_dist[nli] > 1 && loc_h[nli] >= SEA_LEVEL {
                        halo_dist[nli] = 1;
                        hbfs.push(nli);
                    }
                }
            }
            if is_shore {
                shore_dist[c] = 0;
                sbfs.push(c);
            }
        }
        let mut sh = 0;
        while sh < sbfs.len() {
            let cur = sbfs[sh];
            sh += 1;
            let cd = shore_dist[cur];
            let (lx, lz) = ((cur % bw) as i32, (cur / bw) as i32);
            for (dx, dz) in [(-1, 0), (1, 0), (0, -1), (0, 1)] {
                let (nlx, nlz) = (lx + dx, lz + dz);
                if nlx < 0 || nlz < 0 || nlx >= bw as i32 || nlz >= bh as i32 {
                    continue;
                }
                let nli = nlz as usize * bw + nlx as usize;
                if in_lake[nli] && shore_dist[nli] > cd + 1 {
                    shore_dist[nli] = cd + 1;
                    sbfs.push(nli);
                }
            }
        }
        let lake_climate =
            hs.g.climate_sample(cand.px * CELL_BLOCKS_F, cand.pz * CELL_BLOCKS_F);
        let (lake_t_c, lake_aridity) = lake_climate
            .map(|c| (c.temperature.t_c, c.precip.ratio))
            .unwrap_or((10.0, 1.0));
        for &c in &comp {
            let (gx, gz) = (bx0 + (c % bw) as i32, bz0 + (c / bw) as i32);
            let sd = if shore_dist[c] == u32::MAX {
                0
            } else {
                shore_dist[c]
            };
            let target_bed = (lake_lvl - (1.2 + 0.50 * (sd as f64)).min(7.0)).min(loc_h[c]);
            let (bed_mat, shore_mat) = lake_materials(
                seed,
                gx,
                gz,
                lake_lvl,
                sd,
                lake_t_c,
                lake_aridity,
                false,
                false,
            );
            insert_lake_water(
                own_water,
                gx,
                gz,
                lake_lvl,
                target_bed,
                SurfaceKind::Lake,
                WaterBody::Lake,
                bed_mat,
                shore_mat,
            );
            insert_lake_water(
                water_map,
                gx,
                gz,
                lake_lvl,
                target_bed,
                SurfaceKind::Lake,
                WaterBody::Lake,
                bed_mat,
                shore_mat,
            );
        }
        let mut hh = 0;
        while hh < hbfs.len() {
            let cur = hbfs[hh];
            hh += 1;
            let cd = halo_dist[cur];
            if cd >= 8 {
                continue;
            }
            let (lx, lz) = ((cur % bw) as i32, (cur / bw) as i32);
            let (gx, gz) = (bx0 + lx, bz0 + lz);
            for (dx, dz) in [(-1, 0), (1, 0), (0, -1), (0, 1)] {
                let (nlx, nlz) = (lx + dx, lz + dz);
                if nlx < 0 || nlz < 0 || nlx >= bw as i32 || nlz >= bh as i32 {
                    continue;
                }
                let nli = nlz as usize * bw + nlx as usize;
                if !in_lake[nli]
                    && !water_map.contains_key(&(gx + dx, gz + dz))
                    && loc_h[nli] >= SEA_LEVEL
                    && halo_dist[nli] > cd + 1
                {
                    halo_dist[nli] = cd + 1;
                    hbfs.push(nli);
                }
            }
        }
        for &c in &hbfs {
            let (gx, gz) = (bx0 + (c % bw) as i32, bz0 + (c / bw) as i32);
            let cd = halo_dist[c] as f64;
            let t = ((cd - 1.0) / 7.0).clamp(0.0, 1.0);
            let w = (1.0 - t * t * (3.0 - 2.0 * t)).powf(2.2);
            let tgt = lake_lvl + 0.9 + cd * CELL_BLOCKS_F * 0.60;
            halo_map
                .entry((gx, gz))
                .and_modify(|e| {
                    if w > e.1 {
                        *e = (tgt, w);
                    }
                })
                .or_insert((tgt, w));
        }
        chosen.push((cand.px, cand.pz));
        lake_centers_out.push((cand.px, cand.pz));
        lakes_created += 1;
    }
    lakes_created
}

// ---------------------------------------------------------------------------
// Слой 3Б: Природные 3D-озёра и карст снизу вверх (0% зависимости от тайлов).
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct WorldBasin {
    min_gx: i32,
    max_gx: i32,
    min_gz: i32,
    max_gz: i32,
    cells: Vec<BakedCell>,
}

const BASIN_PAGE_CACHE_CAP: usize = 512;

struct BasinStore {
    pages: LruMap<(i32, i32), Arc<Vec<WorldBasin>>>,
}

impl BasinStore {
    fn new() -> Self {
        Self {
            pages: LruMap::new(BASIN_PAGE_CACHE_CAP),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn basins_for_box(
        &mut self,
        seed: i64,
        hs: &mut HeightStore,
        ws_store: &mut WatershedStore,
        gx0: i32,
        gz0: i32,
        gx1: i32,
        gz1: i32,
    ) -> Vec<WorldBasin> {
        let px0 = (gx0 - MAX_BASIN_RADIUS_CELLS).div_euclid(BASIN_PAGE_CELLS);
        let px1 = (gx1 + MAX_BASIN_RADIUS_CELLS).div_euclid(BASIN_PAGE_CELLS);
        let pz0 = (gz0 - MAX_BASIN_RADIUS_CELLS).div_euclid(BASIN_PAGE_CELLS);
        let pz1 = (gz1 + MAX_BASIN_RADIUS_CELLS).div_euclid(BASIN_PAGE_CELLS);
        let mut missing_basin_pages = Vec::new();
        for pz in pz0..=pz1 {
            for px in px0..=px1 {
                if !self.pages.contains_key(&(px, pz)) {
                    missing_basin_pages.push((px, pz));
                }
            }
        }
        if !missing_basin_pages.is_empty() {
            let mut fine_pages: BTreeSet<(i32, i32)> = BTreeSet::new();
            for &(px, pz) in &missing_basin_pages {
                let x0 = px * BASIN_PAGE_CELLS - 2;
                let x1 = px * BASIN_PAGE_CELLS + BASIN_PAGE_CELLS - 1 + 2;
                let z0 = pz * BASIN_PAGE_CELLS - 2;
                let z1 = pz * BASIN_PAGE_CELLS + BASIN_PAGE_CELLS - 1 + 2;
                add_fine_pages_for_box(&mut fine_pages, x0, z0, x1, z1);
            }
            let t_pref2 = Instant::now();
            hs.prefetch_fine_pages(fine_pages);
            add_ns(&T_BASIN_PREFETCH, t_pref2);
        }
        let mut out = Vec::new();
        for pz in pz0..=pz1 {
            for px in px0..=px1 {
                let page_basins = self.get_or_build_page(seed, hs, ws_store, px, pz);
                for b in page_basins.iter() {
                    if b.max_gx >= gx0 && b.min_gx <= gx1 && b.max_gz >= gz0 && b.min_gz <= gz1 {
                        out.push(b.clone());
                    }
                }
            }
        }
        out
    }

    fn get_or_build_page(
        &mut self,
        seed: i64,
        hs: &mut HeightStore,
        ws_store: &mut WatershedStore,
        px: i32,
        pz: i32,
    ) -> Arc<Vec<WorldBasin>> {
        if let Some(p) = self.pages.get(&(px, pz)) {
            return p;
        }
        N_BASIN_PAGES.fetch_add(1, AtomicOrdering::Relaxed);
        let t_bp = Instant::now();
        let t_scan = Instant::now();
        let (gx0, gz0) = (px * BASIN_PAGE_CELLS, pz * BASIN_PAGE_CELLS);
        let mut minima = Vec::new();
        for gz in gz0..(gz0 + BASIN_PAGE_CELLS) {
            for gx in gx0..(gx0 + BASIN_PAGE_CELLS) {
                let h = hs.fine_h(gx, gz);
                let key_c = ((h * 1000.0).round() as i64, gz, gx);
                let mut is_min = true;
                'nb: for dz in -2_i32..=2 {
                    for dx in -2_i32..=2 {
                        if dx == 0 && dz == 0 {
                            continue;
                        }
                        let nh = hs.fine_h(gx + dx, gz + dz);
                        if ((nh * 1000.0).round() as i64, gz + dz, gx + dx) < key_c {
                            is_min = false;
                            break 'nb;
                        }
                    }
                }
                if is_min && (h >= SEA_LEVEL || !hs.is_ocean_fine(gx, gz)) {
                    minima.push((gx, gz, h));
                }
            }
        }
        add_ns(&T_BASIN_SCAN, t_scan);
        let t_flood = Instant::now();
        let mut basins = Vec::new();
        for (mx, mz, mh) in minima {
            if let Some(b) = flood_basin_from_minimum(seed, hs, ws_store, mx, mz, mh) {
                N_BASINS.fetch_add(1, AtomicOrdering::Relaxed);
                basins.push(b);
            }
        }
        add_ns(&T_BASIN_FLOOD, t_flood);
        let arc = Arc::new(basins);
        self.pages.insert((px, pz), Arc::clone(&arc));
        add_ns(&T_BASIN_PAGE, t_bp);
        arc
    }
}

fn flood_basin_from_minimum(
    seed: i64,
    hs: &mut HeightStore,
    ws_store: &mut WatershedStore,
    mx: i32,
    mz: i32,
    mh: f64,
) -> Option<WorldBasin> {
    let min_key = ((mh * 1000.0).round() as i64, mz, mx);
    let mut heap: BinaryHeap<Reverse<(i64, i32, i32)>> = BinaryHeap::new();
    let mut in_heap: HashSet<(i32, i32)> = HashSet::new();
    let mut popped: Vec<(i32, i32, f64)> = Vec::new();
    heap.push(Reverse(min_key));
    in_heap.insert((mx, mz));
    let mut level = mh;
    let mut closed_len = 0usize;
    let mut spilling = false;
    let mut spill_level: Option<f64> = None;

    while let Some(Reverse((hk, gz, gx))) = heap.pop() {
        let key = (hk, gz, gx);
        if !popped.is_empty() && key < min_key {
            if closed_len >= 45 && level > mh + 0.05 {
                spill_level = Some(level);
                break;
            }
            return None;
        }
        let h = hs.fine_h(gx, gz);
        if h < SEA_LEVEL && hs.is_ocean_fine(gx, gz) {
            if closed_len >= 45 && level > mh + 0.05 {
                spill_level = Some(level);
                break;
            }
            return None;
        }
        if popped.len() >= MAX_BASIN_CELLS
            || (gx - mx).abs() > MAX_BASIN_RADIUS_CELLS
            || (gz - mz).abs() > MAX_BASIN_RADIUS_CELLS
        {
            if spilling && closed_len >= 45 && level > mh + 0.05 {
                spill_level = Some(level);
                break;
            }
            return None;
        }
        if h > level + 1e-6 {
            level = h;
            closed_len = popped.len();
            spilling = false;
        } else if h < level - 0.05 {
            spilling = true;
        }
        popped.push((gx, gz, h));
        for dz in -1_i32..=1 {
            for dx in -1_i32..=1 {
                if dx == 0 && dz == 0 {
                    continue;
                }
                let (nx, nz) = (gx + dx, gz + dz);
                if in_heap.insert((nx, nz)) {
                    let nh = hs.fine_h(nx, nz);
                    heap.push(Reverse(((nh * 1000.0).round() as i64, nz, nx)));
                }
            }
        }
    }
    let best_spill_h = spill_level?;
    if closed_len < 45 || best_spill_h < SEA_LEVEL + 0.5 {
        return None;
    }

    let basin_cells = &popped[..closed_len];
    let (mut min_gx, mut max_gx, mut min_gz, mut max_gz) = (i32::MAX, i32::MIN, i32::MAX, i32::MIN);
    let (mut max_depth, mut sum_depth, mut has_karst_pit) = (0.0_f64, 0.0_f64, false);
    for &(gx, gz, h) in basin_cells {
        min_gx = min_gx.min(gx);
        max_gx = max_gx.max(gx);
        min_gz = min_gz.min(gz);
        max_gz = max_gz.max(gz);
        let d = (best_spill_h - h).max(0.0);
        max_depth = max_depth.max(d);
        sum_depth += d;
        if h < SEA_LEVEL {
            has_karst_pit = true;
        }
    }
    let avg_depth = sum_depth / (closed_len as f64);
    let could_standalone = closed_len >= 620 && max_depth >= 3.5 && avg_depth >= 1.25;
    let could_karst = has_karst_pit && closed_len >= 45 && max_depth >= 4.5;
    let could_flow = closed_len >= 400 && max_depth >= 2.2;
    if !could_standalone && !could_karst && !could_flow {
        return None;
    }

    let watersheds = ws_store.watersheds_for_box(
        seed,
        hs,
        f64::from((min_gx - 2) * CELL_BLOCKS),
        f64::from((min_gz - 2) * CELL_BLOCKS),
        f64::from((max_gx + 2) * CELL_BLOCKS),
        f64::from((max_gz + 2) * CELL_BLOCKS),
    );
    let (mut touches_river, mut river_min_level) = (false, f64::INFINITY);
    for ws in &watersheds {
        if ws.min_gx > ws.max_gx {
            continue;
        }
        if ws.max_gx + 2 < min_gx
            || ws.min_gx - 2 > max_gx
            || ws.max_gz + 2 < min_gz
            || ws.min_gz - 2 > max_gz
        {
            continue;
        }
        for &(gx, gz, _) in basin_cells {
            for dz in -1_i32..=1 {
                for dx in -1_i32..=1 {
                    if let Some(&wi) = ws.water_map.get(&(gx + dx, gz + dz)) {
                        touches_river = true;
                        river_min_level = river_min_level.min(f64::from(ws.water_cells[wi].level));
                    }
                }
            }
        }
    }

    let mut min_lake_cells = 380usize;
    let chosen_level = if touches_river && could_karst {
        let lvl = best_spill_h.min(river_min_level + 0.25);
        if lvl < SEA_LEVEL + 0.5 {
            None
        } else if basin_cells
            .iter()
            .filter(|&&(_, _, h)| h < lvl - 0.05)
            .count()
            >= 35
        {
            min_lake_cells = 35;
            Some(lvl)
        } else {
            None
        }
    } else if touches_river && could_flow {
        let lvl = best_spill_h.min(river_min_level + 0.25);
        if lvl < SEA_LEVEL + 0.5 {
            None
        } else if basin_cells
            .iter()
            .filter(|&&(_, _, h)| h < lvl - 0.05)
            .count()
            >= 300
        {
            min_lake_cells = 300;
            Some(lvl)
        } else {
            None
        }
    } else if !touches_river && could_standalone {
        min_lake_cells = 380;
        Some(best_spill_h)
    } else {
        None
    }?;

    let mut lake_set: HashMap<(i32, i32), f64> = HashMap::new();
    // Строго проверяем внешний периметр чаши с запасом `RIM_SEAL_SAFE`:
    // за бортом не должно оставаться низины ниже `chosen_level - MAX_BANK_SEAL`.
    // Если за контуром обрыв — опускаем уровень до безопасного или отбрасываем чашу.
    const RIM_SEAL_SAFE: f64 = MAX_BANK_SEAL - 0.5;
    let mut safe_level = chosen_level;
    let mut rim_ok = false;
    for _iter in 0..6 {
        lake_set.clear();
        for &(gx, gz, h) in basin_cells {
            if h < safe_level - 0.05 {
                lake_set.insert((gx, gz), h);
            }
        }
        if lake_set.len() < min_lake_cells {
            return None;
        }
        let mut worst_rim_cap = f64::INFINITY;
        for &(gx, gz) in lake_set.keys() {
            for dz in -1_i32..=1 {
                for dx in -1_i32..=1 {
                    if dx == 0 && dz == 0 {
                        continue;
                    }
                    let np = (gx + dx, gz + dz);
                    if lake_set.contains_key(&np) {
                        continue;
                    }
                    let mut ws_lvl: Option<f64> = None;
                    for ws in &watersheds {
                        if np.0 < ws.min_gx
                            || np.0 > ws.max_gx
                            || np.1 < ws.min_gz
                            || np.1 > ws.max_gz
                        {
                            continue;
                        }
                        if let Some(&wi) = ws.water_map.get(&np) {
                            let l = f64::from(ws.water_cells[wi].level);
                            ws_lvl = Some(ws_lvl.map_or(l, |cur| cur.max(l)));
                        }
                    }
                    if let Some(wl) = ws_lvl {
                        if wl < safe_level - MAX_BANK_SEAL {
                            worst_rim_cap = worst_rim_cap.min(wl + MAX_BANK_SEAL);
                        }
                        continue;
                    }
                    let nh = hs.fine_h(np.0, np.1);
                    if nh < safe_level - RIM_SEAL_SAFE {
                        worst_rim_cap = worst_rim_cap.min(nh + RIM_SEAL_SAFE);
                    }
                }
            }
        }
        if worst_rim_cap == f64::INFINITY {
            rim_ok = true;
            break;
        }
        let next_level = worst_rim_cap.min(safe_level - 0.1);
        if next_level < SEA_LEVEL + 0.5 || next_level <= mh + 0.05 {
            return None;
        }
        safe_level = next_level;
    }
    if !rim_ok || lake_set.len() < min_lake_cells {
        return None;
    }
    let chosen_level = safe_level;

    let mut shore_dist: HashMap<(i32, i32), u32> = HashMap::new();
    let mut bfs = Vec::new();
    for &(gx, gz) in lake_set.keys() {
        if [(-1, 0), (1, 0), (0, -1), (0, 1)]
            .iter()
            .any(|&(dx, dz)| !lake_set.contains_key(&(gx + dx, gz + dz)))
        {
            shore_dist.insert((gx, gz), 0);
            bfs.push((gx, gz));
        }
    }
    let mut head = 0;
    while head < bfs.len() {
        let (ux, uz) = bfs[head];
        head += 1;
        let cd = shore_dist[&(ux, uz)];
        for (dx, dz) in [(-1, 0), (1, 0), (0, -1), (0, 1)] {
            let np = (ux + dx, uz + dz);
            if lake_set.contains_key(&np)
                && shore_dist.get(&np).copied().unwrap_or(u32::MAX) > cd + 1
            {
                shore_dist.insert(np, cd + 1);
                bfs.push(np);
            }
        }
    }

    let center_wx = 0.5 * (min_gx + max_gx) as f64 * CELL_BLOCKS_F;
    let center_wz = 0.5 * (min_gz + max_gz) as f64 * CELL_BLOCKS_F;
    let center_climate = hs.g.climate_sample(center_wx, center_wz);
    let arid_hot =
        center_climate.is_some_and(|c| c.precip.ratio >= 2.0 && c.temperature.t_c >= 12.0);
    let (basin_t_c, basin_aridity) = center_climate
        .map(|c| (c.temperature.t_c, c.precip.ratio))
        .unwrap_or((10.0, 1.0));
    let is_salt = !touches_river && arid_hot;

    let mut cells = Vec::with_capacity(lake_set.len());
    let (mut bmin_x, mut bmax_x, mut bmin_z, mut bmax_z) = (i32::MAX, i32::MIN, i32::MAX, i32::MIN);
    for ((gx, gz), h) in lake_set {
        let sd = shore_dist.get(&(gx, gz)).copied().unwrap_or(0);
        let target_bed = if is_salt {
            (chosen_level - (0.8 + 0.35 * (sd as f64)).min(3.0)).min(h)
        } else {
            (chosen_level - (1.0 + 0.55 * (sd as f64)).min(6.0)).min(h)
        };
        bmin_x = bmin_x.min(gx);
        bmax_x = bmax_x.max(gx);
        bmin_z = bmin_z.min(gz);
        bmax_z = bmax_z.max(gz);
        let (kind, body) = if is_salt {
            (SurfaceKind::SaltLake, WaterBody::SaltLake)
        } else {
            (SurfaceKind::Lake, WaterBody::Lake)
        };
        let (bed_mat, shore_mat) = lake_materials(
            seed,
            gx,
            gz,
            chosen_level,
            sd,
            basin_t_c,
            basin_aridity,
            is_salt,
            false,
        );
        cells.push(BakedCell {
            gx,
            gz,
            level: chosen_level as f32,
            bed: target_bed as f32,
            kind,
            body,
            flow: FlowClass::Calm,
            bed_mat,
            shore_mat,
        });
    }
    cells.sort_unstable_by_key(|c| (c.gz, c.gx));
    Some(WorldBasin {
        min_gx: bmin_x,
        max_gx: bmax_x,
        min_gz: bmin_z,
        max_gz: bmax_z,
        cells,
    })
}

// ---------------------------------------------------------------------------
// Слой 4: Сборка тайла 256×256 + отрисовка + аудит швов с пустым кешем.
// ---------------------------------------------------------------------------

const SWAMP_PAGE_CELLS: i32 = 32;
const SWAMP_PAGE_CACHE_CAP: usize = 96;

struct SwampStore {
    pages: LruMap<(i32, i32), Arc<Vec<BakedCell>>>,
}

impl SwampStore {
    fn new() -> Self {
        Self {
            pages: LruMap::new(SWAMP_PAGE_CACHE_CAP),
        }
    }

    fn cells_for_box(
        &mut self,
        seed: i64,
        hs: &mut HeightStore,
        gx0: i32,
        gz0: i32,
        gx1: i32,
        gz1: i32,
    ) -> Vec<BakedCell> {
        let px0 = gx0.div_euclid(SWAMP_PAGE_CELLS);
        let px1 = gx1.div_euclid(SWAMP_PAGE_CELLS);
        let pz0 = gz0.div_euclid(SWAMP_PAGE_CELLS);
        let pz1 = gz1.div_euclid(SWAMP_PAGE_CELLS);
        let mut out = Vec::new();
        for pz in pz0..=pz1 {
            for px in px0..=px1 {
                let page = self.get_or_build_page(seed, hs, px, pz);
                for c in page.iter() {
                    if c.gx >= gx0 && c.gx <= gx1 && c.gz >= gz0 && c.gz <= gz1 {
                        out.push(*c);
                    }
                }
            }
        }
        out
    }

    fn get_or_build_page(
        &mut self,
        seed: i64,
        hs: &mut HeightStore,
        px: i32,
        pz: i32,
    ) -> Arc<Vec<BakedCell>> {
        if let Some(p) = self.pages.get(&(px, pz)) {
            return p;
        }
        let gx0 = px * SWAMP_PAGE_CELLS;
        let gz0 = pz * SWAMP_PAGE_CELLS;
        let side = SWAMP_PAGE_CELLS as usize;
        // Оцениваем кандидатов на расширенном поле, чтобы бесшовно
        // отфильтровать изолированные микролужи (< MIN_SWAMP_COMPONENT клеток).
        const MIN_SWAMP_COMPONENT: usize = 20;
        let comp_pad = MIN_SWAMP_COMPONENT as i32;
        let flat_pad = 8i32;
        let total_pad = comp_pad + flat_pad;
        let ext_side = side + 2 * comp_pad as usize;
        let grid_side = side + 2 * total_pad as usize;
        {
            let mut pages = BTreeSet::new();
            add_fine_pages_for_box(
                &mut pages,
                gx0 - total_pad,
                gz0 - total_pad,
                gx0 + SWAMP_PAGE_CELLS + total_pad - 1,
                gz0 + SWAMP_PAGE_CELLS + total_pad - 1,
            );
            hs.prefetch_fine_pages(pages);
        }
        let mut grid = vec![SEA_LEVEL; grid_side * grid_side];
        for lz in 0..grid_side {
            let gz = gz0 - total_pad + lz as i32;
            for lx in 0..grid_side {
                let gx = gx0 - total_pad + lx as i32;
                grid[lz * grid_side + lx] = hs.fine_h(gx, gz);
            }
        }
        let mut cand = vec![false; ext_side * ext_side];
        for ez in 0..ext_side {
            for ex in 0..ext_side {
                let gx = gx0 - comp_pad + ex as i32;
                let gz = gz0 - comp_pad + ez as i32;
                let glx = ex + flat_pad as usize;
                let glz = ez + flat_pad as usize;
                let gi = glz * grid_side + glx;
                let h = grid[gi];
                if h < SEA_LEVEL || h > SEA_LEVEL + 4.5 {
                    continue;
                }
                let wx = (gx as f64 + 0.5) * CELL_BLOCKS_F;
                let wz = (gz as f64 + 0.5) * CELL_BLOCKS_F;
                let n1 = value_noise_2d(seed, wx + 13.0, wz - 71.0, 64.0);
                let n2 = value_noise_2d(seed, wx - 41.0, wz + 29.0, 23.0);
                let patch = 0.65 * n1 + 0.35 * n2;
                if patch < 0.56 {
                    continue;
                }
                let (mut lo, mut hi) = (h, h);
                for dz in -flat_pad..=flat_pad {
                    let rz = (glz as i32 + dz) as usize;
                    let row = rz * grid_side;
                    for dx in -flat_pad..=flat_pad {
                        let v = grid[row + (glx as i32 + dx) as usize];
                        lo = lo.min(v);
                        hi = hi.max(v);
                    }
                }
                if hi - lo > 2.5 {
                    continue;
                }
                let Some(climate) = hs.g.climate_sample(wx, wz) else {
                    continue;
                };
                if climate.temperature.t_c < 4.0
                    || climate.precip.ratio >= 0.88
                    || climate.precip.p_mm < 650.0
                {
                    continue;
                }
                cand[ez * ext_side + ex] = true;
            }
        }
        // Пометка связных 4-соседних компонент размером >= MIN_SWAMP_COMPONENT.
        let mut keep = vec![false; ext_side * ext_side];
        let mut visited = vec![false; ext_side * ext_side];
        let mut queue: Vec<(usize, usize)> = Vec::new();
        for ez in comp_pad as usize..(comp_pad as usize + side) {
            for ex in comp_pad as usize..(comp_pad as usize + side) {
                let start = ez * ext_side + ex;
                if !cand[start] || visited[start] {
                    continue;
                }
                queue.clear();
                visited[start] = true;
                queue.push((ex, ez));
                let mut head = 0usize;
                while head < queue.len() {
                    let (cx, cz) = queue[head];
                    head += 1;
                    for (dx, dz) in [(1_i32, 0), (-1, 0), (0, 1), (0, -1)] {
                        let nx = cx as i32 + dx;
                        let nz = cz as i32 + dz;
                        if nx < 0 || nz < 0 || nx >= ext_side as i32 || nz >= ext_side as i32 {
                            continue;
                        }
                        let ni = nz as usize * ext_side + nx as usize;
                        if cand[ni] && !visited[ni] {
                            visited[ni] = true;
                            queue.push((nx as usize, nz as usize));
                        }
                    }
                }
                if queue.len() >= MIN_SWAMP_COMPONENT {
                    for &(cx, cz) in &queue {
                        keep[cz * ext_side + cx] = true;
                    }
                }
            }
        }
        let mut cells = Vec::new();
        for lz in 0..side {
            for lx in 0..side {
                let ex = lx + comp_pad as usize;
                let ez = lz + comp_pad as usize;
                if !keep[ez * ext_side + ex] {
                    continue;
                }
                let gx = gx0 + lx as i32;
                let gz = gz0 + lz as i32;
                let gi = (lz + total_pad as usize) * grid_side + (lx + total_pad as usize);
                let h = grid[gi];
                let wx = (gx as f64 + 0.5) * CELL_BLOCKS_F;
                let wz = (gz as f64 + 0.5) * CELL_BLOCKS_F;
                let min_nb = h
                    .min(grid[gi - 1])
                    .min(grid[gi + 1])
                    .min(grid[gi - grid_side])
                    .min(grid[gi + grid_side]);
                let level = (min_nb - 0.2).max(SEA_LEVEL + 0.75);
                let depth = 1.0 + value_noise_2d(seed, wx + 211.0, wz + 97.0, 19.0);
                let bed = (level - depth).min(h);
                cells.push(BakedCell {
                    gx,
                    gz,
                    level: level as f32,
                    bed: bed as f32,
                    kind: SurfaceKind::Swamp,
                    body: WaterBody::Swamp,
                    flow: FlowClass::Calm,
                    bed_mat: BedMaterial::Mud,
                    shore_mat: BedMaterial::Moss,
                });
            }
        }
        cells.sort_unstable_by_key(|c| (c.gz, c.gx));
        let arc = Arc::new(cells);
        self.pages.insert((px, pz), Arc::clone(&arc));
        arc
    }
}

// ---------------------------------------------------------------------------
// Слой 4: Сборка тайла 256×256 + аудит швов с пустым кешем.
// ---------------------------------------------------------------------------

pub struct TileDebugSnapshot {
    pub dry_h: Vec<f64>,
    pub terrain_after: Vec<f64>,
    pub water_lvl: Vec<f64>,
    pub bed: Vec<f64>,
    pub kind: Vec<SurfaceKind>,
    pub body: Vec<WaterBody>,
    pub flow: Vec<FlowClass>,
    pub bed_mat: Vec<BedMaterial>,
    pub shore_mat: Vec<BedMaterial>,
    pub shore_level: Vec<u16>,
    pub is_wadi: Vec<bool>,
    /// Низкие островки/косы внутри русла (сухие, верх срезан).
    pub is_island: Vec<bool>,
    /// Внутренняя глубокая чаша озера/карста с дном ниже уровня моря (не океан).
    pub is_inland_pit: Vec<bool>,
    pub calm: Vec<f32>,
    pub cave_band: Vec<Option<(i32, i32)>>,
    /// `(TILE_CELLS+1)^2` высот поверхности с ореолом для билинейной
    /// интерполяции 2×2 -> 1 блок.
    pub surface_grid: Vec<f32>,
    /// То же для маски спокойствия.
    pub calm_grid: Vec<f32>,
    /// `(TILE_CELLS+2)^2` мокрость клеток -1..=TILE_CELLS для угловой кромки.
    pub ext_wet: Vec<u8>,
    /// `(TILE_CELLS+2)^2` поверхность клеток -1..=TILE_CELLS.
    pub ext_terrain: Vec<f32>,
    /// `(TILE_CELLS+2)^2` расстояние в блоках до новой пресной воды
    /// (`f32::MAX` дальше 24 блоков) — для `gallery_strength` биомов.
    pub fresh_dist: Vec<f32>,
    /// Расстояние в блоках до устьевой воды (река на уровне моря).
    pub est_dist: Vec<f32>,
    pub buf_terrain: Vec<f64>,
    pub buf_water: Vec<f64>,
    pub buf_kind: Vec<SurfaceKind>,
    /// 1-блочные поправки речной кромки/дна/берега/calm (256x256, NaN - нет).
    pub river_block_terrain: Vec<f32>,
    pub river_block_calm: Vec<f32>,
    /// 1-блочные водные/береговые колонки (ключ - `lz * TILE_BLOCKS + lx`).
    pub river_block_cols: HashMap<u32, WaterColumn>,
    pub build_ms: f64,
    pub narrowed_stations: usize,
    pub total_stations: usize,
    pub river_lakes: usize,
    pub estuaries: usize,
    pub oxbows: usize,
    pub swamp_cells: usize,
    pub salt_lake_cells: usize,
    pub wadi_cells: usize,
}

fn build_seamless_tile(
    seed: i64,
    hs: &mut HeightStore,
    ws_store: &mut WatershedStore,
    basin_store: &mut BasinStore,
    swamp_store: &mut SwampStore,
    tx: i32,
    tz: i32,
) -> TileDebugSnapshot {
    let t0 = Instant::now();
    let (core_gx0, core_gz0) = (tx * (TILE_CELLS as i32), tz * (TILE_CELLS as i32));
    let (buf_gx0, buf_gz0) = (
        core_gx0 - (RASTER_HALO as i32),
        core_gz0 - (RASTER_HALO as i32),
    );
    let (buf_gx1, buf_gz1) = (
        buf_gx0 + (BUF_SIDE as i32) - 1,
        buf_gz0 + (BUF_SIDE as i32) - 1,
    );

    let bn = BUF_SIDE * BUF_SIDE;
    let t_pref3 = Instant::now();
    hs.prefetch_fine_cells_box(buf_gx0, buf_gz0, buf_gx1, buf_gz1);
    add_ns(&T_TILE_PREFETCH, t_pref3);
    let t_h = Instant::now();
    let mut heights = vec![SEA_LEVEL; bn];
    for lz in 0..BUF_SIDE {
        let gz = buf_gz0 + lz as i32;
        for lx in 0..BUF_SIDE {
            heights[lz * BUF_SIDE + lx] = hs.fine_h(buf_gx0 + lx as i32, gz);
        }
    }
    add_ns(&T_TILE_HEIGHTS, t_h);
    let mut water = vec![f64::NAN; bn];
    let mut bed = heights.clone();
    let mut new_kind = vec![SurfaceKind::Land; bn];
    let mut new_body = vec![WaterBody::Land; bn];
    let mut new_flow = vec![FlowClass::Calm; bn];
    let mut new_bed_mat = vec![BedMaterial::None; bn];
    let mut new_shore_mat = vec![BedMaterial::None; bn];
    let mut valley_target = vec![f64::INFINITY; bn];
    let mut valley_weight = vec![0.0_f64; bn];
    let mut wadi_bed = vec![f64::INFINITY; bn];
    let mut buf_wadi = vec![false; bn];
    // Низкие островки/косы: режем верх до `wadi_bed`, но это НЕ DryBasin.
    let mut buf_island = vec![false; bn];

    let t_wsbox = Instant::now();
    let watersheds = ws_store.watersheds_for_box(
        seed,
        hs,
        f64::from(buf_gx0 * CELL_BLOCKS),
        f64::from(buf_gz0 * CELL_BLOCKS),
        f64::from(buf_gx1 * CELL_BLOCKS),
        f64::from(buf_gz1 * CELL_BLOCKS),
    );
    add_ns(&T_BUILD_WS, t_wsbox);
    let tile_wx0 = f64::from(core_gx0 * CELL_BLOCKS);
    let tile_wz0 = f64::from(core_gz0 * CELL_BLOCKS);
    let tile_wx1 = tile_wx0 + f64::from(TILE_BLOCKS);
    let tile_wz1 = tile_wz0 + f64::from(TILE_BLOCKS);
    let mut river_stations: Vec<RiverStation> = Vec::new();
    for ws in &watersheds {
        for st in &ws.river_stations {
            if st.px >= tile_wx0 - 128.0
                && st.px <= tile_wx1 + 128.0
                && st.pz >= tile_wz0 - 128.0
                && st.pz <= tile_wz1 + 128.0
            {
                river_stations.push(*st);
            }
        }
    }
    for ws in &watersheds {
        if ws.max_gx < buf_gx0 || ws.min_gx > buf_gx1 || ws.max_gz < buf_gz0 || ws.min_gz > buf_gz1
        {
            continue;
        }
        for c in &ws.water_cells {
            if c.gx < buf_gx0 || c.gx > buf_gx1 || c.gz < buf_gz0 || c.gz > buf_gz1 {
                continue;
            }
            let idx = (c.gz - buf_gz0) as usize * BUF_SIDE + (c.gx - buf_gx0) as usize;
            let (lvl, b) = (f64::from(c.level), f64::from(c.bed));
            if !water[idx].is_finite() {
                water[idx] = lvl;
                bed[idx] = bed[idx].min(b);
                new_kind[idx] = c.kind;
                new_body[idx] = c.body;
                new_flow[idx] = c.flow;
                new_bed_mat[idx] = c.bed_mat;
                new_shore_mat[idx] = c.shore_mat;
            } else {
                water[idx] = water[idx].max(lvl);
                bed[idx] = bed[idx].min(b);
                if matches!(c.kind, SurfaceKind::Lake | SurfaceKind::SaltLake) {
                    new_kind[idx] = c.kind;
                    new_body[idx] = c.body;
                    new_flow[idx] = FlowClass::Calm;
                    new_bed_mat[idx] = c.bed_mat;
                    new_shore_mat[idx] = c.shore_mat;
                }
            }
        }
        for h in &ws.halo_cells {
            if h.gx < buf_gx0 || h.gx > buf_gx1 || h.gz < buf_gz0 || h.gz > buf_gz1 {
                continue;
            }
            let idx = (h.gz - buf_gz0) as usize * BUF_SIDE + (h.gx - buf_gx0) as usize;
            let w = f64::from(h.weight);
            let tgt = f64::from(h.target);
            if w > valley_weight[idx] + 1e-12
                || ((w - valley_weight[idx]).abs() <= 1e-12 && tgt < valley_target[idx])
            {
                valley_weight[idx] = w;
                valley_target[idx] = tgt;
            }
        }
        for c in &ws.wadi_cells {
            if c.gx < buf_gx0 || c.gx > buf_gx1 || c.gz < buf_gz0 || c.gz > buf_gz1 {
                continue;
            }
            let idx = (c.gz - buf_gz0) as usize * BUF_SIDE + (c.gx - buf_gx0) as usize;
            wadi_bed[idx] = wadi_bed[idx].min(f64::from(c.bed));
            if c.island {
                buf_island[idx] = true;
            } else {
                buf_wadi[idx] = true;
            }
        }
    }

    let t_bas = Instant::now();
    let basins = basin_store.basins_for_box(seed, hs, ws_store, buf_gx0, buf_gz0, buf_gx1, buf_gz1);
    add_ns(&T_BASINS, t_bas);
    for basin in &basins {
        for c in &basin.cells {
            if c.gx < buf_gx0 || c.gx > buf_gx1 || c.gz < buf_gz0 || c.gz > buf_gz1 {
                continue;
            }
            let idx = (c.gz - buf_gz0) as usize * BUF_SIDE + (c.gx - buf_gx0) as usize;
            let (lvl, b) = (f64::from(c.level), f64::from(c.bed));
            let lake_like = matches!(new_kind[idx], SurfaceKind::Lake | SurfaceKind::SaltLake);
            if !water[idx].is_finite() {
                water[idx] = lvl;
                bed[idx] = bed[idx].min(b);
                new_kind[idx] = c.kind;
                new_body[idx] = c.body;
                new_flow[idx] = FlowClass::Calm;
                new_bed_mat[idx] = c.bed_mat;
                new_shore_mat[idx] = c.shore_mat;
            } else if lake_like {
                water[idx] = water[idx].max(lvl);
                bed[idx] = bed[idx].min(b);
            } else {
                water[idx] = water[idx].min(lvl);
                bed[idx] = bed[idx].min(b);
                new_kind[idx] = c.kind;
                new_body[idx] = c.body;
                new_flow[idx] = FlowClass::Calm;
                new_bed_mat[idx] = c.bed_mat;
                new_shore_mat[idx] = c.shore_mat;
            }
        }
    }

    // Болота: мировой слой по страницам, не перекрывает реки/озёра.
    let t_sw = Instant::now();
    let swamp_cells = swamp_store.cells_for_box(seed, hs, buf_gx0, buf_gz0, buf_gx1, buf_gz1);
    for c in &swamp_cells {
        let idx = (c.gz - buf_gz0) as usize * BUF_SIDE + (c.gx - buf_gx0) as usize;
        if water[idx].is_finite() {
            continue;
        }
        let (lvl, b) = (f64::from(c.level), f64::from(c.bed));
        water[idx] = lvl;
        bed[idx] = bed[idx].min(b);
        new_kind[idx] = SurfaceKind::Swamp;
        new_body[idx] = WaterBody::Swamp;
        new_flow[idx] = FlowClass::Calm;
        new_bed_mat[idx] = BedMaterial::Mud;
        new_shore_mat[idx] = BedMaterial::Moss;
    }
    add_ns(&T_CARVE_LAKES, t_sw);

    // Перехлёст: сухая клетка, которую герметизация уже не прикроет
    // (природный рельеф ниже соседней воды больше чем на MAX_BANK_SEAL),
    // заливается водой уровня соседа — вода не может стоять стеной над
    // провалом у кромки русла/старицы/каскада. До трёх кромок (каскад
    // переливов сходится): инварианты 0 протечек и 0 швов (аудит 0_5_2).
    for _spill_round in 0..3 {
        for idx in 0..bn {
            if water[idx].is_finite() || heights[idx] < SEA_LEVEL {
                continue;
            }
            let (ix, iz) = (idx % BUF_SIDE, idx / BUF_SIDE);
            let mut best_lvl = f64::NEG_INFINITY;
            let mut best_nidx = idx;
            for dz in -1_i32..=1 {
                for dx in -1_i32..=1 {
                    if dx == 0 && dz == 0 {
                        continue;
                    }
                    let (nx, nz) = (ix as i32 + dx, iz as i32 + dz);
                    if nx < 0 || nz < 0 || nx >= BUF_SIDE as i32 || nz >= BUF_SIDE as i32 {
                        continue;
                    }
                    let nidx = nz as usize * BUF_SIDE + nx as usize;
                    if water[nidx].is_finite() && water[nidx] > best_lvl {
                        best_lvl = water[nidx];
                        best_nidx = nidx;
                    }
                }
            }
            if best_lvl.is_finite()
                && best_lvl - heights[idx] > MAX_BANK_SEAL
                && !matches!(
                    new_kind[best_nidx],
                    SurfaceKind::Lake | SurfaceKind::SaltLake | SurfaceKind::Swamp
                )
            {
                bed[idx] = bed[idx].min(heights[idx]);
                new_kind[idx] = new_kind[best_nidx];
                new_body[idx] = new_body[best_nidx];
                new_flow[idx] = FlowClass::Calm;
                new_bed_mat[idx] = new_bed_mat[best_nidx];
                new_shore_mat[idx] = new_shore_mat[best_nidx];
                water[idx] = best_lvl;
                buf_wadi[idx] = false;
                buf_island[idx] = false;
                wadi_bed[idx] = f64::INFINITY;
            }
        }
    }

    // Закрываем одиночные сухие 1-клеточные «дырки» внутри русла
    // (>= 3 ортогональных речных соседа), чтобы не было сухих провалов.
    {
        let water_snapshot = water.clone();
        for iy in 1..(BUF_SIDE - 1) {
            for ix in 1..(BUF_SIDE - 1) {
                let idx = iy * BUF_SIDE + ix;
                if water_snapshot[idx].is_finite()
                    || heights[idx] < SEA_LEVEL
                    || buf_wadi[idx]
                    || buf_island[idx]
                {
                    continue;
                }
                let mut river_nb = 0usize;
                let mut lvl_sum = 0.0_f64;
                let mut best_n = idx;
                let mut best_l = f64::NEG_INFINITY;
                for &(dx, dz) in &[(1_i32, 0), (-1, 0), (0, 1), (0, -1)] {
                    let nidx = (iy as i32 + dz) as usize * BUF_SIDE + (ix as i32 + dx) as usize;
                    if water_snapshot[nidx].is_finite() && new_kind[nidx] == SurfaceKind::River {
                        river_nb += 1;
                        lvl_sum += water_snapshot[nidx];
                        if water_snapshot[nidx] > best_l {
                            best_l = water_snapshot[nidx];
                            best_n = nidx;
                        }
                    }
                }
                if river_nb >= 3 && best_l.is_finite() {
                    let fill_l = (lvl_sum / river_nb as f64).round().max(SEA_LEVEL);
                    water[idx] = fill_l;
                    bed[idx] = bed[idx].min(fill_l - 1.0).min(heights[idx]);
                    new_kind[idx] = SurfaceKind::River;
                    new_body[idx] = WaterBody::River;
                    new_flow[idx] = FlowClass::Calm;
                    new_bed_mat[idx] = new_bed_mat[best_n];
                    new_shore_mat[idx] = new_shore_mat[best_n];
                }
            }
        }
    }

    // Требуемая отметка сухого берега рядом с водной клеткой: на спокойной
    // воде верхний блок воды стоит на `surface - 1` (берег вровень с ним),
    // на порогах/ступенях `water.rs` может поднять `top` до `surface`.
    fn cell_bank_req(water: &[f64], new_flow: &[FlowClass], nidx: usize) -> f64 {
        let w_here = water[nidx];
        let (ix, iz) = (nidx % BUF_SIDE, nidx / BUF_SIDE);
        let mut step = new_flow[nidx] != FlowClass::Calm;
        if !step {
            for &(dx, dz) in &[(1_i32, 0), (-1, 0), (0, 1), (0, -1)] {
                let (nx, nz) = (ix as i32 + dx, iz as i32 + dz);
                if nx < 0 || nz < 0 || nx >= BUF_SIDE as i32 || nz >= BUF_SIDE as i32 {
                    continue;
                }
                let m = nz as usize * BUF_SIDE + nx as usize;
                if water[m].is_finite() && water[m].round() as i32 > w_here.round() as i32 {
                    step = true;
                    break;
                }
            }
        }
        if step { w_here } else { w_here - 1.0 }
    }

    let detail_base = box_blur_2d(&heights, BUF_SIDE, BUF_SIDE, 5);
    let mut terrain = heights.clone();
    for idx in 0..bn {
        if heights[idx] < SEA_LEVEL {
            continue;
        }
        if water[idx].is_finite() {
            terrain[idx] = terrain[idx].min(bed[idx]);
            continue;
        }
        if wadi_bed[idx].is_finite() {
            let (ix, iz) = (idx % BUF_SIDE, idx / BUF_SIDE);
            let mut nb_level = f64::NEG_INFINITY;
            for dz in -1_i32..=1 {
                for dx in -1_i32..=1 {
                    if dx == 0 && dz == 0 {
                        continue;
                    }
                    let (nx, nz) = (ix as i32 + dx, iz as i32 + dz);
                    if nx < 0 || nz < 0 || nx >= BUF_SIDE as i32 || nz >= BUF_SIDE as i32 {
                        continue;
                    }
                    let nidx = nz as usize * BUF_SIDE + nx as usize;
                    if water[nidx].is_finite() {
                        nb_level = nb_level.max(water[nidx]);
                    }
                }
            }
            let floor = if nb_level.is_finite() {
                (nb_level + 0.5).max(SEA_LEVEL)
            } else {
                SEA_LEVEL
            };
            if wadi_bed[idx] < floor {
                // A dry wadi must not cut under the mirror of an adjacent
                // river/lake: stop the wadi at the wet shore instead of leaking.
                buf_wadi[idx] = false;
                buf_island[idx] = false;
                // Поднять дно до зеркала соседа: клетка перестала быть
                // вади, но ниже соседней воды она остаться не имеет права
                // (иначе протечка, которую герметизация уже не увидит —
                // ветка вади уходит из цикла герметизации).
                terrain[idx] = terrain[idx].max(floor);
            } else {
                terrain[idx] = terrain[idx].min(wadi_bed[idx]);
            }
            continue;
        }
        let w = valley_weight[idx];
        if w <= 1e-4 {
            continue;
        }
        let target_3d = valley_target[idx] + (heights[idx] - detail_base[idx]) * (1.0 - w);
        if target_3d >= terrain[idx] {
            continue;
        }
        let (ix, iz) = (idx % BUF_SIDE, idx / BUF_SIDE);
        let mut nb_req = f64::NEG_INFINITY;
        for dz in -1_i32..=1 {
            for dx in -1_i32..=1 {
                if dx == 0 && dz == 0 {
                    continue;
                }
                let (nx, nz) = (ix as i32 + dx, iz as i32 + dz);
                if nx < 0 || nz < 0 || nx >= BUF_SIDE as i32 || nz >= BUF_SIDE as i32 {
                    continue;
                }
                let nidx = nz as usize * BUF_SIDE + nx as usize;
                if water[nidx].is_finite() {
                    nb_req = nb_req.max(cell_bank_req(&water, &new_flow, nidx));
                }
            }
        }
        // Берег ровно на отметке верхнего блока воды: на спокойной воде
        // `level - 1`, на ступенях/порогах — `level`, 0 протечек.
        let floor = if nb_req.is_finite() {
            nb_req.max(SEA_LEVEL - 1.0)
        } else {
            SEA_LEVEL - 1.0
        };
        // Полный вес ореола: у кромки воды берег точно выходит на
        // `lvl + 0.8`, дальше — плавный откос до высоты рельефа.
        // Прежние `0.35 * w` оставляли у воды вертикальную стенку
        // (аудит 0_5_2: отвесные берега при любом врезе > 3 блоков).
        let blended = terrain[idx] + (target_3d - terrain[idx]) * w;
        terrain[idx] = blended.min(terrain[idx]).max(floor);
    }

    // Закрываем узкие 1-клеточные сухие перемычки между противоположными
    // речными клетками, уже опущенные ореолом почти до зеркала воды
    // (dry_gaps == 0 без расширения русла через высокие берега).
    {
        let water_snapshot = water.clone();
        let kind_snapshot = new_kind.clone();
        let is_river_at = |x: i32, z: i32| -> Option<(usize, f64)> {
            if x < 0 || z < 0 || x >= BUF_SIDE as i32 || z >= BUF_SIDE as i32 {
                return None;
            }
            let nidx = z as usize * BUF_SIDE + x as usize;
            let l = water_snapshot[nidx];
            if l.is_finite() && kind_snapshot[nidx] == SurfaceKind::River {
                Some((nidx, l))
            } else {
                None
            }
        };
        for iy in 1..(BUF_SIDE - 1) {
            for ix in 1..(BUF_SIDE - 1) {
                let idx = iy * BUF_SIDE + ix;
                if water_snapshot[idx].is_finite()
                    || heights[idx] < SEA_LEVEL
                    || buf_wadi[idx]
                    || buf_island[idx]
                {
                    continue;
                }
                let ew = is_river_at(ix as i32 - 1, iy as i32)
                    .zip(is_river_at(ix as i32 + 1, iy as i32))
                    .filter(|(a, b)| (a.1 - b.1).abs() < 4.0);
                let ns = is_river_at(ix as i32, iy as i32 - 1)
                    .zip(is_river_at(ix as i32, iy as i32 + 1))
                    .filter(|(a, b)| (a.1 - b.1).abs() < 4.0);
                if let Some((a, b)) = ew.or(ns) {
                    let fill_l = a.1.min(b.1).round().max(SEA_LEVEL);
                    if terrain[idx] <= fill_l + 0.6 {
                        water[idx] = fill_l;
                        bed[idx] = bed[idx].min(fill_l - 1.0).min(heights[idx]);
                        terrain[idx] = terrain[idx].min(bed[idx]);
                        new_kind[idx] = SurfaceKind::River;
                        new_body[idx] = WaterBody::River;
                        new_flow[idx] = FlowClass::Calm;
                        new_bed_mat[idx] = new_bed_mat[a.0];
                        new_shore_mat[idx] = new_shore_mat[a.0];
                    }
                }
            }
        }
    }

    for idx in 0..bn {
        if water[idx].is_finite() {
            continue;
        }
        let (ix, iz) = (idx % BUF_SIDE, idx / BUF_SIDE);
        let mut seal_target = f64::NEG_INFINITY;
        for dz in -1_i32..=1 {
            for dx in -1_i32..=1 {
                if dx == 0 && dz == 0 {
                    continue;
                }
                let (nx, nz) = (ix as i32 + dx, iz as i32 + dz);
                if nx < 0 || nz < 0 || nx >= BUF_SIDE as i32 || nz >= BUF_SIDE as i32 {
                    continue;
                }
                let nidx = nz as usize * BUF_SIDE + nx as usize;
                if water[nidx].is_finite() {
                    seal_target = seal_target.max(cell_bank_req(&water, &new_flow, nidx));
                }
            }
        }
        if seal_target.is_finite() && seal_target > terrain[idx] + 1e-9 {
            terrain[idx] += (seal_target - terrain[idx]).min(MAX_BANK_SEAL);
        }
    }

    // Определяем, какие водные клетки с дном ниже моря относятся к
    // материковым карстовым/глубоким озёрам (а не к океану), чтобы озеро
    // не обрезалось прямой стеной по изолинии `dry = SEA_LEVEL`.
    let mut is_ocean_buf = vec![false; bn];
    for lz in 0..BUF_SIDE {
        let gz = buf_gz0 + lz as i32;
        for lx in 0..BUF_SIDE {
            let idx = lz * BUF_SIDE + lx;
            if heights[idx] < SEA_LEVEL && water[idx].is_finite() {
                is_ocean_buf[idx] = hs.is_ocean_fine(buf_gx0 + lx as i32, gz);
            }
        }
    }
    let is_active_water = |idx: usize| -> bool {
        if !water[idx].is_finite() {
            return false;
        }
        if heights[idx] >= SEA_LEVEL {
            return true;
        }
        matches!(new_kind[idx], SurfaceKind::Lake | SurfaceKind::SaltLake)
            && water[idx] > SEA_LEVEL + 0.5
            && !is_ocean_buf[idx]
    };

    // Маска спокойствия (как в игровом слое): 0 у воды и 1-клеточной кромки,
    // далее плавное затухание, чтобы 3D-шум не нависал стенкой рядом с водой.
    let mut dist_water = vec![5_u8; bn];
    for (idx, slot) in dist_water.iter_mut().enumerate().take(bn) {
        if is_active_water(idx) {
            *slot = 0;
        }
    }
    for step in 1_u8..=4 {
        let prev = dist_water.clone();
        for iy in 1..(BUF_SIDE - 1) {
            for ix in 1..(BUF_SIDE - 1) {
                let idx = iy * BUF_SIDE + ix;
                if prev[idx] <= step {
                    continue;
                }
                let mut near = false;
                for dy in -1_i32..=1 {
                    for dx in -1_i32..=1 {
                        let nidx = (iy as i32 + dy) as usize * BUF_SIDE + (ix as i32 + dx) as usize;
                        if prev[nidx] == step - 1 {
                            near = true;
                            break;
                        }
                    }
                    if near {
                        break;
                    }
                }
                if near {
                    dist_water[idx] = step;
                }
            }
        }
    }

    let cn = TILE_CELLS * TILE_CELLS;
    let (mut dry_h, mut terrain_after, mut water_lvl, mut out_bed) = (
        vec![SEA_LEVEL; cn],
        vec![SEA_LEVEL; cn],
        vec![f64::NAN; cn],
        vec![SEA_LEVEL; cn],
    );
    let (mut out_kind, mut out_body, mut out_flow) = (
        vec![SurfaceKind::Land; cn],
        vec![WaterBody::Land; cn],
        vec![FlowClass::Calm; cn],
    );
    let (mut out_bed_mat, mut out_shore_mat) =
        (vec![BedMaterial::None; cn], vec![BedMaterial::None; cn]);
    let mut out_shore_level = vec![0_u16; cn];
    let mut out_wadi = vec![false; cn];
    let mut out_island = vec![false; cn];
    let mut out_inland_pit = vec![false; cn];
    let mut out_calm = vec![1.0_f32; cn];
    let mut out_cave = vec![None; cn];
    let (mut oxbows, mut swamp_cells_n, mut salt_cells, mut wadi_cells_n, mut estuaries) =
        (0usize, 0usize, 0usize, 0usize, 0usize);

    for lz in 0..TILE_CELLS {
        for lx in 0..TILE_CELLS {
            let s = (RASTER_HALO + lz) * BUF_SIDE + (RASTER_HALO + lx);
            let d = lz * TILE_CELLS + lx;
            dry_h[d] = heights[s];
            terrain_after[d] = terrain[s];
            water_lvl[d] = water[s];
            out_bed[d] = bed[s];
            out_kind[d] = new_kind[s];
            out_body[d] = new_body[s];
            out_flow[d] = new_flow[s];
            out_bed_mat[d] = new_bed_mat[s];
            out_shore_mat[d] = new_shore_mat[s];
            out_wadi[d] = buf_wadi[s] && !water[s].is_finite();
            out_island[d] = buf_island[s] && !water[s].is_finite();
            out_inland_pit[d] = heights[s] < SEA_LEVEL && is_active_water(s);
            if out_wadi[d] {
                out_kind[d] = SurfaceKind::DryBasin;
                out_body[d] = WaterBody::DryBasin;
                out_shore_mat[d] = BedMaterial::Sand;
                let wx = (core_gx0 + lx as i32) as f64 * CELL_BLOCKS_F;
                let wz = (core_gz0 + lz as i32) as f64 * CELL_BLOCKS_F;
                let n = value_noise_2d(seed, wx + 37.0, wz - 59.0, 19.0);
                out_bed_mat[d] = if n < 0.45 {
                    BedMaterial::Gravel
                } else if n < 0.75 {
                    BedMaterial::Sand
                } else {
                    BedMaterial::Underwash
                };
            }
            let dc = f64::from(dist_water[s]);
            out_calm[d] = if dist_water[s] == 0 {
                0.0
            } else {
                calm_from_edge_blocks((dc * 2.0 - 1.0).max(0.0))
            };
            if is_active_water(s) {
                let level_i = water[s].round() as i32;
                if level_i > SEA_LEVEL as i32 {
                    let bed_i = (bed[s].floor() as i32).min(level_i - 2);
                    out_cave[d] = Some((bed_i - 5, bed_i));
                }
                match new_body[s] {
                    WaterBody::Oxbow => oxbows += 1,
                    WaterBody::Swamp => swamp_cells_n += 1,
                    WaterBody::SaltLake => salt_cells += 1,
                    WaterBody::River if water[s] <= SEA_LEVEL + 1e-6 => estuaries += 1,
                    _ => {}
                }
            } else if dist_water[s] == 1 {
                // Пещерный щит только для берегов воды выше уровня моря
                // (реки на уровне моря не запечатываем — вода может красиво
                // сливаться в пещеру водопадом).
                let gz = (RASTER_HALO + lz) as i32;
                let gx = (RASTER_HALO + lx) as i32;
                let mut max_lvl = i32::MIN;
                let mut min_bed = i32::MAX;
                for dy in -1_i32..=1 {
                    for dx in -1_i32..=1 {
                        let nidx = (gz + dy) as usize * BUF_SIDE + (gx + dx) as usize;
                        if is_active_water(nidx) {
                            max_lvl = max_lvl.max(water[nidx].round() as i32);
                            min_bed = min_bed.min(bed[nidx].floor() as i32);
                        }
                    }
                }
                if max_lvl > SEA_LEVEL as i32 && min_bed < i32::MAX {
                    out_cave[d] = Some((min_bed - 5, max_lvl - 1));
                }
            } else if terrain[s] < SEA_LEVEL - 0.25
                && dist_water[s] > 1
                && !(heights[s] < SEA_LEVEL
                    && hs.is_ocean_fine(core_gx0 + lx as i32, core_gz0 + lz as i32))
            {
                // Сухая колонка ниже уровня моря: либо наш рельеф срезал
                // её (исходная высота >= 63), либо природная сухая
                // котловина W2 (высота < 63, но не океан). Ванильный
                // аквайфер не должен заливать её «колодцем» на Y=62 —
                // запечатываем мелкую приповерхностную полосу (аудит 0_5_2;
                // реальные океанские колонки не трогаем).
                out_cave[d] = Some((SEA_LEVEL as i32 - 8, SEA_LEVEL as i32 + 1));
            }
            if out_wadi[d] {
                wadi_cells_n += 1;
            }
        }
    }

    // Dry shore cells: material and water level of the highest neighboring
    // water column, so beaches and the mod's shore pass work seamlessly even
    // on the very edge of a tile.
    for lz in 0..TILE_CELLS {
        for lx in 0..TILE_CELLS {
            let d = lz * TILE_CELLS + lx;
            let s = (RASTER_HALO + lz) * BUF_SIDE + (RASTER_HALO + lx);
            if is_active_water(s) {
                let lvl = water[s].max(0.0).round().clamp(0.0, u16::MAX as f64);
                out_shore_level[d] = lvl as u16;
                continue;
            }
            let mut best_lvl = f64::NEG_INFINITY;
            let mut best_mat = BedMaterial::None;
            for dy in -1_i32..=1 {
                for dx in -1_i32..=1 {
                    if dx == 0 && dy == 0 {
                        continue;
                    }
                    let (nx, nz) = (
                        (RASTER_HALO + lx) as i32 + dx,
                        (RASTER_HALO + lz) as i32 + dy,
                    );
                    if nx < 0 || nz < 0 || nx >= BUF_SIDE as i32 || nz >= BUF_SIDE as i32 {
                        continue;
                    }
                    let nidx = nz as usize * BUF_SIDE + nx as usize;
                    if is_active_water(nidx) && water[nidx] > best_lvl {
                        best_lvl = water[nidx];
                        best_mat = new_shore_mat[nidx];
                    }
                }
            }
            if best_lvl.is_finite() {
                out_shore_mat[d] = best_mat;
                let lvl = best_lvl.max(0.0).round().clamp(0.0, u16::MAX as f64);
                out_shore_level[d] = lvl as u16;
            }
        }
    }

    let mut narrowed_stations = 0usize;
    let mut total_stations = 0usize;
    let mut river_lakes = 0usize;
    for pw in ws_store.plates.values() {
        for bc in pw.built.iter().flatten() {
            narrowed_stations += bc.narrowed_stations;
            total_stations += bc.total_stations;
            river_lakes += bc.river_lakes_count;
        }
    }

    // Сетки с ореолом для бесшовной билинейной интерполяции и угловой кромки.
    // ВАЖНО: `heights[s]` (VanillaTerrain::surface_rect_dry) уже содержит
    // `old_blended_noise`. При `calm > 0` движок игры добавляет его второй раз,
    // задирая сушу на +3..+7 блоков (подтверждено сверкой с 0_5_4_2 / 0_5_4_3).
    // Поэтому вычитаем `calm * (heights[s] - base_dry)` — на воде и берегу
    // (calm=0) отдаётся точный `terrain[s]`, на суше (calm=1) — гладкий `dry_s`,
    // после чего Horizon сам добавляет 3D-шум ровно один раз.
    let mut surface_grid = vec![SEA_LEVEL as f32; GRID_SIDE * GRID_SIDE];
    let mut calm_grid = vec![1.0_f32; GRID_SIDE * GRID_SIDE];
    // Вычисляем гладкий `dry_surface_at` на прореженной сетке 4 блоков (33×33)
    // и билинейно интерполируем — экономит 16× вызовов при ошибке < 0.05 бл.
    const DRY_STEP: usize = 4;
    const DRY_SIDE: usize = (GRID_SIDE - 1) / DRY_STEP + 1;
    let mut dry_coarse = vec![SEA_LEVEL; DRY_SIDE * DRY_SIDE];
    for dz in 0..DRY_SIDE {
        let wz = f64::from((core_gz0 + (dz * DRY_STEP) as i32) * CELL_BLOCKS);
        for dx in 0..DRY_SIDE {
            let wx = f64::from((core_gx0 + (dx * DRY_STEP) as i32) * CELL_BLOCKS);
            dry_coarse[dz * DRY_SIDE + dx] =
                hs.g.dry_surface_at(wx, wz)
                    .ok()
                    .flatten()
                    .unwrap_or(f64::NAN);
        }
    }
    for lz in 0..GRID_SIDE {
        let cz0 = (lz / DRY_STEP).min(DRY_SIDE - 1);
        let cz1 = (cz0 + 1).min(DRY_SIDE - 1);
        let tz = (lz - cz0 * DRY_STEP) as f64 / DRY_STEP as f64;
        for lx in 0..GRID_SIDE {
            let cx0 = (lx / DRY_STEP).min(DRY_SIDE - 1);
            let cx1 = (cx0 + 1).min(DRY_SIDE - 1);
            let tx = (lx - cx0 * DRY_STEP) as f64 / DRY_STEP as f64;
            let s = (RASTER_HALO + lz) * BUF_SIDE + (RASTER_HALO + lx);
            let gi = lz * GRID_SIDE + lx;
            let dc = f64::from(dist_water[s]);
            let c = if dist_water[s] == 0 {
                0.0_f32
            } else {
                calm_from_edge_blocks((dc * 2.0 - 1.0).max(0.0))
            };
            calm_grid[gi] = c;
            let mut sy = terrain[s];
            if c > 0.0 && heights[s] >= SEA_LEVEL {
                let d00 = dry_coarse[cz0 * DRY_SIDE + cx0];
                let d10 = dry_coarse[cz0 * DRY_SIDE + cx1];
                let d01 = dry_coarse[cz1 * DRY_SIDE + cx0];
                let d11 = dry_coarse[cz1 * DRY_SIDE + cx1];
                if d00.is_finite() && d10.is_finite() && d01.is_finite() && d11.is_finite() {
                    let a = d00 + (d10 - d00) * tx;
                    let b = d01 + (d11 - d01) * tx;
                    let base_dry = a + (b - a) * tz;
                    if base_dry >= SEA_LEVEL - 4.0 {
                        sy -= f64::from(c) * (heights[s] - base_dry);
                    }
                }
            }
            surface_grid[gi] = sy as f32;
        }
    }
    let mut ext_wet = vec![0_u8; EXT_SIDE * EXT_SIDE];
    let mut ext_terrain = vec![SEA_LEVEL as f32; EXT_SIDE * EXT_SIDE];
    for lz in -1_i32..=(TILE_CELLS as i32) {
        for lx in -1_i32..=(TILE_CELLS as i32) {
            let s = ((RASTER_HALO as i32 + lz) as usize) * BUF_SIDE
                + (RASTER_HALO as i32 + lx) as usize;
            let ei = ((lz + 1) as usize) * EXT_SIDE + (lx + 1) as usize;
            ext_terrain[ei] = terrain[s] as f32;
            let wet = if is_active_water(s) {
                let level_i = water[s].round() as i32;
                level_i > SEA_LEVEL as i32
                    || (level_i == SEA_LEVEL as i32 && new_kind[s] == SurfaceKind::River)
            } else {
                false
            };
            ext_wet[ei] = u8::from(wet);
        }
    }

    // Расстояние (в блоках) до новой пресной воды и до устьевой воды:
    // чебышёвский BFS по буферу (ореол 20 клеток >> 12 клеток радиуса,
    // поэтому границы тайла видят соседние реки с запасом). Нужно биомам
    // (`gallery_strength` / мангры) на клетках -1..=TILE_CELLS.
    let (fresh_dist_grid, est_dist_grid) = {
        const MAX_D_CELLS: u16 = 12;
        let bfs = |sources: &[usize]| -> Vec<u16> {
            let mut dist = vec![u16::MAX; bn];
            let mut queue: VecDeque<usize> = VecDeque::with_capacity(1024);
            for &idx in sources {
                dist[idx] = 0;
                queue.push_back(idx);
            }
            while let Some(idx) = queue.pop_front() {
                let d = dist[idx];
                if d >= MAX_D_CELLS {
                    continue;
                }
                let (ix, iz) = (idx % BUF_SIDE, idx / BUF_SIDE);
                for dz in -1_i32..=1 {
                    for dx in -1_i32..=1 {
                        if dx == 0 && dz == 0 {
                            continue;
                        }
                        let (nx, nz) = (ix as i32 + dx, iz as i32 + dz);
                        if nx < 0 || nz < 0 || nx >= BUF_SIDE as i32 || nz >= BUF_SIDE as i32 {
                            continue;
                        }
                        let nidx = nz as usize * BUF_SIDE + nx as usize;
                        if dist[nidx] > d + 1 {
                            dist[nidx] = d + 1;
                            queue.push_back(nidx);
                        }
                    }
                }
            }
            dist
        };
        let mut fresh_sources: Vec<usize> = Vec::new();
        let mut est_sources: Vec<usize> = Vec::new();
        for idx in 0..bn {
            if !is_active_water(idx) {
                continue;
            }
            if matches!(new_kind[idx], SurfaceKind::River | SurfaceKind::Lake) {
                fresh_sources.push(idx);
                if new_kind[idx] == SurfaceKind::River && water[idx] <= SEA_LEVEL + 1e-6 {
                    est_sources.push(idx);
                }
            }
        }
        let fresh_d = bfs(&fresh_sources);
        let est_d = bfs(&est_sources);
        let mut fresh_grid = vec![f32::MAX; EXT_SIDE * EXT_SIDE];
        let mut est_grid = vec![f32::MAX; EXT_SIDE * EXT_SIDE];
        for lz in -1_i32..=(TILE_CELLS as i32) {
            for lx in -1_i32..=(TILE_CELLS as i32) {
                let s = ((RASTER_HALO as i32 + lz) as usize) * BUF_SIDE
                    + (RASTER_HALO as i32 + lx) as usize;
                let ei = ((lz + 1) as usize) * EXT_SIDE + (lx + 1) as usize;
                if fresh_d[s] != u16::MAX {
                    fresh_grid[ei] = fresh_d[s] as f32 * CELL_BLOCKS_F as f32;
                }
                if est_d[s] != u16::MAX {
                    est_grid[ei] = est_d[s] as f32 * CELL_BLOCKS_F as f32;
                }
            }
        }
        (fresh_grid, est_grid)
    };

    // 1-блочная речная поправка: кромка/дно/берег/пойма/calm по станциям
    // мировых цепочек (чистая функция от (x,z), бесшовно на границах тайлов).
    let block_n = (TILE_BLOCKS as usize) * (TILE_BLOCKS as usize);
    let mut river_block_terrain = vec![f32::NAN; block_n];
    let mut river_block_calm = vec![f32::NAN; block_n];
    let mut river_block_cols: HashMap<u32, WaterColumn> = HashMap::new();
    if !river_stations.is_empty() {
        let edge_seed = litho_core::seed::subseed(seed as u64, "water.river.edge");
        let bed_seed = litho_core::seed::subseed(seed as u64, "water.river.bed");
        let mut buckets: HashMap<(i32, i32), Vec<usize>> = HashMap::new();
        for (i, st) in river_stations.iter().enumerate() {
            let key = ((st.px / 16.0).floor() as i32, (st.pz / 16.0).floor() as i32);
            buckets.entry(key).or_default().push(i);
        }
        let grid_bilinear = |grid: &[f32], fx: f64, fz: f64| -> f32 {
            let fx = fx.clamp(0.0, (GRID_SIDE - 1) as f64);
            let fz = fz.clamp(0.0, (GRID_SIDE - 1) as f64);
            let ix = fx.floor() as usize;
            let iz = fz.floor() as usize;
            let ix1 = (ix + 1).min(GRID_SIDE - 1);
            let iz1 = (iz + 1).min(GRID_SIDE - 1);
            let tx = (fx - ix as f64) as f32;
            let tz = (fz - iz as f64) as f32;
            let a = grid[iz * GRID_SIDE + ix];
            let b = grid[iz * GRID_SIDE + ix1];
            let c = grid[iz1 * GRID_SIDE + ix];
            let d = grid[iz1 * GRID_SIDE + ix1];
            a + (b - a) * tx + (c - a) * tz + (a - b - c + d) * tx * tz
        };
        let t_erb = Instant::now();
        for cz_i in 0..TILE_CELLS {
            for cx_i in 0..TILE_CELLS {
                let d_cell = cz_i * TILE_CELLS + cx_i;
                let s = (RASTER_HALO + cz_i) * BUF_SIDE + (RASTER_HALO + cx_i);
                if !(water[s].is_finite() || dist_water[s] <= 4) {
                    continue;
                }
                if out_island[d_cell] || out_wadi[d_cell] {
                    continue;
                }
                if matches!(
                    out_kind[d_cell],
                    SurfaceKind::Lake | SurfaceKind::SaltLake | SurfaceKind::Swamp
                ) {
                    continue;
                }
                let base_wet_cell = water[s].is_finite();
                for bz_l in 0..2_usize {
                    for bx_l in 0..2_usize {
                        let lx = cx_i * 2 + bx_l;
                        let lz = cz_i * 2 + bz_l;
                        let bi = lz * (TILE_BLOCKS as usize) + lx;
                        let wx = core_gx0 * CELL_BLOCKS + lx as i32;
                        let wz = core_gz0 * CELL_BLOCKS + lz as i32;
                        let Some(ev) = eval_river_block(
                            seed,
                            edge_seed,
                            bed_seed,
                            &river_stations,
                            &buckets,
                            wx,
                            wz,
                        ) else {
                            continue;
                        };
                        let fx = (lx as f64 + 0.5) / CELL_BLOCKS_F;
                        let fz = (lz as f64 + 0.5) / CELL_BLOCKS_F;
                        let base_terrain = f64::from(grid_bilinear(&surface_grid, fx, fz));
                        let base_calm = f64::from(grid_bilinear(&calm_grid, fx, fz));
                        if ev.wet {
                            let level_i = ev.level.round() as i32;
                            let bed_i = (ev.bed.floor() as i32).min(level_i - 1);
                            let surface_i = (base_terrain.round() as i32).max(level_i);
                            river_block_cols.insert(
                                bi as u32,
                                WaterColumn {
                                    level: level_i,
                                    bed: bed_i,
                                    surface: surface_i,
                                    kind: SurfaceKind::River,
                                    body: WaterBody::River,
                                    flow: ev.flow,
                                    bed_mat: ev.bed_mat,
                                    shore_mat: ev.shore_mat,
                                    wall_exempt: false,
                                    shore_level: 0,
                                },
                            );
                            river_block_terrain[bi] = ev.bed as f32;
                            river_block_calm[bi] = 0.0;
                        } else {
                            if ev.d_wet <= 3.0 || base_wet_cell {
                                let shore_level =
                                    ev.level.round().clamp(0.0, u16::MAX as f64) as u16;
                                let has_shore = ev.d_wet <= 3.0;
                                river_block_cols.insert(
                                    bi as u32,
                                    WaterColumn {
                                        level: WaterColumn::NONE,
                                        bed: 0,
                                        surface: base_terrain.round() as i32,
                                        kind: SurfaceKind::Land,
                                        body: WaterBody::Land,
                                        flow: FlowClass::Calm,
                                        bed_mat: BedMaterial::None,
                                        shore_mat: if has_shore {
                                            ev.shore_mat
                                        } else {
                                            BedMaterial::None
                                        },
                                        wall_exempt: false,
                                        shore_level: if has_shore { shore_level } else { 0 },
                                    },
                                );
                            }
                            if ev.d_wet <= 8.0 {
                                let cut = base_terrain + (ev.tgt - base_terrain) * ev.w;
                                let cut = cut.min(base_terrain);
                                let blend = ((8.0 - ev.d_wet) / 3.0).clamp(0.0, 1.0);
                                let mut final_t = base_terrain + (cut - base_terrain) * blend;
                                let (scx, scz) = (
                                    RASTER_HALO as i32 + cx_i as i32,
                                    RASTER_HALO as i32 + cz_i as i32,
                                );
                                let mut nb_req_s = f64::NEG_INFINITY;
                                for dz_s in -1_i32..=1 {
                                    for dx_s in -1_i32..=1 {
                                        let (nx, nz) = (scx + dx_s, scz + dz_s);
                                        if nx < 0
                                            || nz < 0
                                            || nx >= BUF_SIDE as i32
                                            || nz >= BUF_SIDE as i32
                                        {
                                            continue;
                                        }
                                        let nidx = nz as usize * BUF_SIDE + nx as usize;
                                        if water[nidx].is_finite() {
                                            nb_req_s = nb_req_s
                                                .max(cell_bank_req(&water, &new_flow, nidx));
                                        }
                                    }
                                }
                                let floor_b = ev.bank_level.max(nb_req_s).max(SEA_LEVEL - 1.0);
                                final_t = final_t.max(floor_b);
                                river_block_terrain[bi] = final_t as f32;
                            }
                            if ev.d_wet <= 6.5 {
                                let blend = ((6.5 - ev.d_wet) / 1.5).clamp(0.0, 1.0);
                                let c = base_calm + (f64::from(ev.calm) - base_calm) * blend;
                                river_block_calm[bi] = c.clamp(0.0, 1.0) as f32;
                            }
                        }
                    }
                }
            }
        }
        add_ns(&T_EVAL_RIVER_BLOCK, t_erb);
    }

    TileDebugSnapshot {
        dry_h,
        terrain_after,
        water_lvl,
        bed: out_bed,
        kind: out_kind,
        body: out_body,
        flow: out_flow,
        bed_mat: out_bed_mat,
        shore_mat: out_shore_mat,
        shore_level: out_shore_level,
        is_wadi: out_wadi,
        is_island: out_island,
        is_inland_pit: out_inland_pit,
        calm: out_calm,
        cave_band: out_cave,
        surface_grid,
        calm_grid,
        ext_wet,
        ext_terrain,
        fresh_dist: fresh_dist_grid,
        est_dist: est_dist_grid,
        buf_terrain: terrain,
        buf_water: water,
        buf_kind: new_kind,
        river_block_terrain,
        river_block_calm,
        river_block_cols,
        build_ms: t0.elapsed().as_secs_f64() * 1000.0,
        narrowed_stations,
        total_stations,
        river_lakes,
        estuaries,
        oxbows,
        swamp_cells: swamp_cells_n,
        salt_lake_cells: salt_cells,
        wadi_cells: wadi_cells_n,
    }
}

// ---------------------------------------------------------------------------
// Публичный API для мода и глобальный потокобезопасный кеш тайлов.
// ---------------------------------------------------------------------------

/// Включает единый бесшовный движок рек и озёр целиком.
pub const AB_TEST_ACTIVE: bool = true;

/// Максимум тайлов 256×256 в глобальном LRU-кеше (ключ: seed, mode, version, tx, tz).
const MAX_CACHED_TILES: usize = 256;
/// Максимум движков (по одному на seed/mode/version) в глобальном LRU-кеше.
const MAX_CACHED_ENGINES: usize = 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct TileKey {
    seed: i64,
    mode: Mode,
    version: GenVersion,
    tx: i32,
    tz: i32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct EngineKey {
    seed: i64,
    mode: Mode,
    version: GenVersion,
}

/// Движок мира: создаётся на `(seed, mode, version)` и строит тайлы 256×256.
///
/// Внутри держит ограниченные кеши страниц высот, бассейнов плит и чаш;
/// для честного аудита швов песочница создаёт отдельный пустой `WorldEngine`
/// на каждый соседний тайл.
pub struct WorldEngine {
    seed: i64,
    mode: Mode,
    version: GenVersion,
    g: Arc<Generator>,
    hs: HeightStore,
    ws_store: WatershedStore,
    basin_store: BasinStore,
    swamp_store: SwampStore,
}

impl WorldEngine {
    pub fn new(seed: i64, mode: Mode, version: GenVersion) -> Result<Self, String> {
        let g = Generator::new(seed, mode, version).map_err(|e| format!("generator: {e}"))?;
        Self::from_generator(seed, mode, version, g)
    }

    fn from_generator(
        seed: i64,
        mode: Mode,
        version: GenVersion,
        generator: Generator,
    ) -> Result<Self, String> {
        let g = Arc::new(generator);
        let vt = Arc::new(VanillaTerrain::new(seed)?);
        let hs = HeightStore::new(Arc::clone(&g), vt, mode);
        Ok(Self {
            seed,
            mode,
            version,
            g,
            hs,
            ws_store: WatershedStore::new(),
            basin_store: BasinStore::new(),
            swamp_store: SwampStore::new(),
        })
    }

    pub fn seed(&self) -> i64 {
        self.seed
    }

    pub fn mode(&self) -> Mode {
        self.mode
    }

    pub fn version(&self) -> GenVersion {
        self.version
    }

    /// Строит тайл 256×256 блоков (128×128 клеток шага 2 блока) и возвращает
    /// полный снимок для отладки/рендера/метрик.
    pub fn build_tile(&mut self, tx: i32, tz: i32) -> TileDebugSnapshot {
        build_seamless_tile(
            self.seed,
            &mut self.hs,
            &mut self.ws_store,
            &mut self.basin_store,
            &mut self.swamp_store,
            tx,
            tz,
        )
    }
}

struct GameTile {
    columns: Vec<WaterColumn>,
    surface_y: Vec<f32>,
    calm: Vec<f32>,
    cave_band: Vec<Option<(i32, i32)>>,
    /// `(TILE_CELLS+1)^2` поверхность по углам клеток: билинейная
    /// интерполяция даёт честные 1-блочные координаты.
    surface_grid: Vec<f32>,
    /// То же для маски спокойствия.
    calm_grid: Vec<f32>,
    /// `(TILE_CELLS+2)^2` мокрость клеток -1..=TILE_CELLS для угловой кромки.
    ext_wet: Vec<u8>,
    /// Расстояние до новой пресной воды в блоках (`f32::MAX` — далеко).
    fresh_dist: Vec<f32>,
    /// Расстояние до устьевой воды в блоках.
    est_dist: Vec<f32>,
    /// 1-блочные речные поправки (256×256).
    block_terrain: Vec<f32>,
    block_calm: Vec<f32>,
    block_cols: HashMap<u32, WaterColumn>,
}

impl GameTile {
    fn from_snapshot(snap: &TileDebugSnapshot) -> Self {
        let n = TILE_CELLS * TILE_CELLS;
        let mut columns = vec![WaterColumn::default(); n];
        let mut surface_y = vec![SEA_LEVEL as f32; n];
        let mut calm = vec![1.0_f32; n];
        for d in 0..n {
            surface_y[d] = snap.terrain_after[d] as f32;
            calm[d] = snap.calm[d];
            let lvl = snap.water_lvl[d];
            let wet = lvl.is_finite() && (snap.dry_h[d] >= SEA_LEVEL || snap.is_inland_pit[d]);
            if wet {
                let level_i = lvl.round() as i32;
                let is_river = snap.kind[d] == SurfaceKind::River;
                if level_i > SEA_LEVEL as i32 || (level_i == SEA_LEVEL as i32 && is_river) {
                    let bed_i = (snap.bed[d].floor() as i32).min(level_i - 1);
                    let surface_i = snap.dry_h[d].round() as i32;
                    columns[d] = WaterColumn {
                        level: level_i,
                        bed: bed_i,
                        surface: surface_i,
                        kind: snap.kind[d],
                        body: snap.body[d],
                        flow: snap.flow[d],
                        bed_mat: snap.bed_mat[d],
                        shore_mat: snap.shore_mat[d],
                        wall_exempt: false,
                        shore_level: 0,
                    };
                }
            } else if snap.is_wadi[d] {
                // Сухое вади: без воды, но с материалами дна и берега,
                // чтобы игра красила дно русла пятнами, а песочница
                // показывала те же блоки.
                columns[d] = WaterColumn {
                    kind: SurfaceKind::DryBasin,
                    body: WaterBody::DryBasin,
                    bed_mat: snap.bed_mat[d],
                    shore_mat: snap.shore_mat[d],
                    shore_level: snap.shore_level[d],
                    ..WaterColumn::default()
                };
            } else {
                columns[d] = WaterColumn {
                    shore_mat: snap.shore_mat[d],
                    shore_level: snap.shore_level[d],
                    ..WaterColumn::default()
                };
            }
        }
        Self {
            columns,
            surface_y,
            calm,
            cave_band: snap.cave_band.clone(),
            surface_grid: snap.surface_grid.clone(),
            calm_grid: snap.calm_grid.clone(),
            ext_wet: snap.ext_wet.clone(),
            fresh_dist: snap.fresh_dist.clone(),
            est_dist: snap.est_dist.clone(),
            block_terrain: snap.river_block_terrain.clone(),
            block_calm: snap.river_block_calm.clone(),
            block_cols: snap.river_block_cols.clone(),
        }
    }

    /// Билинейная выборка сетки `side × side` в дробных координатах сетки.
    fn grid_bilinear(grid: &[f32], side: usize, fx: f64, fz: f64) -> f32 {
        let fx = fx.clamp(0.0, (side - 1) as f64);
        let fz = fz.clamp(0.0, (side - 1) as f64);
        let ix = fx.floor() as usize;
        let iz = fz.floor() as usize;
        let ix1 = (ix + 1).min(side - 1);
        let iz1 = (iz + 1).min(side - 1);
        let tx = (fx - ix as f64) as f32;
        let tz = (fz - iz as f64) as f32;
        let a = grid[iz * side + ix];
        let b = grid[iz * side + ix1];
        let c = grid[iz1 * side + ix];
        let d = grid[iz1 * side + ix1];
        a + (b - a) * tx + (c - a) * tz + (a - b - c + d) * tx * tz
    }

    fn ext_index(cell_x: i32, cell_z: i32) -> usize {
        ((cell_z + 1) as usize) * EXT_SIDE + (cell_x + 1) as usize
    }

    fn ext_wet_at(&self, cell_x: i32, cell_z: i32) -> bool {
        if !(-1..=(TILE_CELLS as i32)).contains(&cell_x)
            || !(-1..=(TILE_CELLS as i32)).contains(&cell_z)
        {
            return false;
        }
        self.ext_wet[Self::ext_index(cell_x, cell_z)] != 0
    }

    /// Субпиксельное сглаживание диагональной «лесенки 2×2»: у блока у
    /// внешнего угла мокрой клетки оба ортогональных соседа-клетки сухие —
    /// срезаем угол (блок становится сушей), но только если билинейная
    /// поверхность там стоит выше уровня воды (0 протечек). Воду в сухие
    /// клетки не добавляем никогда.
    fn water_column_smoothed(
        &self,
        lx: i32,
        lz: i32,
        level: i32,
        base: WaterColumn,
    ) -> WaterColumn {
        if level == WaterColumn::NONE {
            return base;
        }
        let (cf, cz) = (lx >> 1, lz >> 1);
        let (bx, bz) = (lx & 1, lz & 1);
        let sx = if bx == 1 { 1_i32 } else { -1 };
        let sz = if bz == 1 { 1_i32 } else { -1 };
        let (nb_x, nb_z) = (cf + sx, cz + sz);
        if self.ext_wet_at(nb_x, cz) || self.ext_wet_at(cf, nb_z) {
            return base;
        }
        // Поверхность в центре блока — та же билинейная, что видит
        // плотность (`terrain_fields`).
        let fx = (f64::from(lx) + 0.5) / CELL_BLOCKS_F;
        let fz = (f64::from(lz) + 0.5) / CELL_BLOCKS_F;
        let surf = f64::from(Self::grid_bilinear(&self.surface_grid, GRID_SIDE, fx, fz));
        if surf < f64::from(level) + 0.2 {
            return base;
        }
        // Срез угла: блок — сухой берег с материалами клетки.
        WaterColumn {
            shore_mat: base.shore_mat,
            shore_level: level.clamp(0, u16::MAX as i32) as u16,
            ..WaterColumn::default()
        }
    }
}

struct GlobalCache {
    engines: LruMap<EngineKey, Arc<Mutex<WorldEngine>>>,
    tiles: LruMap<TileKey, Arc<GameTile>>,
}

impl GlobalCache {
    fn new() -> Self {
        Self {
            engines: LruMap::new(MAX_CACHED_ENGINES),
            tiles: LruMap::new(MAX_CACHED_TILES),
        }
    }
}

static CACHE: LazyLock<Mutex<GlobalCache>> = LazyLock::new(|| Mutex::new(GlobalCache::new()));

fn get_tile(
    seed: i64,
    mode: Mode,
    version: GenVersion,
    generator: &Generator,
    tx: i32,
    tz: i32,
) -> Option<Arc<GameTile>> {
    let key = TileKey {
        seed,
        mode,
        version,
        tx,
        tz,
    };
    let engine = {
        let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(tile) = cache.tiles.get(&key) {
            return Some(tile);
        }
        let ekey = EngineKey {
            seed,
            mode,
            version,
        };
        if let Some(engine) = cache.engines.get(&ekey) {
            engine
        } else {
            let engine =
                WorldEngine::from_generator(seed, mode, version, generator.clone()).ok()?;
            let engine = Arc::new(Mutex::new(engine));
            cache.engines.insert(ekey, Arc::clone(&engine));
            engine
        }
    };
    let snapshot = {
        let mut engine = engine.lock().unwrap_or_else(|e| e.into_inner());
        // Двойная проверка под локом движка: пока ждали мьютекс, другой
        // поток мог уже собрать этот же тайл. Порядок локов строго
        // `engine -> CACHE` (CACHE освобождён выше), дедлока нет.
        if let Some(existing) = CACHE
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .tiles
            .get(&key)
        {
            return Some(existing);
        }
        engine.build_tile(tx, tz)
    };
    let tile = Arc::new(GameTile::from_snapshot(&snapshot));
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(existing) = cache.tiles.get(&key) {
        return Some(existing);
    }
    cache.tiles.insert(key, Arc::clone(&tile));
    Some(tile)
}

fn dry_fallback(generator: &Generator, x: i32, z: i32) -> (f64, f64) {
    let sy = generator
        .dry_surface_at(f64::from(x), f64::from(z))
        .ok()
        .flatten()
        .unwrap_or(SEA_LEVEL);
    (sy, 1.0)
}

/// Локальные координаты блока внутри тайла 256×256: `(tx, tz, lx, lz, idx)`,
/// где `lx`/`lz` — блоки 0..=255, `idx` — клетка 2×2 блока в сетке 128×128.
fn tile_cell_local(x: i32, z: i32) -> (i32, i32, i32, i32, usize) {
    let tx = x.div_euclid(TILE_BLOCKS);
    let tz = z.div_euclid(TILE_BLOCKS);
    let lx = x - tx * TILE_BLOCKS;
    let lz = z - tz * TILE_BLOCKS;
    let idx = (lz >> 1) as usize * TILE_CELLS + (lx >> 1) as usize;
    (tx, tz, lx, lz, idx)
}

fn get_tile_cached_only(
    seed: i64,
    mode: Mode,
    version: GenVersion,
    tx: i32,
    tz: i32,
) -> Option<Arc<GameTile>> {
    let key = TileKey {
        seed,
        mode,
        version,
        tx,
        tz,
    };
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    cache.tiles.get(&key)
}

/// Лёгкий хендл готового тайла `256×256` для пакетных проходов по чанку:
/// позволяет брать `CACHE.lock()` 1–4 раза на чанк вместо 300–500 раз.
#[derive(Clone)]
pub struct TileHandle {
    tx: i32,
    tz: i32,
    tile: Arc<GameTile>,
}

impl TileHandle {
    #[inline]
    pub fn contains(&self, x: i32, z: i32) -> bool {
        x.div_euclid(TILE_BLOCKS) == self.tx && z.div_euclid(TILE_BLOCKS) == self.tz
    }

    #[inline]
    fn local(&self, x: i32, z: i32) -> (i32, i32, usize) {
        let lx = x - self.tx * TILE_BLOCKS;
        let lz = z - self.tz * TILE_BLOCKS;
        let idx = (lz >> 1) as usize * TILE_CELLS + (lx >> 1) as usize;
        (lx, lz, idx)
    }

    #[inline]
    pub fn terrain_fields(&self, x: i32, z: i32) -> (f64, f64) {
        let (lx, lz, _idx) = self.local(x, z);
        tile_terrain_fields(&self.tile, lx, lz)
    }

    #[inline]
    pub fn water_column(&self, x: i32, z: i32) -> WaterColumn {
        let (lx, lz, idx) = self.local(x, z);
        tile_water_column(&self.tile, lx, lz, idx)
    }

    #[inline]
    pub fn cave_band(&self, x: i32, z: i32) -> Option<(i32, i32)> {
        let (_lx, _lz, idx) = self.local(x, z);
        self.tile.cave_band[idx]
    }

    pub fn biome_override(&self, generator: &Generator, x: i32, z: i32) -> Option<BiomeHint> {
        let (lx, lz, idx) = self.local(x, z);
        tile_biome_override(&self.tile, self.tx, self.tz, lx, lz, idx, generator, x, z)
    }
}

/// Получить хендл тайла для мировых координат `(x, z)` (строит тайл при промахе кеша).
pub fn tile_for_block(
    seed: i64,
    mode: Mode,
    version: GenVersion,
    generator: &Generator,
    x: i32,
    z: i32,
) -> Option<TileHandle> {
    let tx = x.div_euclid(TILE_BLOCKS);
    let tz = z.div_euclid(TILE_BLOCKS);
    let tile = get_tile(seed, mode, version, generator, tx, tz)?;
    Some(TileHandle { tx, tz, tile })
}

#[inline]
fn tile_water_column(tile: &GameTile, lx: i32, lz: i32, idx: usize) -> WaterColumn {
    let bi = lz as usize * TILE_BLOCKS as usize + lx as usize;
    if let Some(col) = tile.block_cols.get(&(bi as u32)) {
        return *col;
    }
    let base = tile.columns[idx];
    tile.water_column_smoothed(lx, lz, base.level, base)
}

#[inline]
fn tile_terrain_fields(tile: &GameTile, lx: i32, lz: i32) -> (f64, f64) {
    let fx = (f64::from(lx) + 0.5) / CELL_BLOCKS_F;
    let fz = (f64::from(lz) + 0.5) / CELL_BLOCKS_F;
    let bi = lz as usize * TILE_BLOCKS as usize + lx as usize;
    let mut sy = f64::from(GameTile::grid_bilinear(
        &tile.surface_grid,
        GRID_SIDE,
        fx,
        fz,
    ));
    let mut calm = f64::from(GameTile::grid_bilinear(&tile.calm_grid, GRID_SIDE, fx, fz));
    if bi < tile.block_terrain.len() {
        let bt = tile.block_terrain[bi];
        if bt.is_finite() {
            sy = f64::from(bt);
        }
        let bc = tile.block_calm[bi];
        if bc.is_finite() {
            calm = f64::from(bc);
        }
    }
    (sy, calm)
}

/// Водная колонка на 1-блочных координатах: базовое значение клетки плюс
/// безопасное субпиксельное сглаживание диагональной лесенки 2×2.
pub fn water_column(
    seed: i64,
    mode: Mode,
    version: GenVersion,
    generator: &Generator,
    x: i32,
    z: i32,
) -> WaterColumn {
    let (tx, tz, lx, lz, idx) = tile_cell_local(x, z);
    match get_tile(seed, mode, version, generator, tx, tz) {
        Some(tile) => tile_water_column(&tile, lx, lz, idx),
        None => WaterColumn::default(),
    }
}

/// Колонка без субпиксельного сглаживания (клетка 2×2 как есть) — для
/// кешей ширины рек и полос пещер, где важна только сама вода.
pub fn water_column_cell(
    seed: i64,
    mode: Mode,
    version: GenVersion,
    generator: &Generator,
    x: i32,
    z: i32,
) -> WaterColumn {
    let (tx, tz, _lx, _lz, idx) = tile_cell_local(x, z);
    match get_tile(seed, mode, version, generator, tx, tz) {
        Some(tile) => tile.columns[idx],
        None => WaterColumn::default(),
    }
}

/// Активная гидрология: при `AB_TEST_ACTIVE` — единый бесшовный движок,
/// иначе — старый генератор. Это единственная точка входа для кешей
/// пещер/каньонов и флоры.
pub fn active_water_column(
    seed: i64,
    mode: Mode,
    version: GenVersion,
    generator: &Generator,
    x: i32,
    z: i32,
) -> WaterColumn {
    if AB_TEST_ACTIVE && version.is_w2() {
        water_column(seed, mode, version, generator, x, z)
    } else {
        generator.water_column(f64::from(x), f64::from(z))
    }
}

pub fn terrain_fields(
    seed: i64,
    mode: Mode,
    version: GenVersion,
    generator: &Generator,
    x: i32,
    z: i32,
) -> (f64, f64) {
    let (tx, tz, lx, lz, _idx) = tile_cell_local(x, z);
    match get_tile(seed, mode, version, generator, tx, tz) {
        Some(tile) => tile_terrain_fields(&tile, lx, lz),
        None => dry_fallback(generator, x, z),
    }
}

pub fn terrain_fields_cached_only(
    seed: i64,
    mode: Mode,
    version: GenVersion,
    generator: &Generator,
    x: i32,
    z: i32,
) -> (f64, f64) {
    let (tx, tz, lx, lz, _idx) = tile_cell_local(x, z);
    match get_tile_cached_only(seed, mode, version, tx, tz) {
        Some(tile) => tile_terrain_fields(&tile, lx, lz),
        None => dry_fallback(generator, x, z),
    }
}

pub fn cave_band(
    seed: i64,
    mode: Mode,
    version: GenVersion,
    generator: &Generator,
    x: i32,
    z: i32,
) -> Option<(i32, i32)> {
    let (tx, tz, _lx, _lz, idx) = tile_cell_local(x, z);
    get_tile(seed, mode, version, generator, tx, tz).and_then(|tile| tile.cave_band[idx])
}

pub fn cave_band_cached_only(
    seed: i64,
    mode: Mode,
    version: GenVersion,
    x: i32,
    z: i32,
) -> Option<(i32, i32)> {
    let (tx, tz, _lx, _lz, idx) = tile_cell_local(x, z);
    get_tile_cached_only(seed, mode, version, tx, tz).and_then(|tile| tile.cave_band[idx])
}

/// Подсказка биома от новой гидрологии (этап 3): переключение биомов на
/// `ab_water` — реки/озёра, болота, солёные/сухие котловины, галерейная
/// зелень вдоль рек в тёплом засушливом климате и мангры тёплых устьев.
#[derive(Clone, Copy, Debug, Default)]
pub struct BiomeHint {
    /// Новая пресная вода (река/озеро, включая болото и устье).
    pub is_fresh_water: bool,
    pub is_swamp: bool,
    pub is_salt_or_dry: bool,
    /// 0..1: полоса галерейной зелени до 16–20 блоков от новой реки
    /// (только в тёплом засушливом климате).
    pub gallery_strength: f32,
    /// Тёплое влажное устье (мангры).
    pub is_tropical_estuary: bool,
}

/// Предел полосы галерейной зелени в блоках от берега.
const GALLERY_BAND_BLOCKS: f32 = 20.0;
/// Внутренняя полоса, где галерейная зелень полная.
const GALLERY_FULL_BLOCKS: f32 = 6.0;

#[allow(clippy::too_many_arguments)]
fn tile_biome_override(
    tile: &GameTile,
    tx: i32,
    tz: i32,
    lx: i32,
    lz: i32,
    idx: usize,
    generator: &Generator,
    x: i32,
    z: i32,
) -> Option<BiomeHint> {
    let bi = lz as usize * TILE_BLOCKS as usize + lx as usize;
    let column = tile
        .block_cols
        .get(&(bi as u32))
        .copied()
        .unwrap_or(tile.columns[idx]);
    let mut hint = BiomeHint::default();
    let wet = column.level != WaterColumn::NONE;
    if wet {
        hint.is_fresh_water = matches!(column.kind, SurfaceKind::River | SurfaceKind::Lake)
            || matches!(column.body, WaterBody::Oxbow);
        hint.is_swamp = column.kind == SurfaceKind::Swamp || column.body == WaterBody::Swamp;
        hint.is_salt_or_dry = column.kind == SurfaceKind::SaltLake
            || column.kind == SurfaceKind::DryBasin
            || column.body == WaterBody::SaltLake
            || column.body == WaterBody::DryBasin;
    }
    // Климат нужен ТОЛЬКО для галереи и мангровых устьев — сначала проверяем
    // дешёвые сетки расстояний, чтобы 97% сухих колонок вообще не вызывали
    // тяжёлый `climate_sample` (экономит 50–500 мс на чанк!).
    let (ecx, ecz) = ((x - tx * TILE_BLOCKS) >> 1, (z - tz * TILE_BLOCKS) >> 1);
    let ei = ((ecz + 1) as usize) * EXT_SIDE + (ecx + 1) as usize;
    let near_estuary = tile.est_dist[ei];
    let on_estuary_water =
        wet && column.kind == SurfaceKind::River && column.level <= SEA_LEVEL as i32;
    let dist_b = tile.fresh_dist[ei];
    let need_estuary = on_estuary_water || near_estuary <= 8.0;
    let need_gallery = dist_b < GALLERY_BAND_BLOCKS;
    if need_estuary || need_gallery {
        let (t_c, ratio) = generator
            .climate_sample(f64::from(x), f64::from(z))
            .map(|c| (c.temperature.t_c, c.precip.ratio))
            .unwrap_or((10.0, 1.0));
        if need_estuary && t_c >= 20.0 && ratio < 1.4 {
            hint.is_tropical_estuary = true;
        }
        if need_gallery && t_c >= 10.0 && ratio >= 1.3 {
            let t = ((dist_b - GALLERY_FULL_BLOCKS) / (GALLERY_BAND_BLOCKS - GALLERY_FULL_BLOCKS))
                .clamp(0.0, 1.0);
            hint.gallery_strength = 1.0 - t * t * (3.0 - 2.0 * t);
        }
    }
    let any = hint.is_fresh_water
        || hint.is_swamp
        || hint.is_salt_or_dry
        || hint.gallery_strength > 0.0
        || hint.is_tropical_estuary;
    if any { Some(hint) } else { None }
}

/// Биом по новой гидрологии в точке: `None` — обычный климатический биом.
/// `cached_only` — не строить тайл, только взять готовый (для `sample`).
pub fn biome_override(
    seed: i64,
    mode: Mode,
    version: GenVersion,
    generator: &Generator,
    x: i32,
    z: i32,
    cached_only: bool,
) -> Option<BiomeHint> {
    if !AB_TEST_ACTIVE || !version.is_w2() {
        return None;
    }
    let (tx, tz, lx, lz, idx) = tile_cell_local(x, z);
    let tile = if cached_only {
        get_tile_cached_only(seed, mode, version, tx, tz)?
    } else {
        get_tile(seed, mode, version, generator, tx, tz)?
    };
    tile_biome_override(&tile, tx, tz, lx, lz, idx, generator, x, z)
}
