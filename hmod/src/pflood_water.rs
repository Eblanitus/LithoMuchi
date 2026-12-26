//! Variant 4 (`PFlood`) infinite tiled river & 14-vanilla-lake engine for `.hmod`.
//!
//! Direct 1-to-1 port of the approved v5 `PFloodMacro` + `PFloodField` pipeline
//! from `crates/litho-sandbox/examples/sandbox3d.rs`, adapted to Horizon's
//! infinite world via overlapping macro regions and padded `256×256` tiles:
//! - Macro regions cover `2048×2048` blocks (`PF_REGION = 2048`) and are built
//!   on a `4096×4096` window (`PF_G = 512`, `PF_STEP = 8`, `1024`-block halo).
//! - Tiles cover `256×256` blocks (`TILE_SIZE = 256`) and are built with
//!   `PAD = 48` so `in_shore_dist <= 40`, `flood_steps < 20` and `dist <= 10`
//!   match bit-for-bit across tile seams inside a macro region.

use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap, HashSet, VecDeque};
use std::sync::{Arc, LazyLock, Mutex};

use litho_core::hydrology::SurfaceKind;
use litho_core::noise::fbm2_unit;
use litho_core::seed::subseed;
use litho_core::water_profile::{BedMaterial, FlowClass, WaterBody};
use litho_core::{GenVersion, Generator, Mode, WaterColumn};

use crate::ab_water::BiomeHint;

/// Feature toggle switching `density.rs`, `water.rs`, `flora.rs` and `cave.rs`
/// onto Variant 4 (`PFlood`) for `v1-dev-w2` worlds.
pub const PFLOOD_ACTIVE: bool = true;

const PF_REGION: i32 = 2048;
const PF_G: usize = 512;
const PF_STEP: i32 = 8;
const PF_HALO: i32 = 1024;
const PF_RIVER_ACC: f32 = 2200.0;
const PF_DIRS: [(i32, i32, bool); 8] = [
    (-1, 0, false),
    (1, 0, false),
    (0, -1, false),
    (0, 1, false),
    (-1, -1, true),
    (1, -1, true),
    (-1, 1, true),
    (1, 1, true),
];

const TILE_SIZE: i32 = 256;
const TILE_PAD: i32 = 48;
const SEA_LEVEL_I32: i32 = 63;

const MAX_CACHED_MACROS: usize = 16;
const MAX_CACHED_TILES: usize = 256;

const GALLERY_BAND_BLOCKS: f32 = 20.0;
const GALLERY_FULL_BLOCKS: f32 = 6.0;

