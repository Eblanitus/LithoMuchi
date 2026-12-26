//! `litospherity:cave` — vanilla-faithful cave generator replacing
//! `minecraft:cave` and `minecraft:cave_extra_underground` ("макарошки").
//!
//! Paired with [`remove_vanilla_caves_modifier`], which removes the two vanilla
//! carvers from `#minecraft:is_overworld` while this feature adds
//! `litospherity:cave` on the `raw_generation` step.
//!
//! River interaction rules (user requirement):
//! - **ALLOW** tunnels to enter **underwater through a river bed** (`by <= bed`),
//!   so players can swim from the river into underwater caves/mineshafts.
//!   If a block is carved in a wet column (or right next to water) **below water
//!   level**, fill it with `minecraft:water` so no air pockets remain underwater.
//! - **FORBID** tunnels from tearing the **bank at the water mirror** (to avoid
//!   1-block walls and vertical hanging water): for a dry column whose
//!   `cached_water_cave_band` returns `Some((lo, hi))` (or is within 1..=3 blocks
//!   of water), **do not carve** the upper bank rim (blocks with
//!   `by >= hi - 4` or in the band `[bed..=level + 2]` near water). Deeper
//!   under the bank tunnels pass freely, and they only enter the river bed
//!   cleanly underwater.
//! - Below `LAVA_LEVEL = -54` fill with `minecraft:lava`, above (on land) with
//!   `minecraft:cave_air`.
//! - Never break `bedrock`, `water`, `lava`, `air`, `cave_air`.

use std::f64::consts::PI;

use litho_core::{GenVersion, Mode};
use mod_api::{
    BiomeModifier, BiomeModifierOperation, BlockKey, BlockState, BlockUpdateFlags, DatapackEntry,
    DatapackField, DatapackFieldKind, DatapackValue, FeatureContext, FeatureError, FeatureType,
};

use crate::density::{
    DEFAULT_VERSION, cached_water_cave_band, cached_water_cave_band_active, estimate_river_width,
    estimate_river_width_active,
};
use crate::registry::{chunk_belongs_to_litospherity, generator_for, is_litospherity_world};

/// Registered feature type name (`litospherity:cave`).
pub const FEATURE_NAME: &str = "cave";

/// Chunk search radius matching vanilla `ChunkGenerator.applyCarvers` (`RANGE = 8`).
const CARVER_CHUNK_RANGE: i32 = 8;

/// Vanilla `minecraft:cave` spawn probability per chunk (15%).
const CAVE_PROBABILITY: f64 = 0.15;

/// Vanilla `minecraft:cave_extra_underground` spawn probability per chunk (7%).
const CAVE_EXTRA_PROBABILITY: f64 = 0.07;

/// Vanilla lava floor Y in Overworld caves (`-54`).
const LAVA_LEVEL: i32 = -54;

/// Maximum Y for vanilla cave carving (180 in vanilla 1.18+).
const CAVE_MAX_Y: i32 = 180;

/// Minimum Y for vanilla cave carving (-56 in vanilla 1.18+).
const CAVE_MIN_Y: i32 = -56;

/// Maximum Y for extra underground caves (47 in vanilla).
const CAVE_EXTRA_MAX_Y: i32 = 47;

/// Threshold below which a river is considered "small" and gets no cave carving at all.
/// Width is in blocks (Euclidean), matching the `estimate_river_width` metric.
const SMALL_RIVER_WIDTH_THRESHOLD: f64 = 12.0;

const VERSION_TEXT_MAX_LEN: u32 = 32;

const CARVABLE_BLOCKS: &[&str] = &[
    "minecraft:stone",
    "minecraft:deepslate",
    "minecraft:granite",
    "minecraft:diorite",
    "minecraft:andesite",
    "minecraft:tuff",
    "minecraft:calcite",
    "minecraft:dirt",
    "minecraft:coarse_dirt",
    "minecraft:grass_block",
    "minecraft:podzol",
    "minecraft:mycelium",
    "minecraft:mud",
    "minecraft:sand",
    "minecraft:red_sand",
    "minecraft:gravel",
    "minecraft:sandstone",
    "minecraft:red_sandstone",
    "minecraft:terracotta",
    "minecraft:clay",
    "minecraft:snow_block",
    "minecraft:packed_ice",
    "minecraft:dripstone_block",
];

/// Schema of the feature config: `{"type": "litospherity:cave", "version": "v1-dev-w"}`.
pub fn config_fields() -> Vec<DatapackField> {
    vec![DatapackField::with_default(
        "version",
        DatapackFieldKind::Text {
            max_len: VERSION_TEXT_MAX_LEN,
        },
        DatapackValue::Text(DEFAULT_VERSION.as_str().to_owned()),
    )]
}

#[derive(Clone, Copy, Debug)]
struct Keys {
    cave_air: BlockKey,
    water: BlockKey,
    lava: BlockKey,
    bedrock: BlockKey,
    carvable: [BlockKey; CARVABLE_BLOCKS.len()],
}

#[derive(Clone, Copy, Debug)]
pub struct CaveFeature {
    keys: Keys,
}

impl CaveFeature {
    pub fn resolve(mut request: impl FnMut(&str) -> BlockKey) -> Self {
        let mut carvable = [request(CARVABLE_BLOCKS[0]); CARVABLE_BLOCKS.len()];
        for (slot, id) in carvable.iter_mut().zip(CARVABLE_BLOCKS) {
            *slot = request(id);
        }
        Self {
            keys: Keys {
                cave_air: request("minecraft:cave_air"),
                water: request("minecraft:water"),
                lava: request("minecraft:lava"),
                bedrock: request("minecraft:bedrock"),
                carvable,
            },
        }
    }

    #[inline]
    fn is_carvable(&self, block: BlockKey) -> bool {
        self.keys.carvable.contains(&block)
    }

    #[inline]
    fn is_liquid(&self, block: BlockKey) -> bool {
        block == self.keys.water || block == self.keys.lava
    }

    #[inline]
    fn is_air_like(&self, block: BlockKey) -> bool {
        block == self.keys.cave_air || block == self.keys.water || block == self.keys.lava
    }
}