#[inline]
fn smoothstep01(t: f64) -> f64 {
    let t = t.clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

#[inline]
fn lerp_f64(a: f64, b: f64, t: f64) -> f64 {
    a + (b - a) * t
}

#[inline]
fn mix64(mut z: u64) -> u64 {
    z = z.wrapping_add(0x9e37_79b9_7f4a_7c15);
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

#[inline]
fn lake_rand(seed: u64, salt: &str, a: i64, b: i64) -> f64 {
    let h = mix64(
        subseed(seed, salt)
            ^ (a as u64).wrapping_mul(0x9e37_79b1_85eb_ca87)
            ^ (b as u64).wrapping_mul(0xc2b2_ae3d_27d4_eb4f),
    );
    (h >> 11) as f64 / ((1_u64 << 53) as f64)
}

#[inline]
pub fn value_noise_2d(seed: u64, x: f64, z: f64) -> f64 {
    let ix = x.floor() as i64;
    let iz = z.floor() as i64;
    let fx = x - ix as f64;
    let fz = z - iz as f64;
    let u = fx * fx * (3.0 - 2.0 * fx);
    let v = fz * fz * (3.0 - 2.0 * fz);
    let h = |gx: i64, gz: i64| -> f64 {
        let bits = mix64(
            seed ^ (gx as u64).wrapping_mul(0x9e37_79b1_85eb_ca87)
                ^ (gz as u64).wrapping_mul(0xc2b2_ae3d_27d4_eb4f),
        );
        ((bits >> 11) as f64 / ((1_u64 << 53) as f64)) * 2.0 - 1.0
    };
    let n00 = h(ix, iz);
    let n10 = h(ix + 1, iz);
    let n01 = h(ix, iz + 1);
    let n11 = h(ix + 1, iz + 1);
    let nx0 = n00 + (n10 - n00) * u;
    let nx1 = n01 + (n11 - n01) * u;
    nx0 + (nx1 - nx0) * v
}

#[inline]
fn meander_cost_noise(seed: i64, wx: f64, wz: f64) -> f64 {
    let s0 = mix64((seed as u64) ^ 0x517c_c1b7_2722_0a95);
    let s1 = mix64((seed as u64) ^ 0x94d0_49bb_1331_11eb);
    let n0 = value_noise_2d(s0, wx / 140.0, wz / 140.0);
    let n1 = value_noise_2d(s1, wx / 55.0, wz / 55.0);
    (0.68 * n0 + 0.32 * n1).clamp(-1.0, 1.0)
}

#[inline]
fn shore_micro_h(seed: u64, wx: f64, wz: f64) -> f64 {
    let s0 = mix64(seed ^ 0x517c_c1b7_2722_0a95);
    let s1 = mix64(seed ^ 0x94d0_49bb_1331_11eb);
    let s2 = mix64(seed ^ 0x9e37_79b9_7f4a_7c15);
    let n0 = value_noise_2d(s0, wx / 28.0, wz / 28.0);
    let n1 = value_noise_2d(s1, wx / 12.0, wz / 12.0);
    let n2 = value_noise_2d(s2, wx / 5.0, wz / 5.0);
    (0.55 * n0 + 0.30 * n1 + 0.15 * n2).clamp(-1.0, 1.0)
}

#[inline]
pub fn warped_radius_salts(s0: u64, s1: u64, wx: f64, wz: f64, base_r: f64, warp_frac: f64) -> f64 {
    let base_r = base_r.max(1.0);
    let n0 = value_noise_2d(s0, wx / (base_r * 1.1), wz / (base_r * 1.1));
    let n1 = value_noise_2d(s1, wx / (base_r * 0.42), wz / (base_r * 0.42));
    let n = (0.65 * n0 + 0.35 * n1).clamp(-1.0, 1.0);
    (base_r * (1.0 + warp_frac * n)).max(1.0)
}

#[inline]
pub fn warped_radius(seed: u64, tag: &str, wx: f64, wz: f64, base_r: f64, warp_frac: f64) -> f64 {
    let base_seed = subseed(seed, tag);
    let s0 = mix64(base_seed ^ 0x517c_c1b7_2722_0a95);
    let s1 = mix64(base_seed ^ 0x94d0_49bb_1331_11eb);
    warped_radius_salts(s0, s1, wx, wz, base_r, warp_frac)
}

/// 3-octave domain-warped fast-ice shelf + sparse fractured floes for `Proglacial` lakes.
#[inline]
pub fn proglacial_ice_at(seed: u64, wx: i32, wz: i32, shore_dist: u8) -> bool {
    let base_s = subseed(seed, "proglacial.ice");
    let s_wx = mix64(base_s ^ 0x243f_6a88_85a3_08d3);
    let s_wz = mix64(base_s ^ 0x1319_8a2e_0370_7344);
    let s0 = mix64(base_s ^ 0x517c_c1b7_2722_0a95);
    let s1 = mix64(base_s ^ 0x94d0_49bb_1331_11eb);
    let s2 = mix64(base_s ^ 0x9e37_79b9_7f4a_7c15);
    let fx = f64::from(wx);
    let fz = f64::from(wz);
    let qx = value_noise_2d(s_wx, fx / 28.0, fz / 28.0) * 6.5;
    let qz = value_noise_2d(s_wz, fx / 28.0, fz / 28.0) * 6.5;
    let n0 = value_noise_2d(s0, (fx + qx) / 28.0, (fz + qz) / 28.0);
    let n1 = value_noise_2d(s1, (fx + qx * 0.5) / 11.0, (fz + qz * 0.5) / 11.0);
    let n2 = value_noise_2d(s2, fx / 4.5, fz / 4.5);
    let field = 0.58 * n0 + 0.28 * n1 + 0.14 * n2;
    let ds = f64::from(shore_dist);
    if ds <= 8.0 {
        let shore_bias = (1.0 - ds / 8.0).powf(1.2) * 0.78;
        field + shore_bias > 0.26
    } else {
        field > 0.44
    }
}

/// 14 vanilla lake archetypes (see `docs/PLAN-LAKES.md`).
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LakeKind14 {
    Swamp = 1,
    Oxbow = 2,
    AlpineCirque = 3,
    Lagoon = 4,
    TectonicFjord = 5,
    Proglacial = 6,
    Playa = 7,
    LandslideDam = 8,
    Travertine = 9,
    Oasis = 10,
    Thermokarst = 11,
    Cenote = 12,
    Meteorite = 13,
    Subglacial = 14,
}

impl LakeKind14 {
    pub fn from_u8(v: u8) -> Option<Self> {
        Some(match v {
            1 => Self::Swamp,
            2 => Self::Oxbow,
            3 => Self::AlpineCirque,
            4 => Self::Lagoon,
            5 => Self::TectonicFjord,
            6 => Self::Proglacial,
            7 => Self::Playa,
            8 => Self::LandslideDam,
            9 => Self::Travertine,
            10 => Self::Oasis,
            11 => Self::Thermokarst,
            12 => Self::Cenote,
            13 => Self::Meteorite,
            14 => Self::Subglacial,
            _ => return None,
        })
    }

    pub fn code(self) -> u8 {
        self as u8
    }
}

#[derive(Clone, Copy, Debug)]
pub struct LakePool {
    pub cx: f64,
    pub cz: f64,
    pub radius: f64,
    pub water_y: f64,
    pub depth: f64,
}

#[derive(Clone, Debug)]
pub struct LakeInstance {
    pub kind: LakeKind14,
    pub cx: f64,
    pub cz: f64,
    pub radius: f64,
    pub water_y: f64,
    pub depth: f64,
    pub flow_through: bool,
    pub angle: f64,
    pub aspect: f64,
    pub inner_r: f64,
    pub special: bool,
    pub pools: Vec<LakePool>,
    pub cut: Option<(f64, f64, f64)>,
}

impl LakeInstance {
    pub fn reach_for_chunk(&self) -> f64 {
        let mut r = self.radius * 1.5 + 20.0;
        for p in &self.pools {
            r = r.max((p.cx - self.cx).hypot(p.cz - self.cz) + p.radius * 1.35 + 6.0);
        }
        r
    }

    pub fn intersects_rect(&self, x0: f64, z0: f64, x1: f64, z1: f64) -> bool {
        let r = self.reach_for_chunk();
        self.cx + r >= x0 && self.cx - r <= x1 && self.cz + r >= z0 && self.cz - r <= z1
    }
}

pub fn lake_kind_materials(kind: LakeKind14) -> (BedMaterial, BedMaterial) {
    match kind {
        LakeKind14::Swamp => (BedMaterial::Mud, BedMaterial::Mud),
        LakeKind14::AlpineCirque => (BedMaterial::Gravel, BedMaterial::None),
        LakeKind14::Lagoon => (BedMaterial::Sand, BedMaterial::Sand),
        LakeKind14::TectonicFjord => (BedMaterial::Cobble, BedMaterial::None),
        LakeKind14::Proglacial => (BedMaterial::Gravel, BedMaterial::None),
        LakeKind14::Playa => (BedMaterial::Clay, BedMaterial::Sand),
        LakeKind14::LandslideDam => (BedMaterial::Cobble, BedMaterial::None),
        LakeKind14::Travertine => (BedMaterial::Clay, BedMaterial::None),
        LakeKind14::Oasis => (BedMaterial::Sand, BedMaterial::Sand),
        LakeKind14::Thermokarst => (BedMaterial::Mud, BedMaterial::None),
        LakeKind14::Cenote => (BedMaterial::Tuff, BedMaterial::None),
        LakeKind14::Meteorite => (BedMaterial::Sand, BedMaterial::None),
        LakeKind14::Subglacial => (BedMaterial::Gravel, BedMaterial::None),
        LakeKind14::Oxbow => (BedMaterial::Mud, BedMaterial::Mud),
    }
}

pub fn lake_kind_body(kind: LakeKind14) -> WaterBody {
    match kind {
        LakeKind14::Swamp => WaterBody::Swamp,
        LakeKind14::Oxbow => WaterBody::Oxbow,
        LakeKind14::AlpineCirque => WaterBody::Tarn,
        LakeKind14::Lagoon => WaterBody::InlandSea,
        LakeKind14::TectonicFjord => WaterBody::RiftLake,
        LakeKind14::Proglacial => WaterBody::GlacialLake,
        LakeKind14::Playa | LakeKind14::LandslideDam | LakeKind14::Travertine => WaterBody::Lake,
        LakeKind14::Oasis => WaterBody::Lake,
        LakeKind14::Thermokarst => WaterBody::Thermokarst,
        LakeKind14::Cenote | LakeKind14::Meteorite => WaterBody::Lake,
        LakeKind14::Subglacial => WaterBody::GlacialPond,
    }
}

pub fn lake_rot(inst: &LakeInstance, wx: f64, wz: f64) -> (f64, f64) {
    let dx = wx - inst.cx;
    let dz = wz - inst.cz;
    let c = inst.angle.cos();
    let s = inst.angle.sin();
    (dx * c + dz * s, -dx * s + dz * c)
}

pub fn lake_norm(inst: &LakeInstance, wx: f64, wz: f64) -> f64 {
    let (lx, lz) = lake_rot(inst, wx, wz);
    let major = inst.radius.max(1.0);
    let minor = (inst.radius * inst.aspect).max(1.0);
    ((lx / major).powi(2) + (lz / minor).powi(2)).sqrt()
}

pub fn lake_in_cut(inst: &LakeInstance, wx: f64, wz: f64) -> bool {
    let Some((cx, cz, r)) = inst.cut else {
        return false;
    };
    (wx - cx).powi(2) + (wz - cz).powi(2) <= r * r
}

fn lake_too_close(lakes: &[LakeInstance], cx: f64, cz: f64, radius: f64) -> bool {
    lakes.iter().any(|l| {
        let reach = l
            .pools
            .iter()
            .map(|p| (p.cx - l.cx).hypot(p.cz - l.cz) + p.radius)
            .fold(l.radius.max(1.0), f64::max);
        (l.cx - cx).hypot(l.cz - cz) < reach + radius.max(1.0) + 24.0
    })
}

fn lake_climate(g: &Generator, x: f64, z: f64) -> (f64, f64) {
    g.climate_sample(x, z)
        .map(|c| (c.temperature.t_c, c.precip.ratio))
        .unwrap_or((10.0, 1.0))
}

fn macro_h_at(raw_h: &[f64], origin_x: i32, origin_z: i32, wx: f64, wz: f64) -> f64 {
    let fx = ((wx - f64::from(origin_x) - 4.0) / f64::from(PF_STEP)).clamp(0.0, (PF_G - 1) as f64);
    let fz = ((wz - f64::from(origin_z) - 4.0) / f64::from(PF_STEP)).clamp(0.0, (PF_G - 1) as f64);
    let x0 = fx.floor() as usize;
    let z0 = fz.floor() as usize;
    let x1 = (x0 + 1).min(PF_G - 1);
    let z1 = (z0 + 1).min(PF_G - 1);
    let tx = fx - x0 as f64;
    let tz = fz - z0 as f64;
    let a = raw_h[z0 * PF_G + x0];
    let b = raw_h[z0 * PF_G + x1];
    let c = raw_h[z1 * PF_G + x0];
    let d = raw_h[z1 * PF_G + x1];
    a + (b - a) * tx + (c - a) * tz + (a - b - c + d) * tx * tz
}

fn macro_min_max_h(
    raw_h: &[f64],
    origin_x: i32,
    origin_z: i32,
    cx: f64,
    cz: f64,
    radius: f64,
) -> (f64, f64) {
    let c = macro_h_at(raw_h, origin_x, origin_z, cx, cz);
    let mut lo = c;
    let mut hi = c;
    for &f in &[0.5_f64, 1.0] {
        for k in 0..8 {
            let a = std::f64::consts::TAU * k as f64 / 8.0;
            let h = macro_h_at(
                raw_h,
                origin_x,
                origin_z,
                cx + a.cos() * radius * f,
                cz + a.sin() * radius * f,
            );
            lo = lo.min(h);
            hi = hi.max(h);
        }
    }
    (lo, hi)
}

fn macro_ring_median_h(
    raw_h: &[f64],
    origin_x: i32,
    origin_z: i32,
    cx: f64,
    cz: f64,
    radius: f64,
) -> f64 {
    let mut samples = [0.0_f64; 16];
    for (k, s) in samples.iter_mut().enumerate() {
        let a = std::f64::consts::TAU * k as f64 / 16.0;
        *s = macro_h_at(
            raw_h,
            origin_x,
            origin_z,
            cx + a.cos() * radius,
            cz + a.sin() * radius,
        );
    }
    samples.sort_by(|a, b| a.total_cmp(b));
    0.5 * (samples[7] + samples[8])
}

fn macro_river_near(
    work_h: &[f64],
    acc: &[f32],
    origin_x: i32,
    origin_z: i32,
    wx: f64,
    wz: f64,
    radius_cells: i32,
) -> bool {
    let gx = ((wx - f64::from(origin_x) - 4.0) / f64::from(PF_STEP)).round() as i32;
    let gz = ((wz - f64::from(origin_z) - 4.0) / f64::from(PF_STEP)).round() as i32;
    for dz in -radius_cells..=radius_cells {
        for dx in -radius_cells..=radius_cells {
            let nx = gx + dx;
            let nz = gz + dz;
            if nx < 0 || nz < 0 || nx >= PF_G as i32 || nz >= PF_G as i32 {
                continue;
            }
            let ni = nz as usize * PF_G + nx as usize;
            if work_h[ni] >= 63.0 && acc[ni] >= PF_RIVER_ACC {
                return true;
            }
        }
    }
    false
}

fn macro_ocean_near(
    raw_h: &[f64],
    origin_x: i32,
    origin_z: i32,
    wx: f64,
    wz: f64,
    radius_cells: i32,
) -> bool {
    let gx = ((wx - f64::from(origin_x) - 4.0) / f64::from(PF_STEP)).round() as i32;
    let gz = ((wz - f64::from(origin_z) - 4.0) / f64::from(PF_STEP)).round() as i32;
    for dz in -radius_cells..=radius_cells {
        let nz = gz + dz;
        if nz < 0 || nz >= PF_G as i32 {
            continue;
        }
        for dx in -radius_cells..=radius_cells {
            let nx = gx + dx;
            if nx < 0 || nx >= PF_G as i32 {
                continue;
            }
            if raw_h[nz as usize * PF_G + nx as usize] < 63.0 {
                return true;
            }
        }
    }
    false
}

fn basin_near_ocean(raw_h: &[f64], cells: &[usize], radius_cells: i32) -> bool {
    for &c in cells {
        let gx = (c % PF_G) as i32;
        let gz = (c / PF_G) as i32;
        for dz in -radius_cells..=radius_cells {
            let nz = gz + dz;
            if nz < 0 || nz >= PF_G as i32 {
                continue;
            }
            for dx in -radius_cells..=radius_cells {
                let nx = gx + dx;
                if nx < 0 || nx >= PF_G as i32 {
                    continue;
                }
                if raw_h[nz as usize * PF_G + nx as usize] < 63.0 {
                    return true;
                }
            }
        }
    }
    false
}

fn basin_land_perimeter_frac(raw_h: &[f64], cells: &[usize]) -> f64 {
    let in_set: HashSet<usize> = cells.iter().copied().collect();
    let mut land = 0_usize;
    let mut ocean = 0_usize;
    for &c in cells {
        let gx = (c % PF_G) as i32;
        let gz = (c / PF_G) as i32;
        for &(dx, dz) in &[(1_i32, 0_i32), (-1, 0), (0, 1), (0, -1)] {
            let nx = gx + dx;
            let nz = gz + dz;
            if nx < 0 || nz < 0 || nx >= PF_G as i32 || nz >= PF_G as i32 {
                continue;
            }
            let ni = nz as usize * PF_G + nx as usize;
            if in_set.contains(&ni) {
                continue;
            }
            if raw_h[ni] >= 63.0 {
                land += 1;
            } else {
                ocean += 1;
            }
        }
    }
    let total = land + ocean;
    if total == 0 {
        0.0
    } else {
        land as f64 / total as f64
    }
}

struct S0Grid {
    x0: f64,
    z0: f64,
    step: f64,
    nx: usize,
    nz: usize,
    data: Vec<f32>,
}

impl S0Grid {
    fn build(g: &Generator, min_x: f64, max_x: f64, min_z: f64, max_z: f64) -> Self {
        let step = 4.0;
        let nx = (((max_x - min_x) / step).ceil() as usize + 1).max(2);
        let nz = (((max_z - min_z) / step).ceil() as usize + 1).max(2);
        let mut data = vec![63.0_f32; nx * nz];
        for iz in 0..nz {
            let wz = min_z + iz as f64 * step;
            for ix in 0..nx {
                let wx = min_x + ix as f64 * step;
                let h = g.dry_surface_at(wx, wz).ok().flatten().unwrap_or(63.0);
                data[iz * nx + ix] = h as f32;
            }
        }
        Self {
            x0: min_x,
            z0: min_z,
            step,
            nx,
            nz,
            data,
        }
    }

    fn sample(&self, x: f64, z: f64) -> f64 {
        let fx = ((x - self.x0) / self.step).clamp(0.0, (self.nx - 1) as f64);
        let fz = ((z - self.z0) / self.step).clamp(0.0, (self.nz - 1) as f64);
        let ix = fx.floor() as usize;
        let iz = fz.floor() as usize;
        let ix1 = (ix + 1).min(self.nx - 1);
        let iz1 = (iz + 1).min(self.nz - 1);
        let tx = fx - ix as f64;
        let tz = fz - iz as f64;
        let a = f64::from(self.data[iz * self.nx + ix]);
        let b = f64::from(self.data[iz * self.nx + ix1]);
        let c = f64::from(self.data[iz1 * self.nx + ix]);
        let d = f64::from(self.data[iz1 * self.nx + ix1]);
        a + (b - a) * tx + (c - a) * tz + (a - b - c + d) * tx * tz
    }
}

struct PfBasin {
    cells: Vec<usize>,
    min_level: f64,
    max_acc: f32,
    max_depth: f64,
    pit_cell: usize,
    pit_h: f64,
    area: usize,
}

struct PfResult {
    parent: Vec<i32>,
    acc: Vec<f32>,
    basins: Vec<PfBasin>,
}

fn run_priority_flood(h: &[f64], seed: i64, origin_x: i32, origin_z: i32) -> PfResult {
    let cells = PF_G * PF_G;
    let mut visited = vec![false; cells];
    let mut parent = vec![-1_i32; cells];
    let mut lake_level = vec![0.0_f64; cells];
    let mut heap: BinaryHeap<Reverse<(u64, usize)>> = BinaryHeap::new();
    let sea_bits = 63.0_f64.to_bits();
    for (i, &hi) in h.iter().enumerate() {
        if hi < 63.0 {
            visited[i] = true;
            lake_level[i] = 63.0;
            heap.push(Reverse((sea_bits, i)));
        }
    }
    for gz in 0..PF_G {
        for gx in 0..PF_G {
            if gx != 0 && gx != PF_G - 1 && gz != 0 && gz != PF_G - 1 {
                continue;
            }
            let i = gz * PF_G + gx;
            if visited[i] {
                continue;
            }
            let lvl = h[i].max(63.0);
            visited[i] = true;
            lake_level[i] = lvl;
            heap.push(Reverse((lvl.to_bits(), i)));
        }
    }

    let mut pop_order = Vec::with_capacity(cells);
    while let Some(Reverse((hbits, u))) = heap.pop() {
        let ord_h = f64::from_bits(hbits);
        pop_order.push(u);
        let ux = (u % PF_G) as i32;
        let uz = (u / PF_G) as i32;
        for &(dx, dz, diag) in &PF_DIRS {
            let nx = ux + dx;
            let nz = uz + dz;
            if nx < 0 || nz < 0 || nx >= PF_G as i32 || nz >= PF_G as i32 {
                continue;
            }
            let v = nz as usize * PF_G + nx as usize;
            if visited[v] {
                continue;
            }
            visited[v] = true;
            parent[v] = u as i32;
            lake_level[v] = h[v].max(lake_level[u]);
            let base_eps = if diag {
                1.0e-5 * std::f64::consts::SQRT_2
            } else {
                1.0e-5
            };
            let next_ord = if h[v] < ord_h {
                let vx = f64::from(origin_x + nx * PF_STEP + 4);
                let vz = f64::from(origin_z + nz * PF_STEP + 4);
                let n = meander_cost_noise(seed, vx, vz);
                let eps = base_eps * (1.0 + 0.45 * (0.5 + 0.5 * n));
                ord_h + eps
            } else {
                h[v]
            };
            heap.push(Reverse((next_ord.to_bits(), v)));
        }
    }

    let mut acc = vec![1.0_f32; cells];
    for &u in pop_order.iter().rev() {
        let p = parent[u];
        if p >= 0 {
            acc[p as usize] += acc[u];
        }
    }

    let mut basins = Vec::new();
    let mut seen = vec![false; cells];
    let mut queue: VecDeque<usize> = VecDeque::new();
    for start in 0..cells {
        if seen[start] || h[start] < 63.0 || lake_level[start] <= h[start] + 0.35 {
            continue;
        }
        let mut comp_cells: Vec<usize> = Vec::new();
        queue.clear();
        seen[start] = true;
        queue.push_back(start);
        let mut max_acc = 0.0_f32;
        let mut max_depth = 0.0_f64;
        let mut min_level = f64::INFINITY;
        let mut pit_cell = start;
        let mut pit_h = h[start];
        while let Some(c) = queue.pop_front() {
            comp_cells.push(c);
            max_acc = max_acc.max(acc[c]);
            max_depth = max_depth.max(lake_level[c] - h[c]);
            min_level = min_level.min(lake_level[c]);
            if h[c] < pit_h {
                pit_h = h[c];
                pit_cell = c;
            }
            let cx = (c % PF_G) as i32;
            let cz = (c / PF_G) as i32;
            for &(dx, dz) in &[(1_i32, 0_i32), (-1, 0), (0, 1), (0, -1)] {
                let nx = cx + dx;
                let nz = cz + dz;
                if nx < 0 || nz < 0 || nx >= PF_G as i32 || nz >= PF_G as i32 {
                    continue;
                }
                let ni = nz as usize * PF_G + nx as usize;
                if seen[ni] || h[ni] < 63.0 || lake_level[ni] <= h[ni] + 0.35 {
                    continue;
                }
                seen[ni] = true;
                queue.push_back(ni);
            }
        }
        basins.push(PfBasin {
            area: comp_cells.len(),
            cells: comp_cells,
            min_level,
            max_acc,
            max_depth,
            pit_cell,
            pit_h,
        });
    }
    PfResult {
        parent,
        acc,
        basins,
    }
}

#[derive(Clone, Copy)]
struct MacroCtx {
    seed: i64,
    origin_x: i32,
    origin_z: i32,
}

fn breach_target_path(
    work_h: &[f64],
    basin: &PfBasin,
    max_allowed_barrier: f64,
    in_comp: &[bool],
    ctx: MacroCtx,
) -> Option<Vec<usize>> {
    let mut best: HashMap<usize, (f64, f64)> = HashMap::new();
    let mut came: HashMap<usize, usize> = HashMap::new();
    let mut heap: BinaryHeap<Reverse<(u64, u64, u32, usize)>> = BinaryHeap::new();
    for &c in &basin.cells {
        let cx = (c % PF_G) as i32;
        let cz = (c / PF_G) as i32;
        let mut boundary = false;
        for &(dx, dz) in &[(1_i32, 0_i32), (-1, 0), (0, 1), (0, -1)] {
            let nx = cx + dx;
            let nz = cz + dz;
            if nx < 0 || nz < 0 || nx >= PF_G as i32 || nz >= PF_G as i32 {
                continue;
            }
            let ni = nz as usize * PF_G + nx as usize;
            if !in_comp[ni] {
                boundary = true;
                break;
            }
        }
        if boundary {
            best.insert(c, (0.0, 0.0));
            heap.push(Reverse((0.0_f64.to_bits(), 0.0_f64.to_bits(), 0, c)));
        }
    }
    if heap.is_empty() {
        return None;
    }

    let mut expanded = 0_u32;
    let mut target = None;
    while let Some(Reverse((barrier_bits, cost_bits, depth, idx))) = heap.pop() {
        let barrier = f64::from_bits(barrier_bits);
        let cost = f64::from_bits(cost_bits);
        let Some(&(best_barrier, best_cost)) = best.get(&idx) else {
            continue;
        };
        if best_barrier.to_bits() != barrier_bits || best_cost.to_bits() != cost_bits {
            continue;
        }
        if expanded >= 4000 {
            break;
        }
        expanded += 1;
        if !in_comp[idx] {
            let h = work_h[idx];
            let x = (idx % PF_G) as i32;
            let z = (idx / PF_G) as i32;
            let border = x == 0 || z == 0 || x == PF_G as i32 - 1 || z == PF_G as i32 - 1;
            if h < 63.0
                || h <= basin.pit_h + 0.5
                || h <= basin.min_level - 2.5
                || (border && h <= basin.min_level)
            {
                target = Some(idx);
                break;
            }
        }
        if depth >= 35 {
            continue;
        }
        let cx = (idx % PF_G) as i32;
        let cz = (idx / PF_G) as i32;
        for &(dx, dz, diag) in &PF_DIRS {
            let nx = cx + dx;
            let nz = cz + dz;
            if nx < 0 || nz < 0 || nx >= PF_G as i32 || nz >= PF_G as i32 {
                continue;
            }
            let ni = nz as usize * PF_G + nx as usize;
            if in_comp[ni] {
                continue;
            }
            let hv = work_h[ni];
            let excess = (hv - basin.min_level).max(0.0);
            if excess > max_allowed_barrier {
                continue;
            }
            let nb = barrier.max(excess);
            let vx = f64::from(ctx.origin_x + nx * PF_STEP + 4);
            let vz = f64::from(ctx.origin_z + nz * PF_STEP + 4);
            let n = meander_cost_noise(ctx.seed, vx, vz);
            let step_len = if diag { std::f64::consts::SQRT_2 } else { 1.0 };
            let nc = cost + step_len * (1.0 + 1.15 * (0.5 + 0.5 * n));
            let nd = depth + 1;
            let better = match best.get(&ni) {
                None => true,
                Some(&(ob, oc)) => nb < ob || (nb == ob && nc < oc),
            };
            if better {
                best.insert(ni, (nb, nc));
                came.insert(ni, idx);
                heap.push(Reverse((nb.to_bits(), nc.to_bits(), nd, ni)));
            }
        }
    }

    let target = target?;
    let mut outer = Vec::new();
    let mut cur = target;
    loop {
        outer.push(cur);
        if let Some(&prev) = came.get(&cur) {
            cur = prev;
        } else {
            break;
        }
    }
    outer.reverse();
    let rim_cell = *outer.first()?;
    if !in_comp[rim_cell] {
        return None;
    }

    let start = basin.pit_cell;
    let pit_h = basin.pit_h;
    let mut in_dist: HashMap<usize, f64> = HashMap::new();
    let mut in_parent: HashMap<usize, usize> = HashMap::new();
    let mut in_heap: BinaryHeap<Reverse<(u64, usize)>> = BinaryHeap::new();
    in_dist.insert(start, 0.0);
    in_parent.insert(start, start);
    in_heap.push(Reverse((0.0_f64.to_bits(), start)));
    let mut found = start == rim_cell;
    while !found {
        let Some(Reverse((c_bits, c))) = in_heap.pop() else {
            break;
        };
        let cur_cost = f64::from_bits(c_bits);
        if in_dist.get(&c).copied().is_some_and(|bc| cur_cost > bc) {
            continue;
        }
        if c == rim_cell {
            found = true;
            break;
        }
        let cx = (c % PF_G) as i32;
        let cz = (c / PF_G) as i32;
        for dz in -1_i32..=1 {
            for dx in -1_i32..=1 {
                if dx == 0 && dz == 0 {
                    continue;
                }
                let nx = cx + dx;
                let nz = cz + dz;
                if nx < 0 || nz < 0 || nx >= PF_G as i32 || nz >= PF_G as i32 {
                    continue;
                }
                let ni = nz as usize * PF_G + nx as usize;
                if !in_comp[ni] {
                    continue;
                }
                let step_len = if dx != 0 && dz != 0 {
                    std::f64::consts::SQRT_2
                } else {
                    1.0
                };
                let vx = f64::from(ctx.origin_x + nx * PF_STEP + 4);
                let vz = f64::from(ctx.origin_z + nz * PF_STEP + 4);
                let n = meander_cost_noise(ctx.seed, vx, vz);
                let step_cost = step_len
                    * (1.0 + 0.65 * (0.5 + 0.5 * n) + 0.35 * (work_h[ni] - pit_h).max(0.0));
                let nc = cur_cost + step_cost;
                if in_dist.get(&ni).is_none_or(|&oc| nc < oc) {
                    in_dist.insert(ni, nc);
                    in_parent.insert(ni, c);
                    in_heap.push(Reverse((nc.to_bits(), ni)));
                }
            }
        }
    }
    if !found {
        return None;
    }
    let mut inside = Vec::new();
    let mut cur = rim_cell;
    loop {
        inside.push(cur);
        if cur == start {
            break;
        }
        cur = *in_parent.get(&cur)?;
    }
    inside.reverse();
    inside.extend_from_slice(&outer[1..]);
    Some(inside)
}

fn apply_breach_path(work_h: &mut [f64], path: &[usize], pit_h: f64, ctx: MacroCtx) {
    if path.len() < 2 {
        return;
    }
    let l = (path.len() - 1) as f64;
    let base_h = pit_h.max(63.0);
    let target_h = work_h[*path.last().expect("non-empty")].max(63.2);
    for (k, &cell) in path.iter().enumerate() {
        let t = k as f64 / l;
        let grade_h = base_h + (target_h - base_h) * t;
        work_h[cell] = work_h[cell].min(grade_h);
        let cx = (cell % PF_G) as i32;
        let cz = (cell / PF_G) as i32;
        for dz in -6_i32..=6 {
            for dx in -6_i32..=6 {
                if dx == 0 && dz == 0 {
                    continue;
                }
                let r2 = dx * dx + dz * dz;
                if r2 > 36 {
                    continue;
                }
                let r = f64::from(r2).sqrt();
                let nx = cx + dx;
                let nz = cz + dz;
                if nx < 0 || nz < 0 || nx >= PF_G as i32 || nz >= PF_G as i32 {
                    continue;
                }
                let ni = nz as usize * PF_G + nx as usize;
                let vx = f64::from(ctx.origin_x + nx * PF_STEP + 4);
                let vz = f64::from(ctx.origin_z + nz * PF_STEP + 4);
                let n = meander_cost_noise(ctx.seed, vx, vz);
                let eff_rad = 5.4 + 1.2 * n;
                let t_nb = smoothstep01(r / eff_rad);
                let cur = work_h[ni];
                work_h[ni] = cur.min(grade_h + (cur - grade_h) * t_nb);
            }
        }
    }
}

struct ClassifiedBasin {
    kind: LakeKind14,
    radius: f64,
    aspect: f64,
    angle: f64,
    depth: f64,
    flow: bool,
}

fn classify_natural_lake(
    g: &Generator,
    ctx: MacroCtx,
    raw_h: &[f64],
    work_h: &[f64],
    acc: &[f32],
    basin: &PfBasin,
    bi: usize,
) -> Option<ClassifiedBasin> {
    let seed = ctx.seed as u64;
    let mut sx = 0.0;
    let mut sz = 0.0;
    for &c in &basin.cells {
        let gx = (c % PF_G) as f64;
        let gz = (c / PF_G) as f64;
        sx += f64::from(ctx.origin_x) + gx * f64::from(PF_STEP) + 4.0;
        sz += f64::from(ctx.origin_z) + gz * f64::from(PF_STEP) + 4.0;
    }
    let nc = basin.cells.len().max(1) as f64;
    let cx = sx / nc;
    let cz = sz / nc;

    let mut mxx = 0.0;
    let mut mzz = 0.0;
    let mut mxz = 0.0;
    for &c in &basin.cells {
        let gx = (c % PF_G) as f64;
        let gz = (c / PF_G) as f64;
        let dx = f64::from(ctx.origin_x) + gx * f64::from(PF_STEP) + 4.0 - cx;
        let dz = f64::from(ctx.origin_z) + gz * f64::from(PF_STEP) + 4.0 - cz;
        mxx += dx * dx;
        mzz += dz * dz;
        mxz += dx * dz;
    }
    mxx /= nc;
    mzz /= nc;
    mxz /= nc;
    let tr = mxx + mzz;
    let det = mxx * mzz - mxz * mxz;
    let disc = (tr * tr - 4.0 * det).max(0.0).sqrt();
    let l1 = (tr + disc) * 0.5;
    let l2 = (tr - disc) * 0.5;
    let elong = (l1 / l2.max(1.0)).sqrt().clamp(1.0, 3.2);
    let angle = 0.5 * (2.0 * mxz).atan2(mxx - mzz);
    let r_eq = (basin.area as f64 / std::f64::consts::PI).sqrt() * f64::from(PF_STEP);
    let radius = (r_eq * elong.sqrt()).max(6.0);
    let aspect = 1.0 / elong;

    let (t_c, arid) = lake_climate(g, cx, cz);
    let t_eff = t_c - (basin.min_level - 64.0).max(0.0) * 0.065;

    let ocean_near = basin_near_ocean(raw_h, &basin.cells, 5);
    let land_perim = if ocean_near && basin.min_level <= 65.0 {
        basin_land_perimeter_frac(raw_h, &basin.cells)
    } else {
        0.0
    };
    let is_real_lagoon =
        basin.min_level <= 65.0 && basin.area >= 16 && ocean_near && land_perim >= 0.30;
    let is_major_natural = basin.max_acc >= 1600.0 && basin.area >= 14 && basin.max_depth >= 3.0;
    let is_alpine = basin.min_level >= 108.0 && basin.area >= 8 && basin.max_depth >= 4.0;
    let is_desert = t_c >= 20.0 && arid >= 2.0 && basin.area >= 5 && basin.max_depth >= 1.5;
    if !(is_major_natural || is_alpine || is_desert || is_real_lagoon) {
        return None;
    }

    let major_river = basin.max_acc >= 1200.0;
    let river_near = macro_river_near(work_h, acc, ctx.origin_x, ctx.origin_z, cx, cz, 3);

    let kind = if is_real_lagoon {
        LakeKind14::Lagoon
    } else if t_eff <= -1.0 {
        LakeKind14::Proglacial
    } else if basin.min_level >= 100.0 {
        LakeKind14::AlpineCirque
    } else if arid >= 1.7 && t_c >= 14.0 && basin.max_depth <= 3.0 && !major_river {
        LakeKind14::Playa
    } else if arid >= 2.0 && t_c >= 18.0 && basin.area <= 35 {
        LakeKind14::Oasis
    } else if basin.min_level <= 84.0
        && basin.area <= 45
        && elong >= 1.35
        && (basin.max_acc >= PF_RIVER_ACC || river_near)
    {
        LakeKind14::Oxbow
    } else if (78.0..=128.0).contains(&basin.min_level)
        && basin.area >= 6
        && basin.max_depth >= 2.5
        && (basin.max_acc >= 700.0 || (river_near && basin.max_acc >= PF_RIVER_ACC))
    {
        LakeKind14::LandslideDam
    } else if (68.0..=112.0).contains(&basin.min_level)
        && (4..=25).contains(&basin.area)
        && (1.5..=4.5).contains(&basin.max_depth)
        && (basin.max_acc >= 600.0 || river_near)
    {
        LakeKind14::Travertine
    } else if (basin.area >= 50 && elong >= 1.7) || basin.max_depth >= 10.0 {
        LakeKind14::TectonicFjord
    } else if basin.min_level <= 74.0 && ((arid <= 0.85 && t_c >= 5.0) || basin.max_depth <= 3.5) {
        LakeKind14::Swamp
    } else if arid >= 1.7 && t_c >= 14.0 {
        LakeKind14::Playa
    } else if basin.min_level <= 84.0 {
        LakeKind14::Swamp
    } else if elong >= 1.4 || basin.max_depth >= 6.0 {
        LakeKind14::TectonicFjord
    } else {
        LakeKind14::Swamp
    };

    let r = lake_rand(seed, "lake.depth", bi as i64, kind.code() as i64);
    let (lo, hi) = match kind {
        LakeKind14::Swamp => (1.2, 2.5),
        LakeKind14::Oxbow => (1.5, 2.5),
        LakeKind14::AlpineCirque => (4.0, 9.0),
        LakeKind14::Lagoon => (1.5, 3.0),
        LakeKind14::TectonicFjord => (8.0, 16.0),
        LakeKind14::Proglacial => (3.0, 6.0),
        LakeKind14::Playa => (0.8, 1.0),
        LakeKind14::LandslideDam => (3.0, 6.0),
        LakeKind14::Travertine => (1.5, 2.5),
        LakeKind14::Oasis => (2.0, 3.5),
        _ => (1.5, 3.0),
    };
    let depth = lo + (hi - lo) * r;
    let flow = matches!(
        kind,
        LakeKind14::AlpineCirque
            | LakeKind14::Proglacial
            | LakeKind14::LandslideDam
            | LakeKind14::Travertine
    ) || (matches!(kind, LakeKind14::TectonicFjord | LakeKind14::Lagoon)
        && (river_near || major_river));
    Some(ClassifiedBasin {
        kind,
        radius,
        aspect,
        angle,
        depth,
        flow,
    })
}

#[derive(Clone, Copy)]
struct PfaPoint {
    x: f64,
    z: f64,
    acc: f64,
}

struct PfaSeg {
    ax: f64,
    az: f64,
    bx: f64,
    bz: f64,
    level_a: f64,
    level_b: f64,
    hw_a: f64,
    hw_b: f64,
    depth_a: f64,
    depth_b: f64,
    flow: FlowClass,
}

fn river_hw(acc: f64) -> f64 {
    let excess = (acc - f64::from(PF_RIVER_ACC)).max(0.0);
    (1.5 + 0.24 * excess.powf(0.36)).clamp(1.5, 9.5)
}

fn river_depth(acc: f64) -> f64 {
    let excess = (acc - f64::from(PF_RIVER_ACC)).max(0.0);
    (1.6 + 0.18 * excess.powf(0.28)).clamp(1.6, 4.5)
}

fn river_w_top(level: f64) -> i32 {
    if level <= 63.0 {
        62
    } else {
        (level.floor() as i32).max(62)
    }
}

fn pfa_seg_dist(ax: f64, az: f64, bx: f64, bz: f64, px: f64, pz: f64) -> (f64, f64) {
    let dx = bx - ax;
    let dz = bz - az;
    let len2 = dx * dx + dz * dz;
    if len2 < 1e-12 {
        return (((px - ax).powi(2) + (pz - az).powi(2)).sqrt(), 0.0);
    }
    let t = (((px - ax) * dx + (pz - az) * dz) / len2).clamp(0.0, 1.0);
    let qx = ax + dx * t;
    let qz = az + dz * t;
    (((px - qx).powi(2) + (pz - qz).powi(2)).sqrt(), t)
}

fn pfa_resample(pts: &[PfaPoint], step: f64) -> Vec<PfaPoint> {
    if pts.len() < 2 {
        return pts.to_vec();
    }
    let mut out = Vec::new();
    out.push(pts[0]);
    let mut accum = 0.0_f64;
    let mut target = step;
    for i in 1..pts.len() {
        let a = pts[i - 1];
        let b = pts[i];
        let dx = b.x - a.x;
        let dz = b.z - a.z;
        let seg_len = (dx * dx + dz * dz).sqrt();
        if seg_len < 1e-9 {
            continue;
        }
        while target <= accum + seg_len + 1e-9 {
            let t = ((target - accum) / seg_len).clamp(0.0, 1.0);
            out.push(PfaPoint {
                x: a.x + dx * t,
                z: a.z + dz * t,
                acc: a.acc + (b.acc - a.acc) * t,
            });
            target += step;
        }
        accum += seg_len;
    }
    let last = *pts.last().expect("non-empty");
    if out
        .last()
        .is_none_or(|p| (p.x - last.x).abs() > 1e-6 || (p.z - last.z).abs() > 1e-6)
    {
        out.push(last);
    }
    out
}

struct PFloodSmoothChain {
    pts: Vec<PfaPoint>,
    pinned: Vec<bool>,
    min_x: f64,
    max_x: f64,
    min_z: f64,
    max_z: f64,
    from_lake: bool,
    src_w: Option<f64>,
    ends_ocean: bool,
}

fn smooth_pflood_chain(
    ctx: MacroCtx,
    work_h: &[f64],
    raw_pts: Vec<PfaPoint>,
    raw_pinned: Vec<bool>,
) -> (Vec<PfaPoint>, Vec<bool>) {
    if raw_pts.len() < 3 {
        return (raw_pts, raw_pinned);
    }

    let h_at = |x: f64, z: f64| macro_h_at(work_h, ctx.origin_x, ctx.origin_z, x, z);

    // 1. 16 passes height-constrained Laplacian smoothing.
    let mut coords: Vec<(f64, f64)> = raw_pts.iter().map(|p| (p.x, p.z)).collect();
    let orig_h: Vec<f64> = coords.iter().map(|&(x, z)| h_at(x, z)).collect();
    for _ in 0..16 {
        let old = coords.clone();
        for k in 1..old.len() - 1 {
            if raw_pinned[k] {
                continue;
            }
            let cx = 0.5 * old[k].0 + 0.25 * (old[k - 1].0 + old[k + 1].0);
            let cz = 0.5 * old[k].1 + 0.25 * (old[k - 1].1 + old[k + 1].1);
            if h_at(cx, cz) <= orig_h[k] + 1.6 {
                coords[k] = (cx, cz);
            }
        }
    }

    // 2. 1 pass Chaikin subdivision (with height constraint) keeping pinned endpoints exact.
    let mut sub_pts: Vec<PfaPoint> = Vec::with_capacity(coords.len() * 2);
    let mut sub_pin: Vec<bool> = Vec::with_capacity(coords.len() * 2);
    let push_unique =
        |out_p: &mut Vec<PfaPoint>, out_pin: &mut Vec<bool>, pt: PfaPoint, pin: bool| {
            if let Some(last) = out_p.last()
                && (last.x - pt.x).abs() <= 1e-6
                && (last.z - pt.z).abs() <= 1e-6
            {
                if pin && let Some(last_pin) = out_pin.last_mut() {
                    *last_pin = true;
                }
                return;
            }
            out_p.push(pt);
            out_pin.push(pin);
        };

    push_unique(
        &mut sub_pts,
        &mut sub_pin,
        PfaPoint {
            x: coords[0].0,
            z: coords[0].1,
            acc: raw_pts[0].acc,
        },
        true,
    );
    for i in 0..coords.len() - 1 {
        let a = coords[i];
        let b = coords[i + 1];
        let acc_a = raw_pts[i].acc;
        let acc_b = raw_pts[i + 1].acc;
        let oh_a = orig_h[i];
        let oh_b = orig_h[i + 1];
        let pa = raw_pinned[i];
        let pb = raw_pinned[i + 1];

        if pa && pb {
            push_unique(
                &mut sub_pts,
                &mut sub_pin,
                PfaPoint {
                    x: b.0,
                    z: b.1,
                    acc: acc_b,
                },
                true,
            );
        } else if pa {
            let mx = 0.5 * (a.0 + b.0);
            let mz = 0.5 * (a.1 + b.1);
            let oh_m = 0.5 * (oh_a + oh_b);
            if h_at(mx, mz) <= oh_m + 1.6 {
                push_unique(
                    &mut sub_pts,
                    &mut sub_pin,
                    PfaPoint {
                        x: mx,
                        z: mz,
                        acc: 0.5 * (acc_a + acc_b),
                    },
                    false,
                );
            }
        } else if pb {
            let qx = 0.75 * a.0 + 0.25 * b.0;
            let qz = 0.75 * a.1 + 0.25 * b.1;
            let oh_q = 0.75 * oh_a + 0.25 * oh_b;
            let q = if h_at(qx, qz) <= oh_q + 1.6 {
                (qx, qz)
            } else {
                a
            };
            push_unique(
                &mut sub_pts,
                &mut sub_pin,
                PfaPoint {
                    x: q.0,
                    z: q.1,
                    acc: 0.75 * acc_a + 0.25 * acc_b,
                },
                false,
            );
            push_unique(
                &mut sub_pts,
                &mut sub_pin,
                PfaPoint {
                    x: b.0,
                    z: b.1,
                    acc: acc_b,
                },
                true,
            );
        } else {
            let qx = 0.75 * a.0 + 0.25 * b.0;
            let qz = 0.75 * a.1 + 0.25 * b.1;
            let oh_q = 0.75 * oh_a + 0.25 * oh_b;
            let q = if h_at(qx, qz) <= oh_q + 1.6 {
                (qx, qz)
            } else {
                a
            };
            push_unique(
                &mut sub_pts,
                &mut sub_pin,
                PfaPoint {
                    x: q.0,
                    z: q.1,
                    acc: 0.75 * acc_a + 0.25 * acc_b,
                },
                false,
            );

            let rx = 0.25 * a.0 + 0.75 * b.0;
            let rz = 0.25 * a.1 + 0.75 * b.1;
            let oh_r = 0.25 * oh_a + 0.75 * oh_b;
            let r = if h_at(rx, rz) <= oh_r + 1.6 {
                (rx, rz)
            } else {
                b
            };
            push_unique(
                &mut sub_pts,
                &mut sub_pin,
                PfaPoint {
                    x: r.0,
                    z: r.1,
                    acc: 0.25 * acc_a + 0.75 * acc_b,
                },
                false,
            );
        }
    }
    let last_raw = *raw_pts.last().expect("non-empty");
    let last_coord = *coords.last().expect("non-empty");
    push_unique(
        &mut sub_pts,
        &mut sub_pin,
        PfaPoint {
            x: last_coord.0,
            z: last_coord.1,
            acc: last_raw.acc,
        },
        true,
    );

    let mut pts: Vec<PfaPoint> = Vec::with_capacity(sub_pts.len());
    let mut pinned: Vec<bool> = Vec::with_capacity(sub_pts.len());
    let mut span_start = 0_usize;
    for i in 1..sub_pts.len() {
        if sub_pin[i] || i + 1 == sub_pts.len() {
            let res = pfa_resample(&sub_pts[span_start..=i], 6.0);
            for (j, rp) in res.into_iter().enumerate() {
                if span_start > 0 && j == 0 {
                    continue;
                }
                let is_pin = span_start == 0 && j == 0;
                pts.push(rp);
                pinned.push(is_pin);
            }
            if let Some(last_pin) = pinned.last_mut() {
                *last_pin = sub_pin[i] || i + 1 == sub_pts.len();
            }
            span_start = i;
        }
    }
    if pts.len() < 3 {
        return (pts, pinned);
    }

    // 3. Organic meander on gentle plains (slope < 0.025, amplitude 5..12) + 4 smoothing passes.
    let mut cum = vec![0.0_f64; pts.len()];
    for k in 1..pts.len() {
        cum[k] = cum[k - 1] + (pts[k].x - pts[k - 1].x).hypot(pts[k].z - pts[k - 1].z);
    }
    let res_orig_h: Vec<f64> = pts.iter().map(|p| h_at(p.x, p.z)).collect();

    let mut pin_dist_f = vec![f64::INFINITY; pts.len()];
    let mut pin_dist_b = vec![f64::INFINITY; pts.len()];
    for k in 0..pts.len() {
        if pinned[k] {
            pin_dist_f[k] = 0.0;
        } else if k > 0 {
            pin_dist_f[k] = pin_dist_f[k - 1] + (cum[k] - cum[k - 1]);
        }
    }
    for k in (0..pts.len()).rev() {
        if pinned[k] {
            pin_dist_b[k] = 0.0;
        } else if k + 1 < pts.len() {
            pin_dist_b[k] = pin_dist_b[k + 1] + (cum[k + 1] - cum[k]);
        }
    }

    let meander_seed = mix64((ctx.seed as u64) ^ 0xd6e8_feb8_6659_fd93);
    let orig_pts = pts.clone();
    for k in 1..pts.len() - 1 {
        if pinned[k] {
            continue;
        }
        let tx = orig_pts[k + 1].x - orig_pts[k - 1].x;
        let tz = orig_pts[k + 1].z - orig_pts[k - 1].z;
        let tl = tx.hypot(tz);
        if tl < 1e-6 {
            continue;
        }
        let nx = -tz / tl;
        let nz = tx / tl;

        let lo = k.saturating_sub(2);
        let hi = (k + 2).min(pts.len() - 1);
        let arc = (cum[hi] - cum[lo]).max(1.0);
        let slope = (res_orig_h[lo] - res_orig_h[hi]).abs() / arc;
        if slope >= 0.025 {
            continue;
        }
        let h_c = res_orig_h[k];
        let h_l = h_at(orig_pts[k].x + nx * 16.0, orig_pts[k].z + nz * 16.0);
        let h_r = h_at(orig_pts[k].x - nx * 16.0, orig_pts[k].z - nz * 16.0);
        if h_l > h_c + 2.2 || h_r > h_c + 2.2 {
            continue;
        }

        let pin_taper = smoothstep01(pin_dist_f[k].min(pin_dist_b[k]) / 36.0);
        let slope_taper = 1.0 - smoothstep01((slope - 0.017) / 0.008);
        let size_t = ((orig_pts[k].acc - f64::from(PF_RIVER_ACC)) / 2400.0).clamp(0.0, 1.0);
        let amp = 5.0 + 7.0 * size_t;
        let n = value_noise_2d(meander_seed, orig_pts[k].x / 120.0, orig_pts[k].z / 120.0);
        let off = amp * n * pin_taper * slope_taper;
        let cx = orig_pts[k].x + nx * off;
        let cz = orig_pts[k].z + nz * off;
        if h_at(cx, cz) <= h_c + 1.5 {
            pts[k].x = cx;
            pts[k].z = cz;
        } else {
            let hx = orig_pts[k].x + nx * (0.5 * off);
            let hz = orig_pts[k].z + nz * (0.5 * off);
            if h_at(hx, hz) <= h_c + 1.5 {
                pts[k].x = hx;
                pts[k].z = hz;
            }
        }
    }

    for _ in 0..4 {
        let old = pts.clone();
        for k in 1..old.len() - 1 {
            if pinned[k] {
                continue;
            }
            let cx = 0.5 * old[k].x + 0.25 * (old[k - 1].x + old[k + 1].x);
            let cz = 0.5 * old[k].z + 0.25 * (old[k - 1].z + old[k + 1].z);
            if h_at(cx, cz) <= res_orig_h[k] + 1.6 {
                pts[k].x = cx;
                pts[k].z = cz;
            }
        }
    }

    (pts, pinned)
}

fn build_pflood_smooth_chains(
    ctx: MacroCtx,
    work_h: &[f64],
    parent: &[i32],
    acc: &[f32],
    lake_active: &[bool],
    lake_w: &[f64],
) -> Vec<PFloodSmoothChain> {
    let center = |idx: usize| -> (f64, f64) {
        let gx = idx % PF_G;
        let gz = idx / PF_G;
        (
            f64::from(ctx.origin_x + gx as i32 * PF_STEP + 4),
            f64::from(ctx.origin_z + gz as i32 * PF_STEP + 4),
        )
    };
    let cells = PF_G * PF_G;
    let river: Vec<bool> = (0..cells)
        .map(|i| work_h[i] >= 63.0 && !lake_active[i] && acc[i] >= PF_RIVER_ACC)
        .collect();
    let mut upcnt = vec![0_u8; cells];
    let mut from_lake = vec![false; cells];
    for v in 0..cells {
        let p = parent[v];
        if p < 0 {
            continue;
        }
        let pu = p as usize;
        if !river[pu] {
            continue;
        }
        if river[v] {
            upcnt[pu] = upcnt[pu].saturating_add(1);
        }
        if lake_active[v] {
            from_lake[pu] = true;
        }
    }
    let starts: Vec<usize> = (0..cells)
        .filter(|&i| river[i] && (from_lake[i] || upcnt[i] == 0))
        .collect();

    let mouth_acc = |start: usize| -> f32 {
        let mut cur = start;
        let mut best = acc[cur];
        for _ in 0..cells {
            let p = parent[cur];
            if p < 0 {
                break;
            }
            let pu = p as usize;
            if !river[pu] {
                break;
            }
            cur = pu;
            best = best.max(acc[cur]);
        }
        best
    };
    let mut start_keys: Vec<(usize, f32, bool)> = starts
        .into_iter()
        .map(|s| (s, mouth_acc(s), from_lake[s]))
        .collect();
    start_keys.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| b.2.cmp(&a.2)));

    let mut covered = vec![false; cells];
    let mut snapped_pos: Vec<Option<(f64, f64)>> = vec![None; cells];
    let mut out = Vec::new();
    for (start, _, _) in start_keys {
        if covered[start] {
            continue;
        }
        let (src_lake_cell, src_w) = if from_lake[start] {
            let sx = (start % PF_G) as i32;
            let sz = (start / PF_G) as i32;
            let mut best: Option<(f64, usize)> = None;
            for &(dx, dz, _) in &PF_DIRS {
                let nx = sx + dx;
                let nz = sz + dz;
                if nx < 0 || nz < 0 || nx >= PF_G as i32 || nz >= PF_G as i32 {
                    continue;
                }
                let v = nz as usize * PF_G + nx as usize;
                if lake_active[v] && parent[v] == start as i32 {
                    let wl = lake_w[v];
                    if best.is_none_or(|(bw, _)| wl < bw) {
                        best = Some((wl, v));
                    }
                }
            }
            match best {
                Some((wl, cell)) => (Some(cell), Some(wl)),
                None => (None, None),
            }
        } else {
            (None, None)
        };

        let mut chain: Vec<PfaPoint> = Vec::new();
        let mut raw_cells: Vec<Option<usize>> = Vec::new();
        if let Some(sc) = src_lake_cell {
            let (lx, lz) = center(sc);
            chain.push(PfaPoint {
                x: lx,
                z: lz,
                acc: f64::from(acc[sc]),
            });
            raw_cells.push(None);
        }
        let mut ends_ocean = false;
        let mut cur = start;
        loop {
            if covered[cur] {
                let (tx, tz) = snapped_pos[cur].unwrap_or_else(|| center(cur));
                if chain
                    .last()
                    .is_none_or(|p| (p.x - tx).abs() > 1e-6 || (p.z - tz).abs() > 1e-6)
                {
                    chain.push(PfaPoint {
                        x: tx,
                        z: tz,
                        acc: f64::from(acc[cur]),
                    });
                    raw_cells.push(None);
                } else if let Some(last) = chain.last_mut() {
                    last.x = tx;
                    last.z = tz;
                }
                break;
            }
            covered[cur] = true;
            let (cx, cz) = center(cur);
            chain.push(PfaPoint {
                x: cx,
                z: cz,
                acc: f64::from(acc[cur]),
            });
            raw_cells.push(Some(cur));
            let p = parent[cur];
            if p < 0 {
                break;
            }
            let pu = p as usize;
            if river[pu] {
                cur = pu;
                continue;
            }
            if work_h[pu] < 63.0 {
                ends_ocean = true;
            }
            let (tx, tz) = center(pu);
            let last_acc = chain.last().map(|q| q.acc).unwrap_or(1.0);
            if chain
                .last()
                .is_none_or(|q| (q.x - tx).abs() > 1e-6 || (q.z - tz).abs() > 1e-6)
            {
                chain.push(PfaPoint {
                    x: tx,
                    z: tz,
                    acc: last_acc,
                });
                raw_cells.push(None);
            }
            break;
        }
        if chain.len() < 2 {
            continue;
        }
        let mut chain_pin = vec![false; chain.len()];
        chain_pin[0] = true;
        if let Some(lp) = chain_pin.last_mut() {
            *lp = true;
        }

        let orig_pts: Vec<(f64, f64)> = chain.iter().map(|p| (p.x, p.z)).collect();
        let (pts, pinned) = smooth_pflood_chain(ctx, work_h, chain, chain_pin);
        if pts.len() < 2 {
            continue;
        }
        let total_len: f64 = pts
            .windows(2)
            .map(|seg| (seg[1].x - seg[0].x).hypot(seg[1].z - seg[0].z))
            .sum();
        if total_len < 110.0 && !from_lake[start] && !ends_ocean {
            continue;
        }
        for (ri, cell_opt) in raw_cells.iter().enumerate() {
            let Some(cell) = *cell_opt else {
                continue;
            };
            let (ox, oz) = orig_pts[ri];
            let mut best_d2 = f64::INFINITY;
            let mut best_q = (pts[0].x, pts[0].z);
            for seg in pts.windows(2) {
                let dx = seg[1].x - seg[0].x;
                let dz = seg[1].z - seg[0].z;
                let len2 = dx * dx + dz * dz;
                let t = if len2 > 1e-12 {
                    (((ox - seg[0].x) * dx + (oz - seg[0].z) * dz) / len2).clamp(0.0, 1.0)
                } else {
                    0.0
                };
                let qx = seg[0].x + dx * t;
                let qz = seg[0].z + dz * t;
                let d2 = (ox - qx).powi(2) + (oz - qz).powi(2);
                if d2 < best_d2 {
                    best_d2 = d2;
                    best_q = (qx, qz);
                }
            }
            snapped_pos[cell] = Some(best_q);
        }
        let mut min_x = f64::INFINITY;
        let mut max_x = f64::NEG_INFINITY;
        let mut min_z = f64::INFINITY;
        let mut max_z = f64::NEG_INFINITY;
        for p in &pts {
            min_x = min_x.min(p.x);
            max_x = max_x.max(p.x);
            min_z = min_z.min(p.z);
            max_z = max_z.max(p.z);
        }
        out.push(PFloodSmoothChain {
            pts,
            pinned,
            min_x,
            max_x,
            min_z,
            max_z,
            from_lake: from_lake[start],
            src_w,
            ends_ocean,
        });
    }
    out
}

fn place_river_lakes(
    seed: u64,
    origin_x: i32,
    origin_z: i32,
    raw_h: &[f64],
    work_h: &[f64],
    smooth_chains: &[PFloodSmoothChain],
    lakes: &mut Vec<LakeInstance>,
) {
    let mut oxbow = 0_usize;
    let mut landslide = 0_usize;
    let mut travertine = 0_usize;
    let mut oxbow_pts: Vec<(f64, f64)> = Vec::new();
    let mut landslide_pts: Vec<(f64, f64)> = Vec::new();
    let mut travertine_pts: Vec<(f64, f64)> = Vec::new();
    let far_from = |pts: &[(f64, f64)], x: f64, z: f64, min_d: f64| -> bool {
        let min_d2 = min_d * min_d;
        pts.iter()
            .all(|&(px, pz)| (px - x).powi(2) + (pz - z).powi(2) >= min_d2)
    };
    for (ci, ch) in smooth_chains.iter().enumerate() {
        if ch.pts.len() < 3 {
            continue;
        }
        for k in 1..ch.pts.len() - 1 {
            let p_cur = ch.pts[k];
            let wx = p_cur.x;
            let wz = p_cur.z;
            let h = macro_h_at(work_h, origin_x, origin_z, wx, wz);
            if h < 63.0 {
                continue;
            }
            let mut dx = ch.pts[k + 1].x - ch.pts[k - 1].x;
            let mut dz = ch.pts[k + 1].z - ch.pts[k - 1].z;
            let dl = (dx * dx + dz * dz).sqrt();
            if dl < 1e-6 {
                dx = 1.0;
                dz = 0.0;
            } else {
                dx /= dl;
                dz /= dl;
            }
            let nx = -dz;
            let nz = dx;
            let rk_a = ci as i64;
            let rk_b = k as i64;

            if oxbow < 5 && h <= 84.0 && p_cur.acc >= 3200.0 && far_from(&oxbow_pts, wx, wz, 650.0)
            {
                let r = lake_rand(seed, "lake.oxbow", rk_a, rk_b);
                if r < 0.005 {
                    let r2 = lake_rand(seed, "lake.oxbow.b", rk_a, rk_b);
                    let r3 = lake_rand(seed, "lake.oxbow.c", rk_a, rk_b);
                    let side = if r2 < 0.5 { -1.0 } else { 1.0 };
                    let off = 14.0 + 8.0 * r3;
                    let cx = wx + side * nx * off;
                    let cz = wz + side * nz * off;
                    let radius = 14.0 + 8.0 * lake_rand(seed, "lake.oxbow.d", rk_a, rk_b);
                    let aspect = 0.35 + 0.15 * lake_rand(seed, "lake.oxbow.e", rk_a, rk_b);
                    let (lo, hi) =
                        macro_min_max_h(raw_h, origin_x, origin_z, cx, cz, radius * aspect + 6.0);
                    if hi - lo <= 5.0
                        && far_from(&oxbow_pts, cx, cz, 650.0)
                        && !lake_too_close(lakes, cx, cz, radius)
                    {
                        let water_y =
                            (macro_min_max_h(raw_h, origin_x, origin_z, cx, cz, radius * aspect).0
                                - 0.5)
                                .floor();
                        let cut_cx = cx - side * nx * (radius * 0.55);
                        let cut_cz = cz - side * nz * (radius * 0.55);
                        lakes.push(LakeInstance {
                            kind: LakeKind14::Oxbow,
                            cx,
                            cz,
                            radius,
                            water_y: water_y.min(h.floor() - 1.0).max(63.0),
                            depth: 1.5 + lake_rand(seed, "lake.oxbow.f", rk_a, rk_b),
                            flow_through: false,
                            angle: dz.atan2(dx),
                            aspect,
                            inner_r: 0.0,
                            special: true,
                            pools: Vec::new(),
                            cut: Some((cut_cx, cut_cz, radius * 0.55)),
                        });
                        oxbow_pts.push((cx, cz));
                        oxbow += 1;
                    }
                }
            }

            if landslide < 2
                && (78.0..=128.0).contains(&h)
                && far_from(&landslide_pts, wx, wz, 1600.0)
            {
                let r = lake_rand(seed, "lake.landslide", rk_a, rk_b);
                if r < 0.0025 {
                    let radius = 12.0 + 8.0 * lake_rand(seed, "lake.landslide.b", rk_a, rk_b);
                    let aspect = 0.7 + 0.3 * lake_rand(seed, "lake.landslide.c", rk_a, rk_b);
                    let (lo, hi) = macro_min_max_h(raw_h, origin_x, origin_z, wx, wz, radius);
                    if hi - lo <= 9.0 && !lake_too_close(lakes, wx, wz, radius) {
                        let water_y =
                            (macro_min_max_h(raw_h, origin_x, origin_z, wx, wz, radius * 0.5).0
                                - 0.4)
                                .floor()
                                .min(h.floor());
                        lakes.push(LakeInstance {
                            kind: LakeKind14::LandslideDam,
                            cx: wx,
                            cz: wz,
                            radius,
                            water_y,
                            depth: 3.0 + 3.0 * lake_rand(seed, "lake.landslide.d", rk_a, rk_b),
                            flow_through: true,
                            angle: dz.atan2(dx),
                            aspect,
                            inner_r: 0.0,
                            special: true,
                            pools: Vec::new(),
                            cut: None,
                        });
                        landslide_pts.push((wx, wz));
                        landslide += 1;
                    }
                }
            }

            if travertine < 2
                && (68.0..=112.0).contains(&h)
                && far_from(&travertine_pts, wx, wz, 1600.0)
            {
                let r = lake_rand(seed, "lake.travertine", rk_a, rk_b);
                if r < 0.0025 {
                    let mut pools = Vec::new();
                    let mut ok = true;
                    let mut prev_y = f64::INFINITY;
                    let mut cur_idx = k;
                    let mut cum_step = 0.0_f64;
                    for m in 0..4 {
                        if m > 0 {
                            let target_dist = 10.0
                                + 3.0 * lake_rand(seed, "lake.travertine.sp", rk_a * 4 + m, rk_b);
                            let mut found_next = false;
                            while cur_idx + 1 < ch.pts.len() {
                                let a = ch.pts[cur_idx];
                                let b = ch.pts[cur_idx + 1];
                                cum_step += (b.x - a.x).hypot(b.z - a.z);
                                cur_idx += 1;
                                if cum_step >= target_dist {
                                    cum_step = 0.0;
                                    found_next = true;
                                    break;
                                }
                            }
                            if !found_next {
                                ok = false;
                                break;
                            }
                        }
                        let pcx = ch.pts[cur_idx].x;
                        let pcz = ch.pts[cur_idx].z;
                        let pr =
                            6.5 + 4.0 * lake_rand(seed, "lake.travertine.r", rk_a * 4 + m, rk_b);
                        let (plo, phi) = macro_min_max_h(raw_h, origin_x, origin_z, pcx, pcz, pr);
                        if phi - plo > 7.5 || plo < 63.5 {
                            ok = false;
                            break;
                        }
                        let mut wy = (plo - 0.3).floor();
                        if m > 0 {
                            let drop =
                                1.5 + lake_rand(seed, "lake.travertine.dr", rk_a * 4 + m, rk_b);
                            wy = wy.min((prev_y - drop).floor());
                        }
                        if wy < 63.0 {
                            ok = false;
                            break;
                        }
                        prev_y = wy;
                        pools.push(LakePool {
                            cx: pcx,
                            cz: pcz,
                            radius: pr,
                            water_y: wy,
                            depth: 1.2 + lake_rand(seed, "lake.travertine.d", rk_a * 4 + m, rk_b),
                        });
                    }
                    if ok && pools.len() == 4 {
                        let first = pools[0];
                        let last = *pools.last().expect("non-empty");
                        let cx = first.cx;
                        let cz = first.cz;
                        let radius = (last.cx - cx).hypot(last.cz - cz) + last.radius + 6.0;
                        if !lake_too_close(lakes, cx, cz, radius) {
                            lakes.push(LakeInstance {
                                kind: LakeKind14::Travertine,
                                cx,
                                cz,
                                radius,
                                water_y: first.water_y,
                                depth: first.depth,
                                flow_through: true,
                                angle: dz.atan2(dx),
                                aspect: 1.0,
                                inner_r: 0.0,
                                special: true,
                                pools,
                                cut: None,
                            });
                            travertine_pts.push((cx, cz));
                            travertine += 1;
                        }
                    }
                }
            }
        }
    }
}