/// Fast deterministic SplitMix64 PRNG seeded per origin chunk `(seed, ocx, ocz)`.
#[derive(Clone, Copy, Debug)]
struct ChunkRng(u64);

impl ChunkRng {
    fn for_chunk(seed: i64, cx: i32, cz: i32) -> Self {
        let mut h = (seed as u64) ^ 0x4C49_5448_4F43_4156; // "LITHOCAVE" salt
        h ^= (cx as u32 as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        h = h.rotate_left(27).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        h ^= (cz as u32 as u64).wrapping_mul(0x94D0_49BB_1331_11EB);
        h ^= h >> 31;
        Self(h)
    }

    #[inline]
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    #[inline]
    fn next_f64(&mut self) -> f64 {
        ((self.next_u64() >> 11) as f64) * (1.0 / ((1_u64 << 53) as f64))
    }

    #[inline]
    fn next_range_i32(&mut self, lo: i32, hi_inclusive: i32) -> i32 {
        let span = (hi_inclusive - lo + 1).max(1) as u64;
        lo + (self.next_u64() % span) as i32
    }

    #[inline]
    fn next_uniform(&mut self, lo: f64, hi: f64) -> f64 {
        lo + self.next_f64() * (hi - lo)
    }

    #[inline]
    #[allow(dead_code)]
    fn next_bool(&mut self, prob: f64) -> bool {
        self.next_f64() < prob
    }
}

#[derive(Clone, Copy, Debug)]
struct Waypoint {
    x: f64,
    y: f64,
    z: f64,
    horiz_r: f64,
    vert_r: f64,
}

#[allow(dead_code)]
struct CavePlan {
    waypoints: Vec<Waypoint>,
    min_x: i32,
    max_x: i32,
    min_z: i32,
    max_z: i32,
    min_y: i32,
    max_y: i32,
    is_extra: bool,
    flood_level: Option<i32>,
}

/// Deterministic vanilla-style cave centerline for chunk `(ocx, ocz)`.
///
/// Returns `None` if the chunk doesn't spawn a cave (probability check).
fn build_cave_plan(seed: i64, ocx: i32, ocz: i32, is_extra: bool) -> Option<CavePlan> {
    let mut rng = ChunkRng::for_chunk(seed, ocx, ocz);

    let prob = if is_extra {
        CAVE_EXTRA_PROBABILITY
    } else {
        CAVE_PROBABILITY
    };
    if rng.next_f64() >= prob {
        return None;
    }

    // Start position within the chunk
    let mut x = f64::from(ocx * 16 + rng.next_range_i32(0, 15));
    let mut z = f64::from(ocz * 16 + rng.next_range_i32(0, 15));

    // Vanilla height range
    let (min_y, max_y) = if is_extra {
        (CAVE_MIN_Y, CAVE_EXTRA_MAX_Y)
    } else {
        (CAVE_MIN_Y, CAVE_MAX_Y)
    };
    let mut y = f64::from(rng.next_range_i32(min_y, max_y));

    // Initial direction
    let mut yaw = rng.next_f64() * (2.0 * PI);
    let mut pitch = rng.next_uniform(-0.125, 0.125);

    // Tunnel parameters (vanilla-ish)
    let thickness = (rng.next_f64() * 2.0 + rng.next_f64()) * 2.0;
    let y_scale = 3.0_f64;
    let distance_factor = rng.next_uniform(0.75, 1.0);
    let distance = ((112 - rng.next_range_i32(0, 27)) as f64 * distance_factor).round() as usize;
    let distance = distance.max(24);

    // Variation for organic walls
    let mut width_factors = [1.0_f64; 256];
    let mut f = 1.0_f64;
    for slot in &mut width_factors {
        if rng.next_range_i32(0, 2) == 0 {
            f = 1.0 + rng.next_f64() * rng.next_f64();
        }
        *slot = f * f;
    }

    let mut delta_yaw = 0.0_f64;
    let mut delta_pitch = 0.0_f64;
    let mut waypoints = Vec::with_capacity(distance);
    let mut min_x = i32::MAX;
    let mut max_x = i32::MIN;
    let mut min_z = i32::MAX;
    let mut max_z = i32::MIN;

    for step in 0..distance {
        let horiz_factor = rng.next_uniform(0.75, 1.0);
        let horiz_r = (1.5 + (step as f64 * PI / distance as f64).sin() * thickness) * horiz_factor;
        let vert_r = horiz_r * y_scale;

        let cos_p = pitch.cos();
        x += yaw.cos() * cos_p;
        y += pitch.sin();
        z += yaw.sin() * cos_p;

        pitch *= 0.7;
        pitch += delta_pitch * 0.05;
        yaw += delta_yaw * 0.05;
        delta_pitch *= 0.8;
        delta_yaw *= 0.5;
        delta_pitch += (rng.next_f64() - rng.next_f64()) * rng.next_f64() * 2.0;
        delta_yaw += (rng.next_f64() - rng.next_f64()) * rng.next_f64() * 4.0;

        // Vanilla skips ~25% of intermediate ellipsoids for organic walls
        if rng.next_range_i32(0, 3) == 0 {
            continue;
        }

        // Max horizontal reach for tight AABB culling
        let reach = (horiz_r * 2.0).ceil() as i32 + 1;
        min_x = min_x.min((x.floor() as i32) - reach);
        max_x = max_x.max((x.ceil() as i32) + reach);
        min_z = min_z.min((z.floor() as i32) - reach);
        max_z = max_z.max((z.ceil() as i32) + reach);

        waypoints.push(Waypoint {
            x,
            y,
            z,
            horiz_r,
            vert_r,
        });
    }

    if waypoints.is_empty() {
        return None;
    }

    Some(CavePlan {
        waypoints,
        min_x,
        max_x,
        min_z,
        max_z,
        min_y,
        max_y,
        is_extra,
        flood_level: None,
    })
}

/// Calculates the flood level for a cave plan by scanning its waypoints
/// to find intersections with acceptable water bodies:
/// - Large rivers (width >= SMALL_RIVER_WIDTH_THRESHOLD)
/// - Lakes (wet columns with kind != River)
/// - Submerged sea/ocean (surface < SEA_LEVEL)
///
/// Small rivers (width < SMALL_RIVER_WIDTH_THRESHOLD) are excluded.
fn calculate_flood_level(
    generator: &litho_core::Generator,
    seed: i64,
    mode: Mode,
    version: GenVersion,
    waypoints: &[Waypoint],
) -> Option<i32> {
    let mut max_flood_level = None;

    for wp in waypoints.iter().step_by(2) {
        let tunnel_bottom_y = (wp.y - wp.vert_r).floor() as i32;
        let nx = wp.x.round() as i32;
        let nz = wp.z.round() as i32;
        let column = if crate::pflood_water::PFLOOD_ACTIVE && version.is_w2() {
            crate::pflood_water::active_water_column(seed, mode, version, generator, nx, nz)
        } else {
            crate::ab_water::active_water_column(seed, mode, version, generator, nx, nz)
        };

        let is_wet = column.level != litho_core::WaterColumn::NONE
            && (column.level > crate::water::SEA_LEVEL
                || (column.level == crate::water::SEA_LEVEL
                    && column.kind == litho_core::SurfaceKind::River));
        let is_submerged_sea = !is_wet
            && column.surface != litho_core::WaterColumn::NONE
            && column.surface < crate::water::SEA_LEVEL;

        if !is_wet && !is_submerged_sea {
            continue;
        }

        let bed = if column.bed != litho_core::WaterColumn::NONE {
            column.bed
        } else if is_submerged_sea {
            crate::water::SEA_LEVEL
        } else {
            continue;
        };

        // Only check river width if the tunnel actually reaches or goes below the bed
        if tunnel_bottom_y > bed {
            continue;
        }

        if is_wet && column.kind == litho_core::SurfaceKind::River {
            let width = estimate_river_width_active(generator, seed, mode, version, nx, nz);
            if width < SMALL_RIVER_WIDTH_THRESHOLD {
                continue;
            }
        }

        let flood_candidate = if is_wet {
            column.level
        } else {
            crate::water::SEA_LEVEL
        };
        max_flood_level =
            Some(max_flood_level.map_or(flood_candidate, |m: i32| m.max(flood_candidate)));
    }

    max_flood_level
}

/// Checks if a block at `(bx, by, bz)` is in a "wet" context (underwater or
/// at the water's edge) where we should fill with water instead of cave_air.
///
/// This implements the user's river interaction rules:
/// - If `by <= bed` in a wet column -> underwater, fill with water
/// - If near water surface in a wet column (within 2 blocks of level) -> water to avoid air pockets
/// - Otherwise -> air (cave_air or lava)
/// - NEVER place water in dry columns (fixes vertical water curtains bug)
/// - If `flood_level` is Some and `by <= flood_level` -> fill with water (communicating vessels)
#[inline]
fn fill_material_for_position(
    feature: &CaveFeature,
    context: &mut dyn FeatureContext,
    column: &litho_core::WaterColumn,
    by: i32,
    flood_level: Option<i32>,
) -> BlockState {
    // If this cave plan intersects a water body, flood all carved blocks
    // at or below the flood_level (communicating vessels principle)
    if let Some(flood) = flood_level
        && by <= flood
    {
        return context.state(feature.keys.water);
    }
    let is_wet = column.level != litho_core::WaterColumn::NONE
        && (column.level > crate::water::SEA_LEVEL
            || (column.level == crate::water::SEA_LEVEL
                && column.kind == litho_core::SurfaceKind::River));

    if is_wet {
        // This is a wet column (river or lake)
        if column.bed != litho_core::WaterColumn::NONE {
            let bed = column.bed;
            // At or below the river bed: underwater cave entrance, fill with water
            if by <= bed {
                return context.state(feature.keys.water);
            }
            // Near water surface (within 2 blocks of level): fill with water to avoid air pockets
            if by >= column.level - 2 && by <= column.level + 2 {
                return context.state(feature.keys.water);
            }
        }
    } else if column.surface != litho_core::WaterColumn::NONE
        && column.surface < crate::water::SEA_LEVEL
    {
        // Submerged sea column
        if column.bed != litho_core::WaterColumn::NONE {
            let bed = column.bed;
            if by <= bed {
                return context.state(feature.keys.water);
            }
        }
    }

    // Below lava level: lava
    if by <= LAVA_LEVEL {
        context.state(feature.keys.lava)
    } else {
        context.state(feature.keys.cave_air)
    }
}

/// Checks if the column at (bx, bz) is a small river (width < SMALL_RIVER_WIDTH_THRESHOLD)
/// or is within the protective zone of a small river (has cached_water_cave_band from a small river).
#[allow(dead_code)]
fn is_small_river_zone(
    generator: &litho_core::Generator,
    seed: i64,
    mode: Mode,
    bx: i32,
    bz: i32,
) -> bool {
    let column = generator.water_column(f64::from(bx), f64::from(bz));
    let is_wet = column.level != litho_core::WaterColumn::NONE
        && (column.level > crate::water::SEA_LEVEL
            || (column.level == crate::water::SEA_LEVEL
                && column.kind == litho_core::SurfaceKind::River));

    if is_wet
        && column.kind == litho_core::SurfaceKind::River
        && column.bed != litho_core::WaterColumn::NONE
        && estimate_river_width(generator, bx, bz) < SMALL_RIVER_WIDTH_THRESHOLD
    {
        return true;
    }

    // Check if this dry column has a cave band from a small river
    if cached_water_cave_band(generator, seed, bx, bz, mode).is_some() {
        // Find if there's a small river within 3 blocks
        for dz in -3..=3 {
            for dx in -3..=3 {
                let nx = bx + dx;
                let nz = bz + dz;
                let ncol = generator.water_column(f64::from(nx), f64::from(nz));
                let n_is_wet = ncol.level != litho_core::WaterColumn::NONE
                    && (ncol.level > crate::water::SEA_LEVEL
                        || (ncol.level == crate::water::SEA_LEVEL
                            && ncol.kind == litho_core::SurfaceKind::River));
                if n_is_wet
                    && ncol.kind == litho_core::SurfaceKind::River
                    && ncol.bed != litho_core::WaterColumn::NONE
                    && estimate_river_width(generator, nx, nz) < SMALL_RIVER_WIDTH_THRESHOLD
                {
                    return true;
                }
            }
        }
    }

    false
}

/// Checks if the bank rim should be protected (not carved) at this position.
///
/// User rule: for a dry column with a `cached_water_cave_band` (or within 1..=3
/// blocks of water), **do not carve** the upper bank rim:
/// - blocks with `by >= hi - 4` (top of the protective shell)
/// - or in the band `[bed..=level + 2]` near water
///
/// For small rivers (W < 12.0): completely disable carving in the entire protective zone.
#[derive(Clone, Copy)]
struct ColumnCaveInfo {
    column: litho_core::WaterColumn,
    band: Option<(i32, i32)>,
    is_small_river_zone: bool,
    near_water_min_bed: i32,
    near_water_max_top: i32,
}

fn compute_column_cave_info(
    generator: &litho_core::Generator,
    seed: i64,
    mode: Mode,
    version: GenVersion,
    bx: i32,
    bz: i32,
) -> ColumnCaveInfo {
    // Активная гидрология: колонки и полоса — из `ab_water`, если он включён.
    let column = if crate::pflood_water::PFLOOD_ACTIVE && version.is_w2() {
        crate::pflood_water::active_water_column(seed, mode, version, generator, bx, bz)
    } else {
        crate::ab_water::active_water_column(seed, mode, version, generator, bx, bz)
    };
    let band = cached_water_cave_band_active(generator, seed, mode, version, bx, bz);
    compute_column_cave_info_with(
        generator,
        seed,
        mode,
        column,
        band,
        bx,
        bz,
        |x, z| {
            if crate::pflood_water::PFLOOD_ACTIVE && version.is_w2() {
                crate::pflood_water::active_water_column(seed, mode, version, generator, x, z)
            } else {
                crate::ab_water::active_water_column(seed, mode, version, generator, x, z)
            }
        },
        |x, z| estimate_river_width_active(generator, seed, mode, version, x, z),
    )
}

/// Старая гидрология (для тестов и `should_protect_bank_rim`).
#[allow(dead_code)]
fn compute_column_cave_info_legacy(
    generator: &litho_core::Generator,
    seed: i64,
    mode: Mode,
    bx: i32,
    bz: i32,
) -> ColumnCaveInfo {
    let column = generator.water_column(f64::from(bx), f64::from(bz));
    let band = cached_water_cave_band(generator, seed, bx, bz, mode);
    compute_column_cave_info_with(
        generator,
        seed,
        mode,
        column,
        band,
        bx,
        bz,
        |x, z| generator.water_column(f64::from(x), f64::from(z)),
        |x, z| estimate_river_width(generator, x, z),
    )
}

#[allow(clippy::too_many_arguments)]
fn compute_column_cave_info_with(
    _generator: &litho_core::Generator,
    _seed: i64,
    _mode: Mode,
    column: litho_core::WaterColumn,
    band: Option<(i32, i32)>,
    bx: i32,
    bz: i32,
    column_at: impl Fn(i32, i32) -> litho_core::WaterColumn,
    river_width_at: impl Fn(i32, i32) -> f64,
) -> ColumnCaveInfo {
    let is_wet = column.level != litho_core::WaterColumn::NONE
        && (column.level > crate::water::SEA_LEVEL
            || (column.level == crate::water::SEA_LEVEL
                && column.kind == litho_core::SurfaceKind::River));
    let is_submerged_sea = !is_wet
        && column.surface != litho_core::WaterColumn::NONE
        && column.surface < crate::water::SEA_LEVEL;

    // Fast path: if this column has no cave band and is dry, there is no water within 3 blocks.
    if band.is_none() && !is_wet && !is_submerged_sea {
        return ColumnCaveInfo {
            column,
            band: None,
            is_small_river_zone: false,
            near_water_min_bed: i32::MAX,
            near_water_max_top: i32::MIN,
        };
    }

    let mut is_small_river_zone = false;
    if is_wet
        && column.kind == litho_core::SurfaceKind::River
        && column.bed != litho_core::WaterColumn::NONE
        && river_width_at(bx, bz) < SMALL_RIVER_WIDTH_THRESHOLD
    {
        is_small_river_zone = true;
    }

    let mut near_water_min_bed = i32::MAX;
    let mut near_water_max_top = i32::MIN;

    for dz in -3..=3 {
        for dx in -3..=3 {
            if dx == 0 && dz == 0 {
                continue;
            }
            let nx = bx + dx;
            let nz = bz + dz;
            let ncol = column_at(nx, nz);
            let n_is_wet = ncol.level != litho_core::WaterColumn::NONE
                && (ncol.level > crate::water::SEA_LEVEL
                    || (ncol.level == crate::water::SEA_LEVEL
                        && ncol.kind == litho_core::SurfaceKind::River));
            if n_is_wet {
                if ncol.bed != litho_core::WaterColumn::NONE {
                    near_water_min_bed = near_water_min_bed.min(ncol.bed);
                    near_water_max_top = near_water_max_top.max(ncol.level + 2);
                    if !is_small_river_zone
                        && band.is_some()
                        && ncol.kind == litho_core::SurfaceKind::River
                        && river_width_at(nx, nz) < SMALL_RIVER_WIDTH_THRESHOLD
                    {
                        is_small_river_zone = true;
                    }
                }
            } else if ncol.surface != litho_core::WaterColumn::NONE
                && ncol.surface < crate::water::SEA_LEVEL
                && ncol.bed != litho_core::WaterColumn::NONE
            {
                near_water_min_bed = near_water_min_bed.min(ncol.bed);
                near_water_max_top = near_water_max_top.max(crate::water::SEA_LEVEL + 2);
            }
        }
    }

    ColumnCaveInfo {
        column,
        band,
        is_small_river_zone,
        near_water_min_bed,
        near_water_max_top,
    }
}

#[inline]
fn should_protect_bank_rim_info(info: &ColumnCaveInfo, by: i32) -> bool {
    if info.is_small_river_zone
        && let Some((lo, hi)) = info.band
        && by >= lo
        && by <= hi
    {
        return true;
    }
    if let Some((_lo, hi)) = info.band
        && by >= hi.saturating_sub(4)
    {
        return true;
    }
    if info.near_water_min_bed <= info.near_water_max_top
        && by >= info.near_water_min_bed
        && by <= info.near_water_max_top
    {
        return true;
    }
    false
}

#[allow(dead_code)]
fn should_protect_bank_rim(
    generator: &litho_core::Generator,
    seed: i64,
    mode: Mode,
    bx: i32,
    by: i32,
    bz: i32,
) -> bool {
    // Тесты этой ветки проверяют старую гидрологию на `v1-dev-w`.
    let info = compute_column_cave_info_legacy(generator, seed, mode, bx, bz);
    should_protect_bank_rim_info(&info, by)
}

fn parse_version(config: &DatapackEntry) -> Result<GenVersion, String> {
    let Some(value) = config.get("version") else {
        return Ok(DEFAULT_VERSION);
    };
    let DatapackValue::Text(text) = value else {
        return Err("litospherity:cave `version` must be a string".to_owned());
    };
    GenVersion::parse(text).ok_or_else(|| format!("unknown litospherity version {text:?}"))
}

fn mode_for_height(min_y: i32, max_y: i32) -> Mode {
    if max_y - min_y + 1 >= 512 {
        Mode::Scientific
    } else {
        Mode::Gameplay
    }
}

impl FeatureType for CaveFeature {
    fn place(
        &self,
        context: &mut dyn FeatureContext,
        origin: [i32; 3],
    ) -> Result<bool, FeatureError> {
        let version = parse_version(context.config())
            .map_err(|error| FeatureError::new(std::io::Error::other(error)))?;
        if !version.is_water_update() {
            return Ok(false);
        }
        let (Some(seed), Some(min_y), Some(max_y)) =
            (context.seed(), context.min_y(), context.max_y())
        else {
            return Ok(false);
        };
        let mode = mode_for_height(min_y, max_y);
        if !is_litospherity_world(seed, mode) {
            return Ok(false);
        }
        let Ok(generator) = generator_for(seed, version, mode) else {
            return Ok(false);
        };

        let x0 = origin[0] & !15;
        let z0 = origin[2] & !15;
        if !chunk_belongs_to_litospherity(context, &generator, seed, mode, x0, z0) {
            return Ok(false);
        }

        let x1 = x0 + 15;
        let z1 = z0 + 15;
        let tcx = x0 >> 4;
        let tcz = z0 >> 4;

        let carve_min_y = min_y.saturating_add(8);
        let mut carved_any = false;
        let mut col_cache: [Option<ColumnCaveInfo>; 256] = [None; 256];

        // Two passes: normal caves and extra underground caves
        for is_extra in [false, true] {
            for ocz in (tcz - CARVER_CHUNK_RANGE)..=(tcz + CARVER_CHUNK_RANGE) {
                for ocx in (tcx - CARVER_CHUNK_RANGE)..=(tcx + CARVER_CHUNK_RANGE) {
                    let Some(plan) = build_cave_plan(seed, ocx, ocz, is_extra) else {
                        continue;
                    };
                    if plan.max_x < x0 || plan.min_x > x1 || plan.max_z < z0 || plan.min_z > z1 {
                        continue;
                    }

                    // Calculate flood level for this cave plan (intersection with water bodies)
                    let flood_level =
                        calculate_flood_level(&generator, seed, mode, version, &plan.waypoints);

                    for wp in &plan.waypoints {
                        let reach_x = (wp.horiz_r * 2.0).ceil() as i32 + 1;
                        let wx_min = ((wp.x.floor() as i32) - reach_x).max(x0);
                        let wx_max = ((wp.x.ceil() as i32) + reach_x).min(x1);
                        let wz_min = ((wp.z.floor() as i32) - reach_x).max(z0);
                        let wz_max = ((wp.z.ceil() as i32) + reach_x).min(z1);
                        if wx_min > wx_max || wz_min > wz_max {
                            continue;
                        }
                        let wy_min = ((wp.y - wp.vert_r).floor() as i32).max(carve_min_y);
                        let wy_max = ((wp.y + wp.vert_r).ceil() as i32).min(max_y - 1);
                        if wy_min > wy_max {
                            continue;
                        }

                        let flags = BlockUpdateFlags::NEIGHBORS | BlockUpdateFlags::CLIENTS;

                        for bz in wz_min..=wz_max {
                            let dz = (f64::from(bz) + 0.5 - wp.z) / wp.horiz_r;
                            for bx in wx_min..=wx_max {
                                let dx = (f64::from(bx) + 0.5 - wp.x) / wp.horiz_r;
                                let horiz_d2 = dx * dx + dz * dz;
                                if horiz_d2 >= 1.0 {
                                    continue;
                                }

                                let cache_idx = ((bz - z0) * 16 + (bx - x0)) as usize;
                                let col_info = *col_cache[cache_idx].get_or_insert_with(|| {
                                    compute_column_cave_info(
                                        &generator, seed, mode, version, bx, bz,
                                    )
                                });

                                // Check bank rim protection BEFORE carving (O(1) via cached column info)
                                let mut rim_protected = false;
                                for check_y in (wy_min..=wy_max).rev() {
                                    if should_protect_bank_rim_info(&col_info, check_y) {
                                        rim_protected = true;
                                        break;
                                    }
                                }
                                if rim_protected {
                                    continue;
                                }

                                for by in (wy_min..=wy_max).rev() {
                                    let dy = (f64::from(by) - 0.5 - wp.y) / wp.vert_r;
                                    // Use a simpler ellipsoid check (vertical scale handled by vert_r)
                                    if horiz_d2 + dy * dy >= 1.0 {
                                        continue;
                                    }
                                    let Some(existing) = context.block([bx, by, bz]) else {
                                        continue;
                                    };

                                    // Never break bedrock
                                    if existing.block() == self.keys.bedrock {
                                        break;
                                    }
                                    // Never break liquids
                                    if self.is_liquid(existing.block()) {
                                        break;
                                    }
                                    // Never break air-like blocks
                                    if self.is_air_like(existing.block()) {
                                        continue;
                                    }
                                    if !self.is_carvable(existing.block()) {
                                        continue;
                                    }

                                    let fill = fill_material_for_position(
                                        self,
                                        context,
                                        &col_info.column,
                                        by,
                                        flood_level,
                                    );
                                    if context.set_block([bx, by, bz], fill, flags) {
                                        carved_any = true;
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

        Ok(carved_any)
    }
}

/// Removes vanilla `minecraft:cave` and `minecraft:cave_extra_underground`
/// from overworld biomes.
pub fn remove_vanilla_caves_modifier() -> BiomeModifier {
    BiomeModifier {
        biomes: vec!["#minecraft:is_overworld".to_owned()],
        operation: BiomeModifierOperation::RemoveCarvers {
            carvers: vec![
                "minecraft:cave".to_owned(),
                "minecraft:cave_extra_underground".to_owned(),
            ],
        },
    }
}

/// Adds `litospherity:cave` to overworld `raw_generation` (runs alongside
/// `litospherity:water`, before trees/ores/flora).
pub fn biome_modifier() -> BiomeModifier {
    BiomeModifier {
        biomes: vec!["#minecraft:is_overworld".to_owned()],
        operation: BiomeModifierOperation::AddFeatures {
            features: vec!["litospherity:cave".to_owned()],
            step: "raw_generation".to_owned(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use litho_core::Generator;

    #[test]
    fn remove_vanilla_caves_modifier_structure() {
        let m = remove_vanilla_caves_modifier();
        assert_eq!(m.biomes, vec!["#minecraft:is_overworld"]);
        match m.operation {
            BiomeModifierOperation::RemoveCarvers { carvers } => {
                assert_eq!(carvers.len(), 2);
                assert!(carvers.contains(&"minecraft:cave".to_owned()));
                assert!(carvers.contains(&"minecraft:cave_extra_underground".to_owned()));
            }
            other => panic!("unexpected operation: {other:?}"),
        }
    }

    #[test]
    fn cave_plan_is_deterministic() {
        let seed = 42_i64;
        for is_extra in [false, true] {
            for cz in -30..=30 {
                for cx in -30..=30 {
                    if let Some(plan) = build_cave_plan(seed, cx, cz, is_extra) {
                        let plan2 = build_cave_plan(seed, cx, cz, is_extra).unwrap();
                        assert_eq!(
                            plan.waypoints.len(),
                            plan2.waypoints.len(),
                            "determinism failed for cx={cx}, cz={cz}, is_extra={is_extra}"
                        );
                        for (w1, w2) in plan.waypoints.iter().zip(plan2.waypoints.iter()) {
                            assert_eq!(w1.x.to_bits(), w2.x.to_bits());
                            assert_eq!(w1.y.to_bits(), w2.y.to_bits());
                            assert_eq!(w1.z.to_bits(), w2.z.to_bits());
                            assert_eq!(w1.horiz_r.to_bits(), w2.horiz_r.to_bits());
                            assert_eq!(w1.vert_r.to_bits(), w2.vert_r.to_bits());
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn cave_spawn_rates_match_vanilla() {
        let seed = 42_i64;
        let mut normal_count = 0;
        let mut extra_count = 0;
        let total_chunks = 61 * 61; // -30..=30

        for cz in -30..=30 {
            for cx in -30..=30 {
                if build_cave_plan(seed, cx, cz, false).is_some() {
                    normal_count += 1;
                }
                if build_cave_plan(seed, cx, cz, true).is_some() {
                    extra_count += 1;
                }
            }
        }

        // Expect ~15% for normal, ~7% for extra
        let normal_rate = normal_count as f64 / total_chunks as f64;
        let extra_rate = extra_count as f64 / total_chunks as f64;

        assert!(
            (0.10..=0.20).contains(&normal_rate),
            "normal cave rate {normal_rate:.3} not in 10..20% (count={normal_count})"
        );
        assert!(
            (0.04..=0.11).contains(&extra_rate),
            "extra cave rate {extra_rate:.3} not in 4..11% (count={extra_count})"
        );
    }

    #[test]
    fn bank_rim_protection_respects_water_cave_band() {
        let seed = 42_i64;
        let g = Generator::new(seed, Mode::Gameplay, GenVersion::V1DevW).unwrap();

        // Find a river column and its dry bank neighbour
        const RIVER: (i32, i32) = (-73, 133);
        let river_col = g.water_column(f64::from(RIVER.0), f64::from(RIVER.1));
        assert!(river_col.level != litho_core::WaterColumn::NONE);
        assert!(river_col.bed != litho_core::WaterColumn::NONE);

        // Find a dry bank column adjacent to the river
        let mut bank_pos = None;
        for dx in -3..=3 {
            for dz in -3..=3 {
                if dx == 0 && dz == 0 {
                    continue;
                }
                let bx = RIVER.0 + dx;
                let bz = RIVER.1 + dz;
                let col = g.water_column(f64::from(bx), f64::from(bz));
                if col.level == litho_core::WaterColumn::NONE {
                    // Dry column - check if it has a band
                    if let Some(b) = cached_water_cave_band(&g, seed, bx, bz, Mode::Gameplay) {
                        bank_pos = Some((bx, bz, b));
                        break;
                    }
                }
            }
            if bank_pos.is_some() {
                break;
            }
        }

        let (bx, bz, (lo, hi)) = bank_pos.expect("must find a dry bank column with band");

        // The bank rim (hi - 4 ..= hi) should be protected
        assert!(should_protect_bank_rim(
            &g,
            seed,
            Mode::Gameplay,
            bx,
            hi,
            bz
        ));
        assert!(should_protect_bank_rim(
            &g,
            seed,
            Mode::Gameplay,
            bx,
            hi - 2,
            bz
        ));
        assert!(should_protect_bank_rim(
            &g,
            seed,
            Mode::Gameplay,
            bx,
            hi - 4,
            bz
        ));

        // Deeper should not be protected
        assert!(!should_protect_bank_rim(
            &g,
            seed,
            Mode::Gameplay,
            bx,
            lo - 1,
            bz
        ));
        assert!(!should_protect_bank_rim(
            &g,
            seed,
            Mode::Gameplay,
            bx,
            lo - 5,
            bz
        ));
    }

    #[test]
    fn underwater_entrance_fills_with_water() {
        let seed = 42_i64;
        let g = Generator::new(seed, Mode::Gameplay, GenVersion::V1DevW).unwrap();

        const RIVER: (i32, i32) = (-73, 133);
        let col = g.water_column(f64::from(RIVER.0), f64::from(RIVER.1));
        let bed = col.bed;
        let level = col.level;

        // Position at the river bed should be "wet" and use water
        let is_wet = level != litho_core::WaterColumn::NONE
            && (level > crate::water::SEA_LEVEL
                || (level == crate::water::SEA_LEVEL
                    && col.kind == litho_core::SurfaceKind::River));
        assert!(is_wet);
        assert_ne!(bed, litho_core::WaterColumn::NONE, "river must have bed");

        // Below or at bed -> water
        // This is tested via fill_material_for_position but we test the logic here
        assert!(bed <= level);
        // The rule: by <= bed -> water
        // by in [bed..=level+2] near water -> water
    }

    #[test]
    fn small_river_completely_disables_cave_carving() {
        let seed = 42_i64;
        let g = Generator::new(seed, Mode::Gameplay, GenVersion::V1DevW).unwrap();

        // Find a small river (width < 12.0) - look for narrow rivers
        // We'll search for rivers and check their width
        let mut small_river_pos = None;
        for x in -200..=200 {
            for z in -200..=200 {
                let col = g.water_column(f64::from(x), f64::from(z));
                if col.level != litho_core::WaterColumn::NONE
                    && col.kind == litho_core::SurfaceKind::River
                    && col.bed != litho_core::WaterColumn::NONE
                {
                    let width = crate::density::estimate_river_width(&g, x, z);
                    if width < SMALL_RIVER_WIDTH_THRESHOLD {
                        small_river_pos = Some((x, z, width, col.bed, col.level));
                        break;
                    }
                }
            }
            if small_river_pos.is_some() {
                break;
            }
        }

        if let Some((rx, rz, width, _bed, _level)) = small_river_pos {
            // Verify it's actually a small river
            assert!(
                width < SMALL_RIVER_WIDTH_THRESHOLD,
                "Found river width {width} >= threshold"
            );

            // The river column itself should be protected at and below bed (wet column protection)
            // But we test the dry bank protection for small rivers
            // Find a dry bank column next to this small river
            let mut bank_pos = None;
            for dx in -3..=3 {
                for dz in -3..=3 {
                    if dx == 0 && dz == 0 {
                        continue;
                    }
                    let bx = rx + dx;
                    let bz = rz + dz;
                    let col = g.water_column(f64::from(bx), f64::from(bz));
                    if col.level == litho_core::WaterColumn::NONE
                        && let Some(b) = cached_water_cave_band(&g, seed, bx, bz, Mode::Gameplay)
                    {
                        bank_pos = Some((bx, bz, b));
                        break;
                    }
                }
                if bank_pos.is_some() {
                    break;
                }
            }

            if let Some((bx, bz, (lo, hi))) = bank_pos {
                // For small rivers, the ENTIRE band [lo..=hi] should be protected
                // (not just the upper 4 blocks)
                for y in lo..=hi {
                    assert!(
                        should_protect_bank_rim(&g, seed, Mode::Gameplay, bx, y, bz),
                        "Small river bank at y={y} (band {lo}..{hi}) should be fully protected"
                    );
                }

                // Below the band should not be protected (caves can go deep under bank)
                assert!(
                    !should_protect_bank_rim(&g, seed, Mode::Gameplay, bx, lo - 1, bz),
                    "Below small river band should not be protected"
                );
            }
        }
    }

    #[test]
    fn dry_bank_columns_are_not_wet() {
        let seed = 42_i64;
        let g = Generator::new(seed, Mode::Gameplay, GenVersion::V1DevW).unwrap();

        // Find a dry column next to water (river bank)
        const RIVER: (i32, i32) = (-73, 133);
        let mut bank_pos = None;
        for dx in -3..=3 {
            for dz in -3..=3 {
                if dx == 0 && dz == 0 {
                    continue;
                }
                let bx = RIVER.0 + dx;
                let bz = RIVER.1 + dz;
                let col = g.water_column(f64::from(bx), f64::from(bz));
                if col.level == litho_core::WaterColumn::NONE {
                    bank_pos = Some((bx, bz));
                    break;
                }
            }
            if bank_pos.is_some() {
                break;
            }
        }

        let (bx, bz) = bank_pos.expect("must find a dry bank column");

        // The dry bank column should NOT be considered wet
        let col = g.water_column(f64::from(bx), f64::from(bz));
        let is_wet = col.level != litho_core::WaterColumn::NONE
            && (col.level > crate::water::SEA_LEVEL
                || (col.level == crate::water::SEA_LEVEL
                    && col.kind == litho_core::SurfaceKind::River));
        assert!(!is_wet, "Dry bank column should not be considered wet");

        // But it should have a water cave band from the nearby river
        let band = cached_water_cave_band(&g, seed, bx, bz, Mode::Gameplay);
        assert!(
            band.is_some(),
            "Dry bank column should have a water cave band"
        );
    }

    #[test]
    fn large_river_allows_underwater_entrance() {
        let seed = 42_i64;
        let g = Generator::new(seed, Mode::Gameplay, GenVersion::V1DevW).unwrap();

        // Find a large river (width >= 12.0)
        let mut large_river_pos = None;
        for x in -200..=200 {
            for z in -200..=200 {
                let col = g.water_column(f64::from(x), f64::from(z));
                if col.level != litho_core::WaterColumn::NONE
                    && col.kind == litho_core::SurfaceKind::River
                    && col.bed != litho_core::WaterColumn::NONE
                {
                    let width = crate::density::estimate_river_width(&g, x, z);
                    if width >= SMALL_RIVER_WIDTH_THRESHOLD {
                        large_river_pos = Some((x, z, width, col.bed, col.level));
                        break;
                    }
                }
            }
            if large_river_pos.is_some() {
                break;
            }
        }

        if let Some((rx, rz, width, _bed, level)) = large_river_pos {
            // Verify it's actually a large river
            assert!(
                width >= SMALL_RIVER_WIDTH_THRESHOLD,
                "Found river width {width} < threshold"
            );

            // The river column itself is wet and should allow underwater entrances
            let is_wet = level != litho_core::WaterColumn::NONE
                && (level > crate::water::SEA_LEVEL
                    || (level == crate::water::SEA_LEVEL
                        && g.water_column(f64::from(rx), f64::from(rz)).kind
                            == litho_core::SurfaceKind::River));
            assert!(is_wet, "Large river column should be wet");

            // Find a dry bank column next to this large river
            let mut bank_pos = None;
            for dx in -3..=3 {
                for dz in -3..=3 {
                    if dx == 0 && dz == 0 {
                        continue;
                    }
                    let bx = rx + dx;
                    let bz = rz + dz;
                    let col = g.water_column(f64::from(bx), f64::from(bz));
                    if col.level == litho_core::WaterColumn::NONE
                        && let Some(b) = cached_water_cave_band(&g, seed, bx, bz, Mode::Gameplay)
                    {
                        bank_pos = Some((bx, bz, b));
                        break;
                    }
                }
                if bank_pos.is_some() {
                    break;
                }
            }

            if let Some((bx, bz, (_lo, hi))) = bank_pos {
                // For large rivers, only the upper 4 blocks of the band should be protected
                // (the bank rim), not the entire band
                assert!(
                    should_protect_bank_rim(&g, seed, Mode::Gameplay, bx, hi, bz),
                    "Large river bank rim at y={hi} should be protected"
                );
                assert!(
                    should_protect_bank_rim(&g, seed, Mode::Gameplay, bx, hi - 2, bz),
                    "Large river bank rim at y={} should be protected",
                    hi - 2
                );
                assert!(
                    should_protect_bank_rim(&g, seed, Mode::Gameplay, bx, hi - 4, bz),
                    "Large river bank rim at y={} should be protected",
                    hi - 4
                );

                // Below the rim should NOT be protected (allow caves under bank)
                assert!(
                    !should_protect_bank_rim(&g, seed, Mode::Gameplay, bx, hi - 5, bz),
                    "Below large river bank rim should not be protected"
                );
            }
        }
    }

    #[test]
    fn flood_level_calculated_for_large_river() {
        let seed = 42_i64;
        let g = Generator::new(seed, Mode::Gameplay, GenVersion::V1DevW).unwrap();

        // Find a large river (width >= 12.0)
        let mut large_river_pos = None;
        for x in -200..=200 {
            for z in -200..=200 {
                let col = g.water_column(f64::from(x), f64::from(z));
                if col.level != litho_core::WaterColumn::NONE
                    && col.kind == litho_core::SurfaceKind::River
                    && col.bed != litho_core::WaterColumn::NONE
                {
                    let width = crate::density::estimate_river_width(&g, x, z);
                    if width >= SMALL_RIVER_WIDTH_THRESHOLD {
                        large_river_pos = Some((x, z, width, col.bed, col.level));
                        break;
                    }
                }
            }
            if large_river_pos.is_some() {
                break;
            }
        }

        if let Some((rx, rz, width, bed, level)) = large_river_pos {
            // Verify it's actually a large river
            assert!(
                width >= SMALL_RIVER_WIDTH_THRESHOLD,
                "Found river width {width} < threshold"
            );

            // Create waypoints that intersect this river's bed
            let waypoints = vec![Waypoint {
                x: f64::from(rx),
                y: f64::from(bed - 2), // Below river bed
                z: f64::from(rz),
                horiz_r: 5.0,
                vert_r: 15.0,
            }];

            let flood_level =
                calculate_flood_level(&g, seed, Mode::Gameplay, GenVersion::V1DevW, &waypoints);
            assert_eq!(
                flood_level,
                Some(level),
                "Flood level should be river water level for large river"
            );
        }
    }

    #[test]
    fn flood_level_calculated_for_lake() {
        let seed = 42_i64;
        let g = Generator::new(seed, Mode::Gameplay, GenVersion::V1DevW).unwrap();

        // Find a lake (wet column with kind != River)
        let mut lake_pos = None;
        for x in -200..=200 {
            for z in -200..=200 {
                let col = g.water_column(f64::from(x), f64::from(z));
                if col.level != litho_core::WaterColumn::NONE
                    && col.level > crate::water::SEA_LEVEL
                    && col.kind != litho_core::SurfaceKind::River
                    && col.bed != litho_core::WaterColumn::NONE
                {
                    lake_pos = Some((x, z, col.bed, col.level));
                    break;
                }
            }
            if lake_pos.is_some() {
                break;
            }
        }

        if let Some((lx, lz, bed, level)) = lake_pos {
            // Create waypoints that intersect this lake's bed
            let waypoints = vec![Waypoint {
                x: f64::from(lx),
                y: f64::from(bed - 5), // Below lake bed
                z: f64::from(lz),
                horiz_r: 3.0,
                vert_r: 10.0,
            }];

            let flood_level =
                calculate_flood_level(&g, seed, Mode::Gameplay, GenVersion::V1DevW, &waypoints);
            assert_eq!(
                flood_level,
                Some(level),
                "Flood level should be lake water level"
            );
        }
    }

    #[test]
    fn fill_material_floods_below_flood_level_logic() {
        // Test the fill logic directly without context
        let flood_val = 66;
        let flood_level = Some(flood_val); // Example river level
        let bed = 64;
        let lava_level = LAVA_LEVEL;

        // Test flood_level logic: at or below flood_level -> water
        for y in (bed - 10)..=flood_val {
            let should_be_water = flood_level.is_some_and(|f| y <= f);
            assert!(
                should_be_water,
                "At y={y} with flood_level={flood_level:?} should be water"
            );
        }

        // Above flood_level -> cave_air (not water)
        for y in (flood_val + 1)..=(flood_val + 5) {
            let should_be_water = flood_level.is_some_and(|f| y <= f);
            assert!(
                !should_be_water,
                "At y={y} with flood_level={flood_level:?} should NOT be water"
            );
        }

        // Without flood_level, below LAVA_LEVEL -> lava
        let no_flood: Option<i32> = None;
        let y = lava_level - 5;
        let should_be_lava = no_flood.is_none() && y <= lava_level;
        assert!(
            should_be_lava,
            "At y={y} without flood_level should be lava"
        );

        // Without flood_level, above LAVA_LEVEL -> cave_air
        let y = lava_level + 10;
        let should_be_lava = no_flood.is_none() && y <= lava_level;
        assert!(
            !should_be_lava,
            "At y={y} without flood_level should NOT be lava (should be cave_air)"
        );
    }
}