type FlatCand = (f64, i64, i64, f64, f64, f64);
type MeteorCand = (f64, i64, i64, f64, f64, f64, usize);

fn place_flat_lakes(
    g: &Generator,
    ctx: MacroCtx,
    raw_h: &[f64],
    work_h: &[f64],
    acc: &[f32],
    lakes: &mut Vec<LakeInstance>,
) {
    let seed = ctx.seed as u64;
    let origin_x = ctx.origin_x;
    let origin_z = ctx.origin_z;
    let mut best_thermo: HashMap<(i32, i32), FlatCand> = HashMap::new();
    let mut best_cenote: HashMap<(i32, i32), FlatCand> = HashMap::new();
    let mut best_subglacial: HashMap<(i32, i32), FlatCand> = HashMap::new();
    let mut best_meteor: HashMap<(i32, i32), MeteorCand> = HashMap::new();

    for gz in 8..(PF_G - 8) {
        let wgz = origin_z.div_euclid(PF_STEP) + gz as i32;
        if wgz.rem_euclid(8) != 0 {
            continue;
        }
        let wgz64 = i64::from(wgz);
        let wz_i = wgz * PF_STEP + 4;
        let wz = f64::from(wz_i);
        for gx in 8..(PF_G - 8) {
            let wgx = origin_x.div_euclid(PF_STEP) + gx as i32;
            if wgx.rem_euclid(8) != 0 {
                continue;
            }
            let i = gz * PF_G + gx;
            let h = raw_h[i];
            if h < 63.0 {
                continue;
            }
            let wgx64 = i64::from(wgx);
            let wx_i = wgx * PF_STEP + 4;
            let wx = f64::from(wx_i);

            let th_cell = (wx_i.div_euclid(2048), wz_i.div_euclid(2048));
            let ce_cell = (wx_i.div_euclid(2560), wz_i.div_euclid(2560));
            let sg_cell = (wx_i.div_euclid(5120), wz_i.div_euclid(5120));
            let me_cell = (wx_i.div_euclid(6144), wz_i.div_euclid(6144));

            let in_cell_margin = |cell_size: i64| -> bool {
                let margin = cell_size / 5;
                let lx = i64::from(wx_i).rem_euclid(cell_size);
                let lz = i64::from(wz_i).rem_euclid(cell_size);
                lx >= margin && lx < cell_size - margin && lz >= margin && lz < cell_size - margin
            };

            let r_th = lake_rand(seed, "lake.thermo.rank", wgx64, wgz64);
            let r_ce = lake_rand(seed, "lake.cenote.rank", wgx64, wgz64);
            let r_sg = lake_rand(seed, "lake.subglacial.rank", wgx64, wgz64);
            let r_me = lake_rand(seed, "lake.meteor.rank", wgx64, wgz64);

            let want_th = in_cell_margin(2048)
                && r_th < 0.32
                && h <= 92.0
                && best_thermo.get(&th_cell).is_none_or(|b| r_th < b.0);
            let want_ce = in_cell_margin(2560)
                && r_ce < 0.32
                && (70.0..=105.0).contains(&h)
                && best_cenote.get(&ce_cell).is_none_or(|b| r_ce < b.0);
            let want_sg = in_cell_margin(5120)
                && r_sg < 0.30
                && h >= 76.0
                && best_subglacial.get(&sg_cell).is_none_or(|b| r_sg < b.0);
            let want_me = in_cell_margin(6144)
                && r_me < 0.25
                && (65.0..=98.0).contains(&h)
                && best_meteor.get(&me_cell).is_none_or(|b| r_me < b.0);

            if !(want_th || want_ce || want_sg || want_me) {
                continue;
            }

            let (t_c, arid) = if want_th || want_ce || want_sg {
                lake_climate(g, wx, wz)
            } else {
                (10.0, 1.0)
            };
            let t_eff = t_c - (h - 64.0).max(0.0) * 0.065;

            if want_th && t_eff <= -1.2 {
                let (lo, hi) = macro_min_max_h(raw_h, origin_x, origin_z, wx, wz, 80.0);
                if hi - lo <= 6.0
                    && !macro_river_near(work_h, acc, origin_x, origin_z, wx, wz, 6)
                    && !lake_too_close(lakes, wx, wz, 55.0)
                {
                    best_thermo.insert(th_cell, (r_th, wgx64, wgz64, wx, wz, h));
                }
            }

            if want_ce && t_c >= 10.0 && arid <= 1.35 {
                let (lo, hi) = macro_min_max_h(raw_h, origin_x, origin_z, wx, wz, 16.0);
                if hi - lo <= 6.0
                    && !macro_river_near(work_h, acc, origin_x, origin_z, wx, wz, 7)
                    && !macro_ocean_near(raw_h, origin_x, origin_z, wx, wz, 8)
                    && !lake_too_close(lakes, wx, wz, 22.0)
                {
                    best_cenote.insert(ce_cell, (r_ce, wgx64, wgz64, wx, wz, lo));
                }
            }

            if want_sg && t_eff <= -1.5 {
                let (lo, hi) = macro_min_max_h(raw_h, origin_x, origin_z, wx, wz, 28.0);
                if hi - lo <= 10.0 && !lake_too_close(lakes, wx, wz, 34.0) {
                    best_subglacial.insert(sg_cell, (r_sg, wgx64, wgz64, wx, wz, lo));
                }
            }

            if want_me {
                let (lo, hi) = macro_min_max_h(raw_h, origin_x, origin_z, wx, wz, 45.0);
                if hi - lo <= 11.0
                    && !macro_ocean_near(raw_h, origin_x, origin_z, wx, wz, 10)
                    && !lake_too_close(lakes, wx, wz, 44.0)
                {
                    best_meteor.insert(me_cell, (r_me, wgx64, wgz64, wx, wz, lo, i));
                }
            }
        }
    }

    let mut th_keys: Vec<(i32, i32)> = best_thermo.keys().copied().collect();
    th_keys.sort();
    for key in th_keys {
        let (_, wgx64, wgz64, wx, wz, h) = best_thermo[&key];
        if lake_too_close(lakes, wx, wz, 55.0) {
            continue;
        }
        let count = 14 + (lake_rand(seed, "lake.thermo.n", wgx64, wgz64) * 9.0) as usize;
        let mut pools = Vec::with_capacity(count.min(22));
        for k in 0..count.min(22) {
            let kk = k as i64;
            let a =
                std::f64::consts::TAU * lake_rand(seed, "lake.thermo.a", wgx64 * 32 + kk, wgz64);
            let rr =
                8.0 + 42.0 * lake_rand(seed, "lake.thermo.dist", wgx64 * 32 + kk, wgz64).sqrt();
            let pcx = wx + a.cos() * rr;
            let pcz = wz + a.sin() * rr;
            if macro_river_near(work_h, acc, origin_x, origin_z, pcx, pcz, 3) {
                continue;
            }
            let pr = 4.0 + 6.0 * lake_rand(seed, "lake.thermo.r", wgx64 * 32 + kk, wgz64);
            let local_h = macro_h_at(raw_h, origin_x, origin_z, pcx, pcz);
            pools.push(LakePool {
                cx: pcx,
                cz: pcz,
                radius: pr,
                water_y: (local_h - 0.5).floor(),
                depth: 1.5 + 1.3 * lake_rand(seed, "lake.thermo.dp", wgx64 * 32 + kk, wgz64),
            });
        }
        if pools.is_empty() {
            continue;
        }
        lakes.push(LakeInstance {
            kind: LakeKind14::Thermokarst,
            cx: wx,
            cz: wz,
            radius: 55.0,
            water_y: (h - 1.0).floor(),
            depth: 2.0,
            flow_through: false,
            angle: 0.0,
            aspect: 1.0,
            inner_r: 0.0,
            special: true,
            pools,
            cut: None,
        });
    }

    let mut ce_keys: Vec<(i32, i32)> = best_cenote.keys().copied().collect();
    ce_keys.sort();
    for key in ce_keys {
        let (_, wgx64, wgz64, wx, wz, lo) = best_cenote[&key];
        if lake_too_close(lakes, wx, wz, 22.0) {
            continue;
        }
        let radius = 9.0 + 4.0 * lake_rand(seed, "lake.cenote.r", wgx64, wgz64);
        let water_y = (lo - 10.0).max(52.0).floor();
        let depth = 7.0 + 2.0 * lake_rand(seed, "lake.cenote.dp", wgx64, wgz64);
        lakes.push(LakeInstance {
            kind: LakeKind14::Cenote,
            cx: wx,
            cz: wz,
            radius,
            water_y,
            depth,
            flow_through: false,
            angle: 0.0,
            aspect: 1.0,
            inner_r: 0.0,
            special: true,
            pools: Vec::new(),
            cut: None,
        });
    }

    let mut sg_keys: Vec<(i32, i32)> = best_subglacial.keys().copied().collect();
    sg_keys.sort();
    for key in sg_keys {
        let (_, wgx64, wgz64, wx, wz, lo) = best_subglacial[&key];
        if lake_too_close(lakes, wx, wz, 34.0) {
            continue;
        }
        let radius = 22.0 + 8.0 * lake_rand(seed, "lake.subglacial.r", wgx64, wgz64);
        let water_y = (lo - 7.0).max(58.0).floor();
        lakes.push(LakeInstance {
            kind: LakeKind14::Subglacial,
            cx: wx,
            cz: wz,
            radius,
            water_y,
            depth: 7.0,
            flow_through: false,
            angle: 0.0,
            aspect: 1.0,
            inner_r: 0.0,
            special: true,
            pools: Vec::new(),
            cut: None,
        });
    }

    let mut me_keys: Vec<(i32, i32)> = best_meteor.keys().copied().collect();
    me_keys.sort();
    for key in me_keys {
        let (_, wgx64, wgz64, wx, wz, _lo, i) = best_meteor[&key];
        if lake_too_close(lakes, wx, wz, 44.0) {
            continue;
        }
        let radius = 30.0 + 10.0 * lake_rand(seed, "lake.meteor.r", wgx64, wgz64);
        let inner_r = 10.0 + 4.0 * lake_rand(seed, "lake.meteor.i", wgx64, wgz64);
        let median_rim_h = macro_ring_median_h(raw_h, origin_x, origin_z, wx, wz, radius);
        let water_y = (median_rim_h - 1.0).floor();
        let flow =
            macro_river_near(work_h, acc, origin_x, origin_z, wx, wz, 6) || acc[i] >= PF_RIVER_ACC;
        lakes.push(LakeInstance {
            kind: LakeKind14::Meteorite,
            cx: wx,
            cz: wz,
            radius,
            water_y,
            depth: 5.0 + 1.5 * lake_rand(seed, "lake.meteor.dp", wgx64, wgz64),
            flow_through: flow,
            angle: 0.0,
            aspect: 1.0,
            inner_r,
            special: true,
            pools: Vec::new(),
            cut: None,
        });
    }
}

struct PFloodMacro {
    seed: u64,
    origin_x: i32,
    origin_z: i32,
    raw_h: Vec<f64>,
    work_h: Vec<f64>,
    lake_active: Vec<bool>,
    lake_w: Vec<f64>,
    lake_kind: Vec<u8>,
    lake_depth: Vec<f32>,
    lake_flow: Vec<bool>,
    smooth_chains: Vec<PFloodSmoothChain>,
    lakes: Vec<LakeInstance>,
}

impl PFloodMacro {
    fn build(g: &Generator, reg_x: i32, reg_z: i32) -> Self {
        let origin_x = reg_x * PF_REGION - PF_HALO;
        let origin_z = reg_z * PF_REGION - PF_HALO;
        let seed_u64 = g.seed();
        let ctx = MacroCtx {
            seed: seed_u64 as i64,
            origin_x,
            origin_z,
        };
        let cells = PF_G * PF_G;
        let mut raw_h = vec![63.0_f64; cells];
        for gz in 0..PF_G {
            let wz = origin_z + gz as i32 * PF_STEP + 4;
            for gx in 0..PF_G {
                let wx = origin_x + gx as i32 * PF_STEP + 4;
                raw_h[gz * PF_G + gx] = g
                    .dry_surface_at(f64::from(wx), f64::from(wz))
                    .ok()
                    .flatten()
                    .unwrap_or(63.0);
            }
        }

        let mut work_h = raw_h.clone();
        let mut in_comp = vec![false; cells];
        for _ in 0..2 {
            let pass = run_priority_flood(&work_h, ctx.seed, origin_x, origin_z);
            let mut order: Vec<usize> = (0..pass.basins.len()).collect();
            order.sort_by(|&a, &b| {
                pass.basins[b]
                    .min_level
                    .total_cmp(&pass.basins[a].min_level)
            });
            for bi in order {
                let basin = &pass.basins[bi];
                if basin.min_level > 95.0 {
                    continue;
                }
                if basin.min_level <= 65.5
                    && basin.area >= 16
                    && basin.area <= 250
                    && basin_near_ocean(&raw_h, &basin.cells, 5)
                {
                    continue;
                }
                let candidate =
                    basin.max_depth <= 7.5 || (basin.area >= 180 && basin.max_depth <= 14.0);
                if !candidate {
                    continue;
                }
                let max_allowed_barrier = if basin.area >= 180 { 10.0 } else { 6.5 };
                for &c in &basin.cells {
                    in_comp[c] = true;
                }
                let path = breach_target_path(&work_h, basin, max_allowed_barrier, &in_comp, ctx);
                for &c in &basin.cells {
                    in_comp[c] = false;
                }
                if let Some(path) = path {
                    apply_breach_path(&mut work_h, &path, basin.pit_h, ctx);
                }
            }
        }
        // 2 passes of 3x3 Gaussian smoothing over the breach delta field.
        let mut delta: Vec<f64> = (0..cells)
            .map(|i| (work_h[i] - raw_h[i]).min(0.0))
            .collect();
        let mut next_delta = vec![0.0_f64; cells];
        for _ in 0..2 {
            for gz in 0..PF_G {
                let zm = gz.saturating_sub(1) * PF_G;
                let z0 = gz * PF_G;
                let zp = (gz + 1).min(PF_G - 1) * PF_G;
                for gx in 0..PF_G {
                    let xm = gx.saturating_sub(1);
                    let xp = (gx + 1).min(PF_G - 1);
                    let sum = 4.0 * delta[z0 + gx]
                        + 2.0 * (delta[z0 + xm] + delta[z0 + xp] + delta[zm + gx] + delta[zp + gx])
                        + (delta[zm + xm] + delta[zm + xp] + delta[zp + xm] + delta[zp + xp]);
                    next_delta[z0 + gx] = sum / 16.0;
                }
            }
            std::mem::swap(&mut delta, &mut next_delta);
        }
        for i in 0..cells {
            work_h[i] = raw_h[i] + delta[i].min(0.0);
        }
        let result = run_priority_flood(&work_h, ctx.seed, origin_x, origin_z);

        let mut lake_active = vec![false; cells];
        let mut lake_w = vec![0.0_f64; cells];
        let mut lake_kind = vec![0_u8; cells];
        let mut lake_depth = vec![0.0_f32; cells];
        let mut lake_flow = vec![false; cells];
        let mut lakes = Vec::new();
        let mut candidates = Vec::new();
        for (bi, basin) in result.basins.iter().enumerate() {
            let Some(cb) = classify_natural_lake(g, ctx, &raw_h, &work_h, &result.acc, basin, bi)
            else {
                continue;
            };
            let mut cx = 0.0;
            let mut cz = 0.0;
            for &c in &basin.cells {
                cx += f64::from(origin_x + (c % PF_G) as i32 * PF_STEP + 4);
                cz += f64::from(origin_z + (c / PF_G) as i32 * PF_STEP + 4);
            }
            let inv = 1.0 / basin.cells.len().max(1) as f64;
            cx *= inv;
            cz *= inv;
            let score = basin.area as f64 * basin.max_depth;
            candidates.push((bi, cb, cx, cz, score));
        }
        candidates.sort_by(|a, b| b.4.total_cmp(&a.4));
        let mut accepted_natural: Vec<(LakeKind14, f64, f64)> = Vec::new();
        for (bi, cb, cx, cz, _score) in candidates {
            let basin = &result.basins[bi];
            if basin.area < 40
                && accepted_natural
                    .iter()
                    .any(|&(ak, ax, az)| ak == cb.kind && (cx - ax).hypot(cz - az) < 320.0)
            {
                continue;
            }
            let w = basin.min_level.floor().max(63.0);
            for &c in &basin.cells {
                lake_active[c] = true;
                lake_w[c] = w;
                lake_kind[c] = cb.kind.code();
                lake_depth[c] = cb.depth as f32;
                lake_flow[c] = cb.flow;
            }
            accepted_natural.push((cb.kind, cx, cz));
            lakes.push(LakeInstance {
                kind: cb.kind,
                cx,
                cz,
                radius: cb.radius,
                water_y: w,
                depth: cb.depth,
                flow_through: cb.flow,
                angle: cb.angle,
                aspect: cb.aspect,
                inner_r: 0.0,
                special: false,
                pools: Vec::new(),
                cut: None,
            });
        }
        let smooth_chains = build_pflood_smooth_chains(
            ctx,
            &work_h,
            &result.parent,
            &result.acc,
            &lake_active,
            &lake_w,
        );
        place_river_lakes(
            seed_u64,
            origin_x,
            origin_z,
            &raw_h,
            &work_h,
            &smooth_chains,
            &mut lakes,
        );
        place_flat_lakes(g, ctx, &raw_h, &work_h, &result.acc, &mut lakes);

        Self {
            seed: seed_u64,
            origin_x,
            origin_z,
            raw_h,
            work_h,
            lake_active,
            lake_w,
            lake_kind,
            lake_depth,
            lake_flow,
            smooth_chains,
            lakes,
        }
    }

    fn breach_delta_bilinear(&self, wx: f64, wz: f64) -> f64 {
        let fx = ((wx - f64::from(self.origin_x) - 4.0) / f64::from(PF_STEP))
            .clamp(0.0, (PF_G - 1) as f64);
        let fz = ((wz - f64::from(self.origin_z) - 4.0) / f64::from(PF_STEP))
            .clamp(0.0, (PF_G - 1) as f64);
        let x0 = fx.floor() as usize;
        let z0 = fz.floor() as usize;
        let x1 = (x0 + 1).min(PF_G - 1);
        let z1 = (z0 + 1).min(PF_G - 1);
        let tx = fx - x0 as f64;
        let tz = fz - z0 as f64;
        let d_at = |gx: usize, gz: usize| -> f64 {
            let i = gz * PF_G + gx;
            (self.work_h[i] - self.raw_h[i]).min(0.0)
        };
        let d00 = d_at(x0, z0);
        let d10 = d_at(x1, z0);
        let d01 = d_at(x0, z1);
        let d11 = d_at(x1, z1);
        let d0 = d00 + (d10 - d00) * tx;
        let d1 = d01 + (d11 - d01) * tx;
        (d0 + (d1 - d0) * tz).min(0.0)
    }
}

pub struct PFloodTile {
    x0: i32,
    z0: i32,
    sy: Vec<f32>,
    calm: Vec<f32>,
    cave_band: Vec<Option<(i32, i32)>>,
    columns: Vec<WaterColumn>,
    lake_kind: Vec<u8>,
    in_shore_dist: Vec<u8>,
    d_wet: Vec<u16>,
    special_lakes: Arc<Vec<LakeInstance>>,
}

impl PFloodTile {
    fn build(g: &Generator, m: &PFloodMacro, tx: i32, tz: i32) -> Self {
        let x0 = tx * TILE_SIZE;
        let z0 = tz * TILE_SIZE;
        let ox = x0 - TILE_PAD;
        let oz = z0 - TILE_PAD;
        let w = (TILE_SIZE + TILE_PAD * 2) as usize;
        let h = w;
        let wh = w * h;
        let seed_u64 = m.seed;

        let s0 = S0Grid::build(
            g,
            f64::from(ox) - 16.0,
            f64::from(ox + w as i32) + 16.0,
            f64::from(oz) - 16.0,
            f64::from(oz + h as i32) + 16.0,
        );

        let mgx_min = ((ox - m.origin_x).div_euclid(PF_STEP) - 3).clamp(0, PF_G as i32 - 1);
        let mgx_max =
            ((ox + w as i32 - m.origin_x).div_euclid(PF_STEP) + 3).clamp(0, PF_G as i32 - 1);
        let mgz_min = ((oz - m.origin_z).div_euclid(PF_STEP) - 3).clamp(0, PF_G as i32 - 1);
        let mgz_max =
            ((oz + h as i32 - m.origin_z).div_euclid(PF_STEP) + 3).clamp(0, PF_G as i32 - 1);
        let mut any_lake_near = false;
        'lk: for mz in mgz_min..=mgz_max {
            for mx in mgx_min..=mgx_max {
                if m.lake_active[mz as usize * PF_G + mx as usize] {
                    any_lake_near = true;
                    break 'lk;
                }
            }
        }
        let shore_seed = subseed(seed_u64, "lake.shore.micro");
        let mut base = vec![0.0_f32; wh];
        let mut sy = vec![63.0_f32; wh];
        for iz in 0..h {
            let wz = oz + iz as i32;
            let mgz = (wz - m.origin_z).div_euclid(PF_STEP);
            for ix in 0..w {
                let wx = ox + ix as i32;
                let mut h0 = s0.sample(f64::from(wx), f64::from(wz))
                    + m.breach_delta_bilinear(f64::from(wx), f64::from(wz));
                if any_lake_near {
                    let mgx = (wx - m.origin_x).div_euclid(PF_STEP);
                    let mut best_band = 0.0_f64;
                    for dz in -3_i32..=3 {
                        let nz = mgz + dz;
                        if nz < 0 || nz >= PF_G as i32 {
                            continue;
                        }
                        for dx in -3_i32..=3 {
                            let nx = mgx + dx;
                            if nx < 0 || nx >= PF_G as i32 {
                                continue;
                            }
                            let mi = nz as usize * PF_G + nx as usize;
                            if !m.lake_active[mi] {
                                continue;
                            }
                            let cx = f64::from(m.origin_x + nx * PF_STEP + 4);
                            let cz = f64::from(m.origin_z + nz * PF_STEP + 4);
                            let dist_b = (f64::from(wx) - cx).hypot(f64::from(wz) - cz);
                            if dist_b >= 22.0 {
                                continue;
                            }
                            let diff = (h0 - m.lake_w[mi]).abs();
                            if diff < 8.0 {
                                let r_falloff = smoothstep01(1.0 - dist_b / 22.0);
                                let h_falloff = (1.0 - diff / 8.0).clamp(0.0, 1.0);
                                let band = h_falloff * h_falloff * r_falloff;
                                if band > best_band {
                                    best_band = band;
                                }
                            }
                        }
                    }
                    if best_band > 0.0 {
                        h0 += 1.45
                            * best_band
                            * shore_micro_h(shore_seed, f64::from(wx), f64::from(wz));
                    }
                }
                let i = iz * w + ix;
                base[i] = h0 as f32;
                sy[i] = h0 as f32;
            }
        }

        // Natural lakes: 1-block BFS flood-fill to real shoreline contour.
        let mut lake_mi = vec![usize::MAX; wh];
        let mut lake_w_px = vec![0.0_f64; wh];
        let mut flood_steps = vec![u8::MAX; wh];
        let mut flood_q: VecDeque<usize> = VecDeque::new();
        for iz in 0..h {
            let wz = oz + iz as i32;
            let mgz = (wz - m.origin_z).div_euclid(PF_STEP);
            if mgz < 0 || mgz >= PF_G as i32 {
                continue;
            }
            for ix in 0..w {
                let wx = ox + ix as i32;
                let mgx = (wx - m.origin_x).div_euclid(PF_STEP);
                if mgx < 0 || mgx >= PF_G as i32 {
                    continue;
                }
                let mi = mgz as usize * PF_G + mgx as usize;
                if !m.lake_active[mi] {
                    continue;
                }
                let i = iz * w + ix;
                if f64::from(base[i]) < m.lake_w[mi] + 0.15 {
                    lake_mi[i] = mi;
                    lake_w_px[i] = m.lake_w[mi];
                    flood_steps[i] = 0;
                    flood_q.push_back(i);
                }
            }
        }
        while let Some(i) = flood_q.pop_front() {
            let steps = flood_steps[i];
            if steps >= 20 {
                continue;
            }
            let mi = lake_mi[i];
            let wl = lake_w_px[i];
            let ix = i % w;
            let iz = i / w;
            for &(dx, dz) in &[(1_i32, 0_i32), (-1, 0), (0, 1), (0, -1)] {
                let nx = ix as i32 + dx;
                let nz = iz as i32 + dz;
                if nx < 0 || nz < 0 || nx >= w as i32 || nz >= h as i32 {
                    continue;
                }
                let ni = nz as usize * w + nx as usize;
                if lake_mi[ni] == usize::MAX && f64::from(base[ni]) < wl + 0.15 {
                    lake_mi[ni] = mi;
                    lake_w_px[ni] = wl;
                    flood_steps[ni] = steps + 1;
                    flood_q.push_back(ni);
                }
            }
        }

        // Inward BFS distance from dry shoreline (up to 40 blocks).
        let mut in_shore = vec![u8::MAX; wh];
        let mut shore_q: VecDeque<usize> = VecDeque::new();
        for iz in 0..h {
            for ix in 0..w {
                let i = iz * w + ix;
                if lake_mi[i] != usize::MAX {
                    continue;
                }
                let mut touches_wet = false;
                for &(dx, dz) in &[(1_i32, 0_i32), (-1, 0), (0, 1), (0, -1)] {
                    let nx = ix as i32 + dx;
                    let nz = iz as i32 + dz;
                    if nx < 0 || nz < 0 || nx >= w as i32 || nz >= h as i32 {
                        continue;
                    }
                    if lake_mi[nz as usize * w + nx as usize] != usize::MAX {
                        touches_wet = true;
                        break;
                    }
                }
                if touches_wet {
                    in_shore[i] = 0;
                    shore_q.push_back(i);
                }
            }
        }
        while let Some(i) = shore_q.pop_front() {
            let d = in_shore[i];
            if d >= 40 {
                continue;
            }
            let ix = i % w;
            let iz = i / w;
            for &(dx, dz) in &[(1_i32, 0_i32), (-1, 0), (0, 1), (0, -1)] {
                let nx = ix as i32 + dx;
                let nz = iz as i32 + dz;
                if nx < 0 || nz < 0 || nx >= w as i32 || nz >= h as i32 {
                    continue;
                }
                let ni = nz as usize * w + nx as usize;
                if lake_mi[ni] != usize::MAX && in_shore[ni] == u8::MAX {
                    in_shore[ni] = d + 1;
                    shore_q.push_back(ni);
                }
            }
        }

        let mut cols: Vec<Option<WaterColumn>> = vec![None; wh];
        let mut kind_buf = vec![0_u8; wh];
        let s0_sw = mix64(subseed(seed_u64, "swamp.hummock.0"));
        let s1_sw = mix64(subseed(seed_u64, "swamp.hummock.1"));
        let s_bed0 = mix64(subseed(seed_u64, "lake.bed.0"));
        let s_bed1 = mix64(subseed(seed_u64, "lake.bed.1"));
        let s_bed2 = mix64(subseed(seed_u64, "lake.bed.2"));
        for iz in 0..h {
            let wz = oz + iz as i32;
            for ix in 0..w {
                let i = iz * w + ix;
                let mi = lake_mi[i];
                if mi == usize::MAX {
                    continue;
                }
                let wx = ox + ix as i32;
                let w_level = lake_w_px[i];
                let sy0 = f64::from(base[i]);
                let Some(kind) = LakeKind14::from_u8(m.lake_kind[mi]) else {
                    continue;
                };
                let depth = f64::from(m.lake_depth[mi]).max(0.8);
                let w_top = w_level.floor() as i32;
                let start = sy0.min(w_level - 0.15);
                let target = w_level - depth;
                let div = if matches!(kind, LakeKind14::TectonicFjord | LakeKind14::AlpineCirque) {
                    16.0
                } else {
                    24.0
                };
                let in_d = f64::from(in_shore[i]);
                let shore_t = smoothstep01((in_d - 1.0) / div).powf(1.4);
                let eff_blend = 0.45 * shore_t;
                let mut bed = start - (start - target).max(0.0) * eff_blend;
                let bed_n = (0.55
                    * value_noise_2d(s_bed0, f64::from(wx) / 44.0, f64::from(wz) / 44.0)
                    + 0.30 * value_noise_2d(s_bed1, f64::from(wx) / 18.0, f64::from(wz) / 18.0)
                    + 0.15 * value_noise_2d(s_bed2, f64::from(wx) / 8.0, f64::from(wz) / 8.0))
                .clamp(-1.0, 1.0);
                let undul_w = smoothstep01((in_d - 1.5) / 10.0);
                bed += undul_w * (0.35 * depth + 1.6) * bed_n;
                bed = bed.min(w_level - 0.35);
                if kind == LakeKind14::Swamp && !m.lake_flow[mi] {
                    let n0 = value_noise_2d(s0_sw, f64::from(wx) / 16.0, f64::from(wz) / 16.0);
                    let n1 = value_noise_2d(s1_sw, f64::from(wx) / 7.0, f64::from(wz) / 7.0);
                    let sw_n = 0.70 * n0 + 0.30 * n1;
                    if sw_n > 0.42 {
                        let h_hum = w_level + (sw_n - 0.42) * 2.2;
                        sy[i] = h_hum.min(w_level + 1.0) as f32;
                        continue;
                    } else if sw_n > 0.25 {
                        bed = bed.max(w_level - 0.9);
                    }
                }
                sy[i] = bed as f32;
                let bed_i = bed.round() as i32;
                let (bed_mat, shore_mat) = lake_kind_materials(kind);
                let flow = if m.lake_flow[mi] {
                    FlowClass::Riffle
                } else {
                    FlowClass::Calm
                };
                kind_buf[i] = kind.code();
                cols[i] = Some(WaterColumn {
                    level: w_top + 1,
                    bed: bed_i,
                    surface: bed_i,
                    kind: SurfaceKind::Lake,
                    body: lake_kind_body(kind),
                    flow,
                    bed_mat,
                    shore_mat,
                    shore_level: w_top.clamp(0, u16::MAX as i32) as u16,
                    ..WaterColumn::default()
                });
            }
        }

        // Rivers from pre-smoothed macro chains (steep-slope snap +-3 blocks).
        let s0_max_x = s0.x0 + (s0.nx as f64 - 1.0) * s0.step;
        let s0_max_z = s0.z0 + (s0.nz as f64 - 1.0) * s0.step;
        let s0_at = |x: f64, z: f64| -> f64 {
            let h_val = if x >= s0.x0 && x <= s0_max_x && z >= s0.z0 && z <= s0_max_z {
                s0.sample(x, z)
            } else {
                g.dry_surface_at(x, z).ok().flatten().unwrap_or(63.0)
            };
            h_val + m.breach_delta_bilinear(x, z)
        };

        let mut segs: Vec<PfaSeg> = Vec::new();
        let near_x0 = f64::from(ox) - 48.0;
        let near_x1 = f64::from(ox + w as i32) + 48.0;
        let near_z0 = f64::from(oz) - 48.0;
        let near_z1 = f64::from(oz + h as i32) + 48.0;

        for ch in &m.smooth_chains {
            if ch.pts.len() < 2
                || ch.max_x < near_x0
                || ch.min_x > near_x1
                || ch.max_z < near_z0
                || ch.min_z > near_z1
            {
                continue;
            }
            let mut pts = ch.pts.clone();
            let mut hws: Vec<f64> = pts.iter().map(|p| river_hw(p.acc)).collect();
            if !ch.from_lake {
                for (k, hw) in hws.iter_mut().enumerate() {
                    *hw *= 0.35 + 0.65 * smoothstep01(k as f64 / 4.0);
                }
            }
            let mut snapped = vec![false; pts.len()];
            let mut any_snapped = false;
            for k in 1..pts.len().saturating_sub(1) {
                if ch.pinned.get(k).copied().unwrap_or(false) {
                    continue;
                }
                let tx = pts[k + 1].x - pts[k - 1].x;
                let tz = pts[k + 1].z - pts[k - 1].z;
                let tl = tx.hypot(tz);
                if tl < 1e-9 {
                    continue;
                }
                let nx = -tz / tl;
                let nz = tx / tl;
                let (x, z) = (pts[k].x, pts[k].z);
                let hw = hws[k];
                let ls = s0_at(x + nx * hw, z + nz * hw);
                let rs = s0_at(x - nx * hw, z - nz * hw);
                let cross_diff = ls.max(rs) - ls.min(rs);
                let along_slope =
                    (s0_at(pts[k - 1].x, pts[k - 1].z) - s0_at(pts[k + 1].x, pts[k + 1].z)).abs()
                        / tl.max(1.0);
                if cross_diff < 2.5 && along_slope < 0.035 {
                    continue;
                }
                let mut best_off = 0.0_f64;
                let mut best_score = s0_at(x, z);
                for step_off in -3..=3 {
                    let off = step_off as f64;
                    let score = s0_at(x + nx * off, z + nz * off) + 0.04 * off.abs();
                    if score < best_score {
                        best_score = score;
                        best_off = off;
                    }
                }
                if best_off.abs() > 0.0 {
                    pts[k].x = x + nx * best_off;
                    pts[k].z = z + nz * best_off;
                    snapped[k] = true;
                    any_snapped = true;
                }
            }
            if any_snapped && pts.len() > 2 {
                let prev = pts.clone();
                for k in 1..prev.len() - 1 {
                    if !snapped[k] {
                        continue;
                    }
                    pts[k].x = 0.7 * prev[k].x + 0.15 * prev[k - 1].x + 0.15 * prev[k + 1].x;
                    pts[k].z = 0.7 * prev[k].z + 0.15 * prev[k - 1].z + 0.15 * prev[k + 1].z;
                }
            }

            let mut levels: Vec<f64> = Vec::with_capacity(pts.len());
            for k in 0..pts.len() {
                let (ax, az, bx, bz) = if k == 0 {
                    (pts[0].x, pts[0].z, pts[1].x, pts[1].z)
                } else if k + 1 == pts.len() {
                    (pts[k - 1].x, pts[k - 1].z, pts[k].x, pts[k].z)
                } else {
                    (pts[k - 1].x, pts[k - 1].z, pts[k + 1].x, pts[k + 1].z)
                };
                let tx = bx - ax;
                let tz = bz - az;
                let tl = tx.hypot(tz);
                let (x, z) = (pts[k].x, pts[k].z);
                let raw_lvl = if tl < 1e-9 {
                    s0_at(x, z).max(63.0)
                } else {
                    let nx = -tz / tl;
                    let nz = tx / tl;
                    let hw = hws[k];
                    let c = s0_at(x, z);
                    let ls = s0_at(x + nx * hw, z + nz * hw);
                    let rs = s0_at(x - nx * hw, z - nz * hw);
                    c.min(ls).min(rs).max(63.0)
                };
                levels.push(raw_lvl);
            }
            if let Some(w_src) = ch.src_w {
                levels[0] = w_src.max(63.0);
            }
            for k in 1..levels.len() {
                levels[k] = levels[k].min(levels[k - 1]);
            }
            if ch.ends_ocean {
                let mut cum = vec![0.0_f64; pts.len()];
                for k in 1..pts.len() {
                    cum[k] = cum[k - 1] + (pts[k].x - pts[k - 1].x).hypot(pts[k].z - pts[k - 1].z);
                }
                let total = cum[pts.len() - 1];
                if total > 0.0 {
                    for k in 0..pts.len() {
                        let from_end = total - cum[k];
                        if from_end <= 24.0 {
                            let t = (1.0 - from_end / 24.0).clamp(0.0, 1.0);
                            levels[k] = lerp_f64(levels[k], 63.0, smoothstep01(t));
                        }
                    }
                    let last = pts.len() - 1;
                    levels[last] = 63.0;
                }
            }

            let depths: Vec<f64> = pts.iter().map(|p| river_depth(p.acc)).collect();
            for k in 0..pts.len() - 1 {
                let dx = pts[k + 1].x - pts[k].x;
                let dz = pts[k + 1].z - pts[k].z;
                let len = dx.hypot(dz);
                if len < 1e-6 {
                    continue;
                }
                let slope = (levels[k] - levels[k + 1]).max(0.0) / len;
                let flow = if slope >= 0.25 {
                    FlowClass::Cascade
                } else if slope >= 0.08 {
                    FlowClass::Rapid
                } else {
                    FlowClass::Calm
                };
                segs.push(PfaSeg {
                    ax: pts[k].x,
                    az: pts[k].z,
                    bx: pts[k + 1].x,
                    bz: pts[k + 1].z,
                    level_a: levels[k],
                    level_b: levels[k + 1],
                    hw_a: hws[k],
                    hw_b: hws[k + 1],
                    depth_a: depths[k],
                    depth_b: depths[k + 1],
                    flow,
                });
            }
        }

        let edge_seed = subseed(seed_u64, "water.pflood.edge");
        let mut buckets: HashMap<(i32, i32), Vec<usize>> = HashMap::new();
        const BUCKET: f64 = 16.0;
        for (si, s) in segs.iter().enumerate() {
            let margin = s.hw_a.max(s.hw_b) + 6.0;
            let bx0 = ((s.ax.min(s.bx) - margin) / BUCKET).floor() as i32;
            let bx1 = ((s.ax.max(s.bx) + margin) / BUCKET).floor() as i32;
            let bz0 = ((s.az.min(s.bz) - margin) / BUCKET).floor() as i32;
            let bz1 = ((s.az.max(s.bz) + margin) / BUCKET).floor() as i32;
            for bz in bz0..=bz1 {
                for bx in bx0..=bx1 {
                    buckets.entry((bx, bz)).or_default().push(si);
                }
            }
        }
        for iz in 0..h {
            let wz = oz + iz as i32;
            let bz = (f64::from(wz) / BUCKET).floor() as i32;
            for ix in 0..w {
                let wx = ox + ix as i32;
                let bx = (f64::from(wx) / BUCKET).floor() as i32;
                let Some(list) = buckets.get(&(bx, bz)) else {
                    continue;
                };
                let i = iz * w + ix;
                if cols[i].is_some() {
                    continue;
                }
                let base_sy = f64::from(base[i]);
                let edge_n = fbm2_unit(
                    edge_seed,
                    f64::from(wx) / 16.0,
                    f64::from(wz) / 16.0,
                    1.0,
                    2,
                    0.5,
                )
                .clamp(-1.0, 1.0);
                let mut best_wet: Option<(f64, i32, FlowClass)> = None;
                let mut dry_raise = base_sy;
                let mut dry_cut = base_sy;
                for &si in list {
                    let s = &segs[si];
                    let (d_abs, t) =
                        pfa_seg_dist(s.ax, s.az, s.bx, s.bz, f64::from(wx), f64::from(wz));
                    let hw = lerp_f64(s.hw_a, s.hw_b, t);
                    let amp = 1.4_f64.min(0.22 * hw);
                    let half_eff = (hw + amp * 0.5 * edge_n).max(1.2);
                    let d_wet = d_abs - half_eff;
                    let lvl = lerp_f64(s.level_a, s.level_b, t);
                    let w_top = river_w_top(lvl);
                    let wt = f64::from(w_top);
                    if d_wet <= 0.0 {
                        let depth = lerp_f64(s.depth_a, s.depth_b, t);
                        let shape = (1.0 - (d_abs / half_eff).powi(2)).max(0.35);
                        let bed = (wt - depth * shape).min(wt - 1.0);
                        let sy_cand = base_sy.min(bed);
                        if best_wet.is_none_or(|(bsy, _, _)| sy_cand < bsy) {
                            best_wet = Some((sy_cand, w_top, s.flow));
                        }
                    } else if d_wet <= 2.0 && base_sy < wt {
                        dry_raise = dry_raise.max(wt);
                    } else if d_wet <= 4.0 && base_sy > wt + 1.5 {
                        let t2 = smoothstep01(d_wet / 4.0);
                        let target = lerp_f64(wt + 0.5, base_sy, t2);
                        dry_cut = dry_cut.min(base_sy.min(target));
                    }
                }
                if let Some((sy_cand, w_top, flow)) = best_wet {
                    let bed_i = sy_cand.round() as i32;
                    sy[i] = sy_cand as f32;
                    let (bed_mat, shore_mat) = if flow == FlowClass::Calm {
                        (BedMaterial::Sand, BedMaterial::Sand)
                    } else {
                        (BedMaterial::Gravel, BedMaterial::Gravel)
                    };
                    cols[i] = Some(WaterColumn {
                        level: w_top + 1,
                        bed: bed_i,
                        surface: bed_i,
                        kind: SurfaceKind::River,
                        body: WaterBody::River,
                        flow,
                        bed_mat,
                        shore_mat,
                        shore_level: w_top.clamp(0, u16::MAX as i32) as u16,
                        ..WaterColumn::default()
                    });
                } else {
                    let dry_cand = if dry_raise > base_sy {
                        dry_raise
                    } else {
                        dry_cut
                    };
                    if (dry_cand - base_sy).abs() > 1e-9 {
                        sy[i] = dry_cand as f32;
                    }
                }
            }
        }

        // 8-neighbor bank sealing (flush to maximum neighbor water top).
        let mut bank_wt1: Vec<Option<i32>> = vec![None; wh];
        for iz in 0..h {
            for ix in 0..w {
                let i = iz * w + ix;
                if cols[i].is_some_and(|c| c.level != WaterColumn::NONE) {
                    continue;
                }
                let mut max_wt: Option<i32> = None;
                for dz in -1_i32..=1 {
                    for dx in -1_i32..=1 {
                        if dx == 0 && dz == 0 {
                            continue;
                        }
                        let nx = ix as i32 + dx;
                        let nz = iz as i32 + dz;
                        if nx < 0 || nz < 0 || nx >= w as i32 || nz >= h as i32 {
                            continue;
                        }
                        let ni = nz as usize * w + nx as usize;
                        let Some(c) = cols[ni] else {
                            continue;
                        };
                        if c.level == WaterColumn::NONE {
                            continue;
                        }
                        let wt = c.level - 1;
                        max_wt = Some(max_wt.map_or(wt, |v| v.max(wt)));
                    }
                }
                if let Some(wt) = max_wt {
                    bank_wt1[i] = Some(wt);
                    sy[i] = sy[i].max(wt as f32);
                }
            }
        }

        let mut dist = vec![u16::MAX; wh];
        let mut near_top = vec![0_i32; wh];
        let mut queue: VecDeque<usize> = VecDeque::new();
        for i in 0..wh {
            if let Some(c) = cols[i]
                && c.level != WaterColumn::NONE
            {
                dist[i] = 0;
                near_top[i] = c.level - 1;
                queue.push_back(i);
            }
        }
        while let Some(i) = queue.pop_front() {
            let d = dist[i];
            let ix = i % w;
            let iz = i / w;
            for dz in -1_i32..=1 {
                for dx in -1_i32..=1 {
                    if dx == 0 && dz == 0 {
                        continue;
                    }
                    let nx = ix as i32 + dx;
                    let nz = iz as i32 + dz;
                    if nx < 0 || nz < 0 || nx >= w as i32 || nz >= h as i32 {
                        continue;
                    }
                    let ni = nz as usize * w + nx as usize;
                    if dist[ni] != u16::MAX {
                        continue;
                    }
                    dist[ni] = d.saturating_add(1);
                    near_top[ni] = near_top[i];
                    queue.push_back(ni);
                }
            }
        }
        for i in 0..wh {
            if dist[i] == 1 {
                near_top[i] = bank_wt1[i].unwrap_or(near_top[i]);
            }
        }
        for iz in 0..h {
            for ix in 0..w {
                let i = iz * w + ix;
                if dist[i] != 2 {
                    continue;
                }
                let mut best = near_top[i];
                for dz in -1_i32..=1 {
                    for dx in -1_i32..=1 {
                        if dx == 0 && dz == 0 {
                            continue;
                        }
                        let nx = ix as i32 + dx;
                        let nz = iz as i32 + dz;
                        if nx < 0 || nz < 0 || nx >= w as i32 || nz >= h as i32 {
                            continue;
                        }
                        let ni = nz as usize * w + nx as usize;
                        if dist[ni] == 1 {
                            best = best.max(near_top[ni]);
                        }
                    }
                }
                near_top[i] = best;
            }
        }

        let mut calm = vec![1.0_f32; wh];
        let mut cave_band: Vec<Option<(i32, i32)>> = vec![None; wh];
        for i in 0..wh {
            if dist[i] == u16::MAX {
                calm[i] = 1.0;
                cave_band[i] = None;
            } else if dist[i] == 0 {
                let is_nat_lake = lake_mi[i] != usize::MAX
                    && cols[i].is_some_and(|c| c.kind == SurfaceKind::Lake);
                let bed = cols[i]
                    .filter(|c| c.bed != WaterColumn::NONE)
                    .map(|c| c.bed)
                    .unwrap_or_else(|| sy[i].round() as i32);
                if is_nat_lake {
                    let in_d = f64::from(in_shore[i]);
                    let deep_t = smoothstep01((in_d - 1.0) / 10.0);
                    calm[i] = (0.20 + 0.60 * deep_t) as f32;
                    cave_band[i] = Some((bed - 9, bed - 4));
                } else {
                    calm[i] = 0.0;
                    cave_band[i] = Some((bed - 4, bed));
                }
            } else {
                let d = f64::from(dist[i]);
                calm[i] = (0.20 + 0.80 * smoothstep01((d - 1.0) / 9.0)) as f32;
                cave_band[i] = if dist[i] <= 2 {
                    Some((near_top[i] - 6, near_top[i]))
                } else {
                    None
                };
            }
        }

        // Keep Cenote wells calm and unblocked by cave_band.
        for inst in &m.lakes {
            if inst.kind != LakeKind14::Cenote {
                continue;
            }
            let rr = inst.radius * 1.32 + 2.0;
            let rr2 = rr * rr;
            let ix0 = ((inst.cx - rr).floor() as i32 - ox).max(0);
            let ix1 = ((inst.cx + rr).ceil() as i32 - ox).min(w as i32 - 1);
            let iz0 = ((inst.cz - rr).floor() as i32 - oz).max(0);
            let iz1 = ((inst.cz + rr).ceil() as i32 - oz).min(h as i32 - 1);
            for iz in iz0..=iz1 {
                let wz = f64::from(oz + iz);
                for ix in ix0..=ix1 {
                    let wx = f64::from(ox + ix);
                    if (wx - inst.cx).powi(2) + (wz - inst.cz).powi(2) <= rr2 {
                        let i = iz as usize * w + ix as usize;
                        calm[i] = 0.0;
                        cave_band[i] = None;
                    }
                }
            }
        }

        // Crop padded buffers down to TILE_SIZE x TILE_SIZE.
        let ts = TILE_SIZE as usize;
        let t_area = ts * ts;
        let mut out_sy = Vec::with_capacity(t_area);
        let mut out_calm = Vec::with_capacity(t_area);
        let mut out_band = Vec::with_capacity(t_area);
        let mut out_cols = Vec::with_capacity(t_area);
        let mut out_kind = Vec::with_capacity(t_area);
        let mut out_in_shore = Vec::with_capacity(t_area);
        let mut out_d_wet = Vec::with_capacity(t_area);
        let pad = TILE_PAD as usize;
        for lz in 0..ts {
            let src_row = (lz + pad) * w + pad;
            out_sy.extend_from_slice(&sy[src_row..src_row + ts]);
            out_calm.extend_from_slice(&calm[src_row..src_row + ts]);
            out_band.extend_from_slice(&cave_band[src_row..src_row + ts]);
            out_kind.extend_from_slice(&kind_buf[src_row..src_row + ts]);
            out_in_shore.extend_from_slice(&in_shore[src_row..src_row + ts]);
            out_d_wet.extend_from_slice(&dist[src_row..src_row + ts]);
            for lx in 0..ts {
                out_cols.push(cols[src_row + lx].unwrap_or_default());
            }
        }

        let special_lakes: Vec<LakeInstance> = m
            .lakes
            .iter()
            .filter(|inst| {
                inst.special
                    && inst.intersects_rect(
                        f64::from(x0),
                        f64::from(z0),
                        f64::from(x0 + TILE_SIZE),
                        f64::from(z0 + TILE_SIZE),
                    )
            })
            .cloned()
            .collect();

        Self {
            x0,
            z0,
            sy: out_sy,
            calm: out_calm,
            cave_band: out_band,
            columns: out_cols,
            lake_kind: out_kind,
            in_shore_dist: out_in_shore,
            d_wet: out_d_wet,
            special_lakes: Arc::new(special_lakes),
        }
    }

    #[inline]
    fn idx(&self, x: i32, z: i32) -> Option<usize> {
        let lx = x - self.x0;
        let lz = z - self.z0;
        if lx < 0 || lz < 0 || lx >= TILE_SIZE || lz >= TILE_SIZE {
            return None;
        }
        Some(lz as usize * TILE_SIZE as usize + lx as usize)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct MacroKey {
    seed: i64,
    mode: u8,
    reg_x: i32,
    reg_z: i32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct TileKey {
    seed: i64,
    mode: u8,
    tx: i32,
    tz: i32,
}

struct LruCache<K, V> {
    map: HashMap<K, Arc<V>>,
    order: VecDeque<K>,
    cap: usize,
}

impl<K: Copy + Eq + std::hash::Hash, V> LruCache<K, V> {
    fn new(cap: usize) -> Self {
        Self {
            map: HashMap::new(),
            order: VecDeque::new(),
            cap,
        }
    }

    fn get(&mut self, key: &K) -> Option<Arc<V>> {
        let val = self.map.get(key).cloned()?;
        if self.order.back() != Some(key) {
            if let Some(pos) = self.order.iter().position(|k| k == key) {
                self.order.remove(pos);
            }
            self.order.push_back(*key);
        }
        Some(val)
    }

    fn insert(&mut self, key: K, val: Arc<V>) -> Arc<V> {
        if let Some(existing) = self.get(&key) {
            return existing;
        }
        if self.map.len() >= self.cap
            && let Some(old) = self.order.pop_front()
        {
            self.map.remove(&old);
        }
        self.order.push_back(key);
        self.map.insert(key, Arc::clone(&val));
        val
    }
}

static MACRO_CACHE: LazyLock<Mutex<LruCache<MacroKey, PFloodMacro>>> =
    LazyLock::new(|| Mutex::new(LruCache::new(MAX_CACHED_MACROS)));
static TILE_CACHE: LazyLock<Mutex<LruCache<TileKey, PFloodTile>>> =
    LazyLock::new(|| Mutex::new(LruCache::new(MAX_CACHED_TILES)));

#[inline]
fn mode_tag(mode: Mode) -> u8 {
    match mode {
        Mode::Gameplay => 0,
        Mode::Scientific => 1,
    }
}

fn get_macro(
    seed: i64,
    mode: Mode,
    generator: &Generator,
    reg_x: i32,
    reg_z: i32,
) -> Arc<PFloodMacro> {
    let key = MacroKey {
        seed,
        mode: mode_tag(mode),
        reg_x,
        reg_z,
    };
    if let Ok(mut cache) = MACRO_CACHE.lock()
        && let Some(found) = cache.get(&key)
    {
        return found;
    }
    let built = Arc::new(PFloodMacro::build(generator, reg_x, reg_z));
    if let Ok(mut cache) = MACRO_CACHE.lock() {
        cache.insert(key, built)
    } else {
        built
    }
}

fn get_tile(
    seed: i64,
    mode: Mode,
    _version: GenVersion,
    generator: &Generator,
    tx: i32,
    tz: i32,
) -> Option<TileHandle> {
    let key = TileKey {
        seed,
        mode: mode_tag(mode),
        tx,
        tz,
    };
    if let Ok(mut cache) = TILE_CACHE.lock()
        && let Some(tile) = cache.get(&key)
    {
        return Some(TileHandle { tile });
    }
    let reg_x = (tx * TILE_SIZE).div_euclid(PF_REGION);
    let reg_z = (tz * TILE_SIZE).div_euclid(PF_REGION);
    let macro_region = get_macro(seed, mode, generator, reg_x, reg_z);
    let built = Arc::new(PFloodTile::build(generator, &macro_region, tx, tz));
    let tile = if let Ok(mut cache) = TILE_CACHE.lock() {
        cache.insert(key, built)
    } else {
        built
    };
    Some(TileHandle { tile })
}

fn get_tile_cached_only(seed: i64, mode: Mode, tx: i32, tz: i32) -> Option<TileHandle> {
    let key = TileKey {
        seed,
        mode: mode_tag(mode),
        tx,
        tz,
    };
    TILE_CACHE
        .lock()
        .ok()
        .and_then(|mut cache| cache.get(&key))
        .map(|tile| TileHandle { tile })
}

fn dry_fallback(generator: &Generator, x: i32, z: i32) -> (f64, f64) {
    let sy = generator
        .dry_surface_at(f64::from(x), f64::from(z))
        .ok()
        .flatten()
        .unwrap_or(63.0);
    (sy, 1.0)
}

#[derive(Clone)]
pub struct TileHandle {
    tile: Arc<PFloodTile>,
}

impl TileHandle {
    #[inline]
    pub fn contains(&self, x: i32, z: i32) -> bool {
        x >= self.tile.x0
            && x < self.tile.x0 + TILE_SIZE
            && z >= self.tile.z0
            && z < self.tile.z0 + TILE_SIZE
    }

    #[inline]
    pub fn terrain_fields(&self, x: i32, z: i32) -> (f64, f64) {
        match self.tile.idx(x, z) {
            Some(i) => (f64::from(self.tile.sy[i]), f64::from(self.tile.calm[i])),
            None => (63.0, 1.0),
        }
    }

    #[inline]
    pub fn water_column(&self, x: i32, z: i32) -> WaterColumn {
        self.tile
            .idx(x, z)
            .map(|i| self.tile.columns[i])
            .unwrap_or_default()
    }

    #[inline]
    pub fn cave_band(&self, x: i32, z: i32) -> Option<(i32, i32)> {
        self.tile.idx(x, z).and_then(|i| self.tile.cave_band[i])
    }

    #[inline]
    pub fn lake_kind(&self, x: i32, z: i32) -> Option<LakeKind14> {
        self.tile
            .idx(x, z)
            .and_then(|i| LakeKind14::from_u8(self.tile.lake_kind[i]))
    }

    #[inline]
    pub fn in_shore_dist(&self, x: i32, z: i32) -> u8 {
        self.tile
            .idx(x, z)
            .map(|i| self.tile.in_shore_dist[i])
            .unwrap_or(0)
    }

    #[inline]
    pub fn special_lakes(&self) -> &[LakeInstance] {
        &self.tile.special_lakes
    }

    pub fn biome_override(&self, generator: &Generator, x: i32, z: i32) -> Option<BiomeHint> {
        let i = self.tile.idx(x, z)?;
        let column = self.tile.columns[i];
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
        let d_wet = self.tile.d_wet[i];
        let dist_b = f32::from(d_wet);
        let on_estuary_water =
            wet && column.kind == SurfaceKind::River && column.level <= SEA_LEVEL_I32;
        let need_estuary = on_estuary_water;
        let need_gallery = d_wet != u16::MAX && dist_b < GALLERY_BAND_BLOCKS;
        if need_estuary || need_gallery {
            let (t_c, ratio) = generator
                .climate_sample(f64::from(x), f64::from(z))
                .map(|c| (c.temperature.t_c, c.precip.ratio))
                .unwrap_or((10.0, 1.0));
            if need_estuary && t_c >= 20.0 && ratio < 1.4 {
                hint.is_tropical_estuary = true;
            }
            if need_gallery && t_c >= 10.0 && ratio >= 1.3 {
                let t = ((dist_b - GALLERY_FULL_BLOCKS)
                    / (GALLERY_BAND_BLOCKS - GALLERY_FULL_BLOCKS))
                    .clamp(0.0, 1.0);
                hint.gallery_strength = 1.0 - t * t * (3.0 - 2.0 * t);
            }
        }
        if hint.is_fresh_water
            || hint.is_swamp
            || hint.is_salt_or_dry
            || hint.gallery_strength > 0.0
            || hint.is_tropical_estuary
        {
            Some(hint)
        } else {
            None
        }
    }
}

pub fn tile_for_block(
    seed: i64,
    mode: Mode,
    version: GenVersion,
    generator: &Generator,
    x: i32,
    z: i32,
) -> Option<TileHandle> {
    let tx = x.div_euclid(TILE_SIZE);
    let tz = z.div_euclid(TILE_SIZE);
    get_tile(seed, mode, version, generator, tx, tz)
}

pub fn terrain_fields(
    seed: i64,
    mode: Mode,
    version: GenVersion,
    generator: &Generator,
    x: i32,
    z: i32,
) -> (f64, f64) {
    match tile_for_block(seed, mode, version, generator, x, z) {
        Some(tile) => tile.terrain_fields(x, z),
        None => dry_fallback(generator, x, z),
    }
}

pub fn terrain_fields_cached_only(
    seed: i64,
    mode: Mode,
    _version: GenVersion,
    generator: &Generator,
    x: i32,
    z: i32,
) -> (f64, f64) {
    let tx = x.div_euclid(TILE_SIZE);
    let tz = z.div_euclid(TILE_SIZE);
    match get_tile_cached_only(seed, mode, tx, tz) {
        Some(tile) => tile.terrain_fields(x, z),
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
    tile_for_block(seed, mode, version, generator, x, z).and_then(|tile| tile.cave_band(x, z))
}

pub fn cave_band_cached_only(
    seed: i64,
    mode: Mode,
    _version: GenVersion,
    x: i32,
    z: i32,
) -> Option<(i32, i32)> {
    let tx = x.div_euclid(TILE_SIZE);
    let tz = z.div_euclid(TILE_SIZE);
    get_tile_cached_only(seed, mode, tx, tz).and_then(|tile| tile.cave_band(x, z))
}

pub fn biome_override(
    seed: i64,
    mode: Mode,
    version: GenVersion,
    generator: &Generator,
    x: i32,
    z: i32,
    cached_only: bool,
) -> Option<BiomeHint> {
    if !PFLOOD_ACTIVE || !version.is_w2() {
        return None;
    }
    let tx = x.div_euclid(TILE_SIZE);
    let tz = z.div_euclid(TILE_SIZE);
    let tile = if cached_only {
        get_tile_cached_only(seed, mode, tx, tz)?
    } else {
        get_tile(seed, mode, version, generator, tx, tz)?
    };
    tile.biome_override(generator, x, z)
}

pub fn water_column_cell(
    seed: i64,
    mode: Mode,
    version: GenVersion,
    generator: &Generator,
    x: i32,
    z: i32,
) -> WaterColumn {
    tile_for_block(seed, mode, version, generator, x, z)
        .map(|tile| tile.water_column(x, z))
        .unwrap_or_default()
}

pub fn active_water_column(
    seed: i64,
    mode: Mode,
    version: GenVersion,
    generator: &Generator,
    x: i32,
    z: i32,
) -> WaterColumn {
    if PFLOOD_ACTIVE && version.is_w2() {
        water_column_cell(seed, mode, version, generator, x, z)
    } else {
        crate::ab_water::active_water_column(seed, mode, version, generator, x, z)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pflood_tile_generates_rivers_and_lakes() {
        let seed = 42_i64;
        let mode = Mode::Gameplay;
        let version = GenVersion::V1DevW2;
        let generator = Generator::new(seed, mode, version).expect("generator");
        let tile = get_tile(seed, mode, version, &generator, 0, 0).expect("tile (0,0)");
        for &v in &tile.tile.sy {
            assert!(v.is_finite(), "non-finite sy");
        }
        for &v in &tile.tile.calm {
            assert!(v.is_finite() && (0.0..=1.0).contains(&v), "bad calm {v}");
        }
        let mut rivers = 0_usize;
        let mut lakes = 0_usize;
        let mut bands = 0_usize;
        // Scan tiles inside macro region (0, 0) until we see both rivers and lakes.
        for tz in 0..8 {
            for tx in 0..8 {
                let t = get_tile(seed, mode, version, &generator, tx, tz).expect("tile");
                for &v in &t.tile.sy {
                    assert!(v.is_finite(), "non-finite sy");
                }
                for &v in &t.tile.calm {
                    assert!(v.is_finite() && (0.0..=1.0).contains(&v), "bad calm {v}");
                }
                for (i, c) in t.tile.columns.iter().enumerate() {
                    if c.level != WaterColumn::NONE {
                        match c.kind {
                            SurfaceKind::River => rivers += 1,
                            SurfaceKind::Lake => lakes += 1,
                            _ => {}
                        }
                    }
                    if let Some((lo, hi)) = t.tile.cave_band[i] {
                        assert!(lo <= hi, "inverted cave_band");
                        bands += 1;
                    }
                }
                if rivers > 0 && lakes > 0 && bands > 0 {
                    return;
                }
            }
        }
        assert!(rivers > 0, "expected rivers in macro region (0,0)");
        assert!(lakes > 0, "expected lakes in macro region (0,0)");
        assert!(
            bands > 0,
            "expected cave_band entries in macro region (0,0)"
        );
    }

    #[test]
    fn pflood_adjacent_tiles_seamless() {
        let seed = 42_i64;
        let mode = Mode::Gameplay;
        let version = GenVersion::V1DevW2;
        let generator = Generator::new(seed, mode, version).expect("generator");
        let t0 = get_tile(seed, mode, version, &generator, 0, 0).expect("tile (0,0)");
        let t1 = get_tile(seed, mode, version, &generator, 1, 0).expect("tile (1,0)");
        for z in 0..TILE_SIZE {
            let (sy0, c0) = t0.terrain_fields(255, z);
            let (sy1, c1) = t1.terrain_fields(256, z);
            assert!((sy0 - sy1).abs() < 6.0, "sy jump at z={z}: {sy0} vs {sy1}");
            assert!((c0 - c1).abs() <= 0.25, "calm jump at z={z}: {c0} vs {c1}");
            let w0 = t0.water_column(255, z);
            let w1 = t1.water_column(256, z);
            if w0.level != WaterColumn::NONE && w1.level != WaterColumn::NONE {
                assert!(
                    (w0.level - w1.level).abs() <= 2,
                    "water level jump at z={z}: {} vs {}",
                    w0.level,
                    w1.level
                );
            }
        }
    }
}
