//! `litospherity:water_flora` feature type (ВВ4, PLAN-WATER-VISUAL).
//!
//! Adds coastal and wetland vegetation on the `vegetal_decoration` step,
//! after `litospherity:water` has written the water blocks:
//! - `minecraft:sugar_cane` clusters on dry cells next to generated water
//!   one block below the surface;
//! - `minecraft:lily_pad` islands on calm lake/swamp water (and calm river
//!   water touching a bank);
//! - `minecraft:fern` and `minecraft:moss_carpet` accents on dry cells next
//!   to swamp columns.
//!
//! Every decision is a deterministic function of the world seed and column
//! coordinates: the feature never mutates the generator or other features.

use litho_core::water_profile::WaterBody;
use litho_core::{Field, FlowClass, GenVersion, Generator, Mode, SurfaceKind, WaterColumn};
use mod_api::{
    BiomeModifier, BiomeModifierOperation, BlockKey, BlockState, BlockUpdateFlags, DatapackEntry,
    DatapackField, DatapackFieldKind, DatapackValue, FeatureContext, FeatureError, FeatureType,
    HeightmapType,
};

use crate::density::DEFAULT_VERSION;
use crate::registry::{chunk_belongs_to_litospherity, generator_for, is_litospherity_world};

/// Registered feature type name (`litospherity:water_flora`).
pub const FEATURE_NAME: &str = "water_flora";

/// Sea level: the same threshold `litospherity:water` uses.
pub const SEA_LEVEL: i32 = 63;

/// Chunk column plus the one-block ring (neighbour checks on the edge).
const SIDE: usize = 18;

const VERSION_TEXT_MAX_LEN: u32 = 32;

const SIDES: [(isize, isize); 4] = [(1, 0), (-1, 0), (0, 1), (0, -1)];

const CANE_SUPPORTS: [&str; 6] = [
    "minecraft:grass_block",
    "minecraft:dirt",
    "minecraft:sand",
    "minecraft:mud",
    "minecraft:podzol",
    "minecraft:coarse_dirt",
];

const ACCENT_SUPPORTS: [&str; 5] = [
    "minecraft:grass_block",
    "minecraft:mud",
    "minecraft:moss_block",
    "minecraft:podzol",
    "minecraft:dirt",
];

const COLD_BLOCKS: [&str; 5] = [
    "minecraft:snow",
    "minecraft:snow_block",
    "minecraft:ice",
    "minecraft:packed_ice",
    "minecraft:blue_ice",
];

const NOISE_OCTAVE: u64 = 0x9E37_79B9_7F4A_7C15;

const SALT_CANE_NOISE: u64 = 0x6A09_E667_F3BC_C908;
const SALT_CANE_CHANCE: u64 = 0xBB67_AE85_84CA_A73B;
const SALT_CANE_HEIGHT: u64 = 0x3C6E_F372_FE94_F82B;

const SALT_LILY_NOISE: u64 = 0xA54F_F53A_5F1D_36F1;
const SALT_LILY_CHANCE: u64 = 0x510E_527F_ADE6_82D1;

const SALT_ACCENT_NOISE: u64 = 0x9B05_688C_2B3E_6C1F;
const SALT_ACCENT_CHANCE: u64 = 0x1F83_D9AB_FB41_BD6B;
const SALT_ACCENT_KIND: u64 = 0x5BE0_CD19_137E_2179;

const CLUSTER_SCALE: f64 = 7.0;

/// Rarity of sugar-cane patches: soft blobs of 2D value noise with.
/// scattered cells inside (deterministic over world seed and position).
const CANE_CLUSTER_THRESHOLD: f64 = 0.68;
const CANE_CELL_CHANCE: f64 = 0.45;

/// Rarity of lily-pad islands on calm water.
const LILY_CLUSTER_THRESHOLD: f64 = 0.72;
const LILY_CELL_CHANCE: f64 = 0.5;

/// Rarity of swamp shore accents.
const ACCENT_CLUSTER_THRESHOLD: f64 = 0.66;
const ACCENT_CELL_CHANCE: f64 = 0.4;

/// Share of accents that are ferns; the rest are moss carpets.
const ACCENT_FERN_SHARE: f64 = 0.45;

/// Vanilla `T[0]` upper bound (`frozen_river`, `snowy_plains`, `ice_spikes`):
/// `vegetal_decoration` runs BEFORE `top_layer_modification` places snow/ice,
/// so block-only cold checks miss frozen lakes and rivers.
const COLD_TEMPERATURE_MAX: f64 = -0.45;

/// Vanilla hot arid desert belt (`T[4]` + low humidity): reject lily pads.
const HOT_DESERT_TEMP_MIN: f64 = 0.55;
const ARID_VEGETATION_MAX: f64 = -0.10;

/// Schema of the feature config: `{"type": "litospherity:water_flora"}`.
pub fn config_fields() -> Vec<DatapackField> {
    vec![DatapackField::with_default(
        "version",
        DatapackFieldKind::Text {
            max_len: VERSION_TEXT_MAX_LEN,
        },
        DatapackValue::Text(DEFAULT_VERSION.as_str().to_owned()),
    )]
}

/// `litospherity:water_flora`: the placer.
#[derive(Clone, Copy, Debug)]
pub struct WaterFloraFeature {
    keys: Keys,
}

impl WaterFloraFeature {
    /// Request every block key the feature uses.
    pub fn resolve(mut request: impl FnMut(&str) -> BlockKey) -> Self {
        Self {
            keys: Keys {
                cane: request("minecraft:sugar_cane"),
                lily: request("minecraft:lily_pad"),
                fern: request("minecraft:fern"),
                moss_carpet: request("minecraft:moss_carpet"),
                water: request("minecraft:water"),
                cane_supports: CANE_SUPPORTS.map(&mut request),
                accent_supports: ACCENT_SUPPORTS.map(&mut request),
                cold: COLD_BLOCKS.map(request),
            },
        }
    }
}

impl FeatureType for WaterFloraFeature {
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
        // ГА-3: не ставим водную флору в ванильных мирах.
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
        let mut columns = [WaterColumn::default(); SIDE * SIDE];
        for j in 0..SIDE {
            for i in 0..SIDE {
                let x = x0 - 1 + i as i32;
                let z = z0 - 1 + j as i32;
                // Активная гидрология: при `AB_TEST_ACTIVE` — единый
                // бесшовный движок `ab_water`, иначе — старый генератор.
                columns[j * SIDE + i] = if crate::pflood_water::PFLOOD_ACTIVE && version.is_w2() {
                    crate::pflood_water::active_water_column(
                        seed,
                        mode,
                        version,
                        generator.as_ref(),
                        x,
                        z,
                    )
                } else {
                    crate::ab_water::active_water_column(
                        seed,
                        mode,
                        version,
                        generator.as_ref(),
                        x,
                        z,
                    )
                };
            }
        }
        if !columns_have_water(&columns) {
            return Ok(false);
        }

        let palette = self.keys.palette(context);
        let flags = BlockUpdateFlags::NEIGHBORS | BlockUpdateFlags::CLIENTS;
        let mut placer = Placer {
            context,
            generator: &generator,
            palette,
            columns,
            seed: noise_seed,
            min_y,
            max_y,
            flags,
        };
        let Some(placed) = placer.run(x0, z0) else {
            return Ok(false);
        };
        Ok(placed > 0)
    }
}

/// Biome modifier adding `litospherity:water_flora` to overworld
/// `vegetal_decoration`.
pub fn biome_modifier() -> BiomeModifier {
    BiomeModifier {
        biomes: vec!["#minecraft:is_overworld".to_owned()],
        operation: BiomeModifierOperation::AddFeatures {
            features: vec!["litospherity:water_flora".to_owned()],
            step: "vegetal_decoration".to_owned(),
        },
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
        .ok_or_else(|| format!("litospherity:water_flora: unknown generator version '{raw}'"))?;
    if version == GenVersion::V1 {
        return Err("litospherity:water_flora: generator version 'v1' is not supported".to_owned());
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

struct Placer<'a> {
    context: &'a mut dyn FeatureContext,
    generator: &'a Generator,
    palette: Palette,
    columns: [WaterColumn; SIDE * SIDE],
    seed: u64,
    min_y: i32,
    max_y: i32,
    flags: BlockUpdateFlags,
}

impl Placer<'_> {
    fn run(&mut self, x0: i32, z0: i32) -> Option<usize> {
        let chunk_cold = self.chunk_has_cold(x0, z0)?;
        let mut placed = 0_usize;
        for j in 1..=16 {
            for i in 1..=16 {
                let k = j * SIDE + i;
                let x = x0 - 1 + i as i32;
                let z = z0 - 1 + j as i32;
                let column = self.columns[k];
                if is_generated_water(&column) {
                    if !chunk_cold && self.try_lily(k, x, z)? {
                        placed += 1;
                    }
                    continue;
                }
                if column.level != WaterColumn::NONE {
                    continue;
                }
                if let Some(height) = cane_wanted(self.seed, x, z)
                    && self.try_cane(k, x, z, height)?
                {
                    placed += 1;
                    continue;
                }
                if accent_wanted(self.seed, x, z)
                    && has_swamp_neighbor(&self.columns, k)
                    && self.try_accent(x, z)?
                {
                    placed += 1;
                }
            }
        }
        Some(placed)
    }

    fn chunk_has_cold(&mut self, x0: i32, z0: i32) -> Option<bool> {
        for dz in (0..16).step_by(4) {
            for dx in (0..16).step_by(4) {
                let x = x0 + dx;
                let z = z0 + dz;
                let Some(height) = self.context.height(HeightmapType::OceanFloorWg, x, z) else {
                    continue;
                };
                let top = height - 1;
                if top < self.min_y || top > self.max_y {
                    continue;
                }
                if let Some(block) = self.context.block([x, top, z])
                    && self.palette.is_cold(block.block())
                {
                    return Some(true);
                }
                if top < self.max_y
                    && let Some(above) = self.context.block([x, top + 1, z])
                    && self.palette.is_cold(above.block())
                {
                    return Some(true);
                }
            }
        }
        Some(false)
    }

    fn try_lily(&mut self, k: usize, x: i32, z: i32) -> Option<bool> {
        let column = self.columns[k];
        if !lily_wanted(self.seed, x, z) {
            return Some(false);
        }
        let y = column.level;
        if y <= self.min_y || y > self.max_y {
            return Some(false);
        }
        let dry_neighbor = has_dry_neighbor(&self.columns, k);
        if !lily_placement_ok(&column, dry_neighbor) {
            return Some(false);
        }
        // `vegetal_decoration` идёт ДО `top_layer_modification`, поэтому лёд и
        // снег ещё не стоят — проверяем климатическую температуру из кэша ядра.
        let temp = self
            .generator
            .field_column(Field::Temperature, f64::from(x), f64::from(z));
        let veg = self
            .generator
            .field_column(Field::Vegetation, f64::from(x), f64::from(z));
        if !lily_climate_ok(temp, veg) {
            return Some(false);
        }
        let below = self.context.block([x, y - 1, z])?;
        let above = self.context.block([x, y, z])?;
        let below_liquid = below == self.palette.water;
        let above_air = self.context.is_air(above);
        if !lily_site_ok(true, below_liquid, above_air) {
            return Some(false);
        }
        if !self
            .context
            .set_block([x, y, z], self.palette.lily, self.flags)
        {
            return None;
        }
        Some(true)
    }

    fn try_cane(&mut self, k: usize, x: i32, z: i32, height: i32) -> Option<bool> {
        let heightmap = self.context.height(HeightmapType::OceanFloorWg, x, z)?;
        let top = heightmap - 1;
        if top < self.min_y || !cane_shape_ok(top, height, self.max_y) {
            return Some(false);
        }
        let water_level = top + 1;
        let mut neighbor = None;
        for (dx, dz) in SIDES {
            let nk = side_index(k, dx, dz);
            if cane_neighbor_ok(&self.columns[nk], water_level) {
                neighbor = Some((x + dx as i32, z + dz as i32));
                break;
            }
        }
        let Some((nx, nz)) = neighbor else {
            return Some(false);
        };
        let temp = self
            .generator
            .field_column(Field::Temperature, f64::from(x), f64::from(z));
        if is_cold_climate(temp) {
            return Some(false);
        }
        let support = self.context.block([x, top, z])?;
        let above = self.context.block([x, water_level, z])?;
        let neighbor_water = self.context.block([nx, top, nz])?;
        let support_ok = self.palette.is_cane_support(support.block());
        let above_air = self.context.is_air(above);
        let neighbor_liquid = neighbor_water == self.palette.water;
        let cold = self.palette.is_cold(above.block()) || self.cold_neighbors(x, top, z)?;
        let mut all_air = true;
        for y in (water_level + 1)..=(top + height) {
            let block = self.context.block([x, y, z])?;
            if !self.context.is_air(block) {
                all_air = false;
                break;
            }
        }
        if !cane_site_ok(support_ok, above_air, all_air, cold, neighbor_liquid) {
            return Some(false);
        }
        for y in water_level..=(top + height) {
            if !self
                .context
                .set_block([x, y, z], self.palette.cane, self.flags)
            {
                return None;
            }
        }
        Some(true)
    }

    fn try_accent(&mut self, x: i32, z: i32) -> Option<bool> {
        let heightmap = self.context.height(HeightmapType::OceanFloorWg, x, z)?;
        let top = heightmap - 1;
        let y = top + 1;
        if top < self.min_y || y > self.max_y {
            return Some(false);
        }
        let support = self.context.block([x, top, z])?;
        let above = self.context.block([x, y, z])?;
        let support_ok = self.palette.is_accent_support(support.block());
        let above_air = self.context.is_air(above);
        if !accent_site_ok(support_ok, above_air) {
            return Some(false);
        }
        let block = match accent_kind(self.seed, x, z) {
            AccentKind::Fern => {
                let temp =
                    self.generator
                        .field_column(Field::Temperature, f64::from(x), f64::from(z));
                if is_cold_climate(temp)
                    || self.palette.is_cold(above.block())
                    || self.cold_neighbors(x, top, z)?
                {
                    return Some(false);
                }
                self.palette.fern
            }
            AccentKind::MossCarpet => self.palette.moss_carpet,
        };
        if !self.context.set_block([x, y, z], block, self.flags) {
            return None;
        }
        Some(true)
    }

    fn cold_neighbors(&mut self, x: i32, top: i32, z: i32) -> Option<bool> {
        for (dx, dz) in SIDES {
            for y in [top, top + 1] {
                let block = self.context.block([x + dx as i32, y, z + dz as i32])?;
                if self.palette.is_cold(block.block()) {
                    return Some(true);
                }
            }
        }
        Some(false)
    }
}

#[derive(Clone, Copy, Debug)]
struct Keys {
    cane: BlockKey,
    lily: BlockKey,
    fern: BlockKey,
    moss_carpet: BlockKey,
    water: BlockKey,
    cane_supports: [BlockKey; CANE_SUPPORTS.len()],
    accent_supports: [BlockKey; ACCENT_SUPPORTS.len()],
    cold: [BlockKey; COLD_BLOCKS.len()],
}

impl Keys {
    fn palette(&self, context: &dyn FeatureContext) -> Palette {
        Palette {
            cane: context.state(self.cane),
            lily: context.state(self.lily),
            fern: context.state(self.fern),
            moss_carpet: context.state(self.moss_carpet),
            water: context.state(self.water),
            cane_supports: self.cane_supports,
            accent_supports: self.accent_supports,
            cold: self.cold,
        }
    }
}

struct Palette {
    cane: BlockState,
    lily: BlockState,
    fern: BlockState,
    moss_carpet: BlockState,
    water: BlockState,
    cane_supports: [BlockKey; CANE_SUPPORTS.len()],
    accent_supports: [BlockKey; ACCENT_SUPPORTS.len()],
    cold: [BlockKey; COLD_BLOCKS.len()],
}

impl Palette {
    fn is_cane_support(&self, block: BlockKey) -> bool {
        self.cane_supports.contains(&block)
    }

    fn is_accent_support(&self, block: BlockKey) -> bool {
        self.accent_supports.contains(&block)
    }

    fn is_cold(&self, block: BlockKey) -> bool {
        self.cold.contains(&block)
    }
}

/// Generated water of `litospherity:water` (level 63 only counts as river).
fn is_generated_water(column: &WaterColumn) -> bool {
    column.level != WaterColumn::NONE
        && column.level >= SEA_LEVEL
        && (column.level > SEA_LEVEL || column.kind == SurfaceKind::River)
}

fn is_salt_or_dry(column: &WaterColumn) -> bool {
    matches!(column.kind, SurfaceKind::SaltLake | SurfaceKind::DryBasin)
        || matches!(column.body, WaterBody::SaltLake | WaterBody::DryBasin)
}

fn columns_have_water(columns: &[WaterColumn; SIDE * SIDE]) -> bool {
    columns.iter().any(is_generated_water)
}

/// A neighbour suitable for a sugar-cane cluster: still generated water at
/// exactly the cane's water level, not salt lake / dry basin.
fn cane_neighbor_ok(column: &WaterColumn, water_level: i32) -> bool {
    is_generated_water(column) && column.level == water_level && !is_salt_or_dry(column)
}

/// Sugar-cane height and top fit inside the dimension.
fn cane_shape_ok(top: i32, height: i32, max_y: i32) -> bool {
    (1..=3).contains(&height) && top.checked_add(height).is_some_and(|y| y <= max_y)
}

/// All runtime checks for a cane cell, as a pure predicate.
fn cane_site_ok(
    support_ok: bool,
    above_air: bool,
    all_air: bool,
    cold: bool,
    neighbor_liquid: bool,
) -> bool {
    support_ok && above_air && all_air && !cold && neighbor_liquid
}

/// Calm water above sea level on which lily pads may grow.
/// No lily pads in sea-level estuaries/ocean or glacial/thermokarst/tarn/crater lakes.
fn lily_water_ok(column: &WaterColumn) -> bool {
    if !is_generated_water(column) || column.level <= SEA_LEVEL || column.flow != FlowClass::Calm {
        return false;
    }
    let body_ok = matches!(
        column.body,
        WaterBody::Lake | WaterBody::Oxbow | WaterBody::Swamp
    );
    match column.kind {
        SurfaceKind::Swamp | SurfaceKind::Lake => body_ok,
        SurfaceKind::River => true,
        _ => false,
    }
}

fn is_cold_climate(temp: f64) -> bool {
    temp < COLD_TEMPERATURE_MAX
}

fn lily_climate_ok(temp: f64, veg: f64) -> bool {
    !is_cold_climate(temp) && !(temp >= HOT_DESERT_TEMP_MIN && veg < ARID_VEGETATION_MAX)
}

/// River water needs a dry bank neighbour; lakes and swamps do not.
fn lily_needs_shore(column: &WaterColumn) -> bool {
    column.kind == SurfaceKind::River
}

fn lily_placement_ok(column: &WaterColumn, has_dry_neighbor: bool) -> bool {
    lily_water_ok(column) && (!lily_needs_shore(column) || has_dry_neighbor)
}

/// All runtime checks for a lily cell, as a pure predicate.
fn lily_site_ok(column_ok: bool, below_liquid: bool, above_air: bool) -> bool {
    column_ok && below_liquid && above_air
}

fn accent_site_ok(support_ok: bool, above_air: bool) -> bool {
    support_ok && above_air
}

fn has_dry_neighbor(columns: &[WaterColumn; SIDE * SIDE], k: usize) -> bool {
    SIDES
        .iter()
        .any(|&(dx, dz)| columns[side_index(k, dx, dz)].level == WaterColumn::NONE)
}

fn is_swamp_column(column: &WaterColumn) -> bool {
    column.kind == SurfaceKind::Swamp || column.body == WaterBody::Swamp
}

fn has_swamp_neighbor(columns: &[WaterColumn; SIDE * SIDE], k: usize) -> bool {
    SIDES
        .iter()
        .any(|&(dx, dz)| is_swamp_column(&columns[side_index(k, dx, dz)]))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AccentKind {
    Fern,
    MossCarpet,
}

fn hash_unit(seed: u64, x: i32, z: i32) -> f64 {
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

fn smooth_step(t: f64) -> f64 {
    t * t * (3.0 - 2.0 * t)
}

fn value_noise(seed: u64, x: f64, z: f64, scale: f64) -> f64 {
    let fx = x / scale;
    let fz = z / scale;
    let ix = fx.floor();
    let iz = fz.floor();
    let tx = smooth_step(fx - ix);
    let tz = smooth_step(fz - iz);
    let ix = ix as i32;
    let iz = iz as i32;
    let a = hash_unit(seed, ix, iz);
    let b = hash_unit(seed, ix + 1, iz);
    let c = hash_unit(seed, ix, iz + 1);
    let d = hash_unit(seed, ix + 1, iz + 1);
    let top = a + (b - a) * tx;
    let bottom = c + (d - c) * tx;
    top + (bottom - top) * tz
}

fn cluster_noise(seed: u64, x: i32, z: i32) -> f64 {
    let x = f64::from(x);
    let z = f64::from(z);
    value_noise(seed, x, z, CLUSTER_SCALE) * 0.65
        + value_noise(seed ^ NOISE_OCTAVE, x, z, CLUSTER_SCALE * 0.5) * 0.35
}

/// Sugar-cane site and deterministically chosen height (`1..=3`), if any.
fn cane_wanted(seed: u64, x: i32, z: i32) -> Option<i32> {
    if cluster_noise(seed ^ SALT_CANE_NOISE, x, z) < CANE_CLUSTER_THRESHOLD {
        return None;
    }
    if hash_unit(seed ^ SALT_CANE_CHANCE, x, z) >= CANE_CELL_CHANCE {
        return None;
    }
    Some(cane_height(seed, x, z))
}

fn cane_height(seed: u64, x: i32, z: i32) -> i32 {
    let index = ((hash_unit(seed ^ SALT_CANE_HEIGHT, x, z) * 3.0) as i32).clamp(0, 2);
    1 + index
}

/// Lily-pad site, if any.
fn lily_wanted(seed: u64, x: i32, z: i32) -> bool {
    cluster_noise(seed ^ SALT_LILY_NOISE, x, z) >= LILY_CLUSTER_THRESHOLD
        && hash_unit(seed ^ SALT_LILY_CHANCE, x, z) < LILY_CELL_CHANCE
}

/// Swamp shore accent site, if any.
fn accent_wanted(seed: u64, x: i32, z: i32) -> bool {
    cluster_noise(seed ^ SALT_ACCENT_NOISE, x, z) >= ACCENT_CLUSTER_THRESHOLD
        && hash_unit(seed ^ SALT_ACCENT_CHANCE, x, z) < ACCENT_CELL_CHANCE
}

fn accent_kind(seed: u64, x: i32, z: i32) -> AccentKind {
    if hash_unit(seed ^ SALT_ACCENT_KIND, x, z) < ACCENT_FERN_SHARE {
        AccentKind::Fern
    } else {
        AccentKind::MossCarpet
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn column(level: i32, kind: SurfaceKind, flow: FlowClass) -> WaterColumn {
        WaterColumn {
            level,
            kind,
            flow,
            ..WaterColumn::default()
        }
    }

    fn lake(level: i32, body: WaterBody, flow: FlowClass) -> WaterColumn {
        WaterColumn {
            level,
            kind: SurfaceKind::Lake,
            body,
            flow,
            ..WaterColumn::default()
        }
    }

    #[test]
    fn feature_name_and_config() {
        assert_eq!(FEATURE_NAME, "water_flora");
        let fields = config_fields();
        assert_eq!(fields.len(), 1);
        assert_eq!(fields[0].name, "version");
    }

    #[test]
    fn parse_version_rejects_unknown_and_v1() {
        let empty = DatapackEntry { values: vec![] };
        assert_eq!(parse_version(&empty), Ok(GenVersion::V1DevW2));

        let entry = DatapackEntry {
            values: vec![(
                "version".to_owned(),
                DatapackValue::Text("v1-dev-w".to_owned()),
            )],
        };
        assert_eq!(parse_version(&entry), Ok(GenVersion::V1DevW));

        let unknown = DatapackEntry {
            values: vec![("version".to_owned(), DatapackValue::Text("nope".to_owned()))],
        };
        assert!(parse_version(&unknown).is_err());

        let v1 = DatapackEntry {
            values: vec![("version".to_owned(), DatapackValue::Text("v1".to_owned()))],
        };
        assert!(parse_version(&v1).is_err());

        assert_eq!(parse_version(&empty), Ok(DEFAULT_VERSION));
    }

    #[test]
    fn mode_follows_dimension_height() {
        assert_eq!(mode_for_height(-64, 319), Mode::Gameplay);
        assert_eq!(mode_for_height(-64, 447), Mode::Scientific);
    }

    #[test]
    fn biome_modifier_adds_feature_to_vegetal_decoration() {
        let modifier = biome_modifier();
        assert_eq!(modifier.biomes, vec!["#minecraft:is_overworld".to_owned()]);
        match modifier.operation {
            BiomeModifierOperation::AddFeatures { features, step } => {
                assert_eq!(features, vec!["litospherity:water_flora".to_owned()]);
                assert_eq!(step, "vegetal_decoration");
            }
            other => panic!("unexpected modifier operation: {other:?}"),
        }
    }

    #[test]
    fn generated_water_requires_above_sea_or_river_at_sea() {
        assert!(!is_generated_water(&WaterColumn::default()));
        assert!(!is_generated_water(&column(
            62,
            SurfaceKind::Lake,
            FlowClass::Calm
        )));
        assert!(is_generated_water(&column(
            SEA_LEVEL,
            SurfaceKind::River,
            FlowClass::Calm
        )));
        assert!(!is_generated_water(&column(
            SEA_LEVEL,
            SurfaceKind::Lake,
            FlowClass::Calm
        )));
        assert!(!is_generated_water(&column(
            SEA_LEVEL,
            SurfaceKind::InlandSea,
            FlowClass::Calm
        )));
        assert!(is_generated_water(&column(
            SEA_LEVEL + 5,
            SurfaceKind::Lake,
            FlowClass::Calm
        )));
        assert!(is_generated_water(&column(
            SEA_LEVEL + 5,
            SurfaceKind::River,
            FlowClass::Calm
        )));
    }

    #[test]
    fn early_exit_needs_any_generated_water() {
        let mut columns = [WaterColumn::default(); SIDE * SIDE];
        assert!(!columns_have_water(&columns));
        columns[SIDE + 1] = column(SEA_LEVEL, SurfaceKind::Lake, FlowClass::Calm);
        assert!(!columns_have_water(&columns));
        columns[SIDE + 1] = column(SEA_LEVEL, SurfaceKind::River, FlowClass::Calm);
        assert!(columns_have_water(&columns));
        columns[SIDE + 1] = column(SEA_LEVEL + 1, SurfaceKind::Lake, FlowClass::Calm);
        assert!(columns_have_water(&columns));
    }

    #[test]
    fn cane_shape_and_height_bounds() {
        assert!(!cane_shape_ok(100, 1, 100));
        assert!(cane_shape_ok(60, 1, 100));
        assert!(cane_shape_ok(60, 3, 63));
        assert!(!cane_shape_ok(61, 3, 63));
        assert!(!cane_shape_ok(60, 0, 100));
        assert!(!cane_shape_ok(60, 4, 100));
    }

    #[test]
    fn cane_height_is_deterministic_and_in_range() {
        let seed = 0xDEAD_BEEF_u64;
        let mut seen = [false; 4];
        for x in -400..400 {
            for z in -400..400 {
                let height = cane_height(seed, x, z);
                assert!((1..=3).contains(&height));
                assert_eq!(height, cane_height(seed, x, z));
                seen[height as usize] = true;
            }
        }
        assert!(seen[1] && seen[2] && seen[3]);
    }

    #[test]
    fn cane_and_lily_sites_are_deterministic_and_sparse() {
        let seed = 0x1234_5678_9ABC_DEF1_u64;
        let mut cane_some = 0_usize;
        let mut cane_none = 0_usize;
        let mut lily_some = 0_usize;
        let mut lily_none = 0_usize;
        let mut fern = 0_usize;
        let mut moss = 0_usize;
        let mut accent_some = 0_usize;
        for x in 0..120 {
            for z in 0..120 {
                let cane = cane_wanted(seed, x, z);
                assert_eq!(cane, cane_wanted(seed, x, z));
                match cane {
                    Some(height) => {
                        assert!((1..=3).contains(&height));
                        cane_some += 1;
                    }
                    None => cane_none += 1,
                }
                let lily = lily_wanted(seed, x, z);
                assert_eq!(lily, lily_wanted(seed, x, z));
                if lily {
                    lily_some += 1;
                } else {
                    lily_none += 1;
                }
                let accent = accent_wanted(seed, x, z);
                assert_eq!(accent, accent_wanted(seed, x, z));
                if accent {
                    accent_some += 1;
                }
                match accent_kind(seed, x, z) {
                    AccentKind::Fern => fern += 1,
                    AccentKind::MossCarpet => moss += 1,
                }
            }
        }
        let total = 120 * 120;
        assert!(cane_some > 0 && cane_none > cane_some);
        assert!(lily_some > 0 && lily_none > lily_some);
        assert!(accent_some > 0 && accent_some < total);
        assert!(fern > 0 && moss > 0);
    }

    #[test]
    fn block_lists_encode_the_filters() {
        assert!(!CANE_SUPPORTS.contains(&"minecraft:stone"));
        assert!(CANE_SUPPORTS.contains(&"minecraft:grass_block"));
        assert!(CANE_SUPPORTS.contains(&"minecraft:mud"));
        assert!(!CANE_SUPPORTS.contains(&"minecraft:snow_block"));
        for cold in COLD_BLOCKS {
            assert!(!CANE_SUPPORTS.contains(&cold));
            assert!(!ACCENT_SUPPORTS.contains(&cold));
        }
        assert!(COLD_BLOCKS.contains(&"minecraft:snow"));
        assert!(COLD_BLOCKS.contains(&"minecraft:ice"));
        assert!(COLD_BLOCKS.contains(&"minecraft:packed_ice"));
        assert!(ACCENT_SUPPORTS.contains(&"minecraft:moss_block"));
        assert!(ACCENT_SUPPORTS.contains(&"minecraft:mud"));
    }

    #[test]
    fn cane_neighbor_filter() {
        assert_eq!(SEA_LEVEL, 63);
        assert!(cane_neighbor_ok(
            &lake(SEA_LEVEL + 1, WaterBody::Lake, FlowClass::Calm),
            SEA_LEVEL + 1
        ));
        assert!(cane_neighbor_ok(
            &column(SEA_LEVEL, SurfaceKind::River, FlowClass::Calm),
            SEA_LEVEL
        ));
        // Wrong level (shore one block above) or below sea.
        assert!(!cane_neighbor_ok(
            &lake(SEA_LEVEL + 1, WaterBody::Lake, FlowClass::Calm),
            SEA_LEVEL
        ));
        assert!(!cane_neighbor_ok(
            &lake(SEA_LEVEL - 1, WaterBody::Lake, FlowClass::Calm),
            SEA_LEVEL - 1
        ));
        // Sea-level lake is not generated water.
        assert!(!cane_neighbor_ok(
            &column(SEA_LEVEL, SurfaceKind::Lake, FlowClass::Calm),
            SEA_LEVEL
        ));
        // Salt lake / dry basin never feed cane.
        assert!(!cane_neighbor_ok(
            &column(SEA_LEVEL + 5, SurfaceKind::SaltLake, FlowClass::Calm),
            SEA_LEVEL + 5
        ));
        assert!(!cane_neighbor_ok(
            &lake(SEA_LEVEL + 5, WaterBody::SaltLake, FlowClass::Calm),
            SEA_LEVEL + 5
        ));
        assert!(!cane_neighbor_ok(
            &column(SEA_LEVEL + 5, SurfaceKind::DryBasin, FlowClass::Calm),
            SEA_LEVEL + 5
        ));
    }

    #[test]
    fn cane_site_filters_reject_bad_support_cold_or_ice() {
        assert!(cane_site_ok(true, true, true, false, true));
        // Stone (unsupported), snow/ice cold, water block replaced by ice.
        assert!(!cane_site_ok(false, true, true, false, true));
        assert!(!cane_site_ok(true, true, true, true, true));
        assert!(!cane_site_ok(true, true, true, false, false));
        assert!(!cane_site_ok(true, false, true, false, true));
        assert!(!cane_site_ok(true, true, false, false, true));
    }

    #[test]
    fn lily_water_filter() {
        // Calm lake and listed lake bodies are accepted.
        assert!(lily_water_ok(&lake(
            SEA_LEVEL + 10,
            WaterBody::Lake,
            FlowClass::Calm
        )));
        assert!(lily_water_ok(&lake(
            SEA_LEVEL + 10,
            WaterBody::Oxbow,
            FlowClass::Calm
        )));
        for body in [
            WaterBody::GlacialPond,
            WaterBody::Thermokarst,
            WaterBody::Tarn,
            WaterBody::Crater,
        ] {
            assert!(!lily_water_ok(&lake(SEA_LEVEL + 10, body, FlowClass::Calm)));
        }
        let mut swamp = column(SEA_LEVEL + 10, SurfaceKind::Swamp, FlowClass::Calm);
        swamp.body = WaterBody::Swamp;
        assert!(lily_water_ok(&swamp));
        assert!(lily_water_ok(&column(
            SEA_LEVEL + 10,
            SurfaceKind::River,
            FlowClass::Calm
        )));

        // Flowing classes are all rejected, even on a lake.
        for flow in [
            FlowClass::Riffle,
            FlowClass::Rapid,
            FlowClass::Cascade,
            FlowClass::FallTop,
            FlowClass::Plunge,
        ] {
            assert!(!lily_water_ok(&lake(SEA_LEVEL + 10, WaterBody::Lake, flow)));
            assert!(!lily_water_ok(&column(
                SEA_LEVEL + 10,
                SurfaceKind::River,
                flow
            )));
        }

        // Salt lake / dry basin and unrelated kinds/bodies are rejected.
        assert!(!lily_water_ok(&column(
            SEA_LEVEL + 10,
            SurfaceKind::SaltLake,
            FlowClass::Calm
        )));
        assert!(!lily_water_ok(&lake(
            SEA_LEVEL + 10,
            WaterBody::SaltLake,
            FlowClass::Calm
        )));
        assert!(!lily_water_ok(&column(
            SEA_LEVEL + 10,
            SurfaceKind::DryBasin,
            FlowClass::Calm
        )));
        assert!(!lily_water_ok(&column(
            SEA_LEVEL + 10,
            SurfaceKind::Land,
            FlowClass::Calm
        )));
        assert!(!lily_water_ok(&column(
            SEA_LEVEL + 10,
            SurfaceKind::InlandSea,
            FlowClass::Calm
        )));
        // Sea-level river mouths/estuaries do not spawn lily pads.
        assert!(!lily_water_ok(&column(
            SEA_LEVEL,
            SurfaceKind::River,
            FlowClass::Calm
        )));
    }

    #[test]
    fn climate_filters_reject_frozen_and_hot_desert_lilies() {
        assert!(is_cold_climate(-0.70));
        assert!(is_cold_climate(-0.46));
        assert!(!is_cold_climate(-0.44));
        assert!(!lily_climate_ok(-0.70, 0.2));
        assert!(!lily_climate_ok(0.75, -0.30));
        assert!(lily_climate_ok(0.75, 0.20));
        assert!(lily_climate_ok(0.10, -0.20));
    }

    #[test]
    fn lily_placement_requires_bank_only_on_rivers() {
        let river = column(SEA_LEVEL + 10, SurfaceKind::River, FlowClass::Calm);
        assert!(!lily_placement_ok(&river, false));
        assert!(lily_placement_ok(&river, true));
        let lake_column = lake(SEA_LEVEL + 10, WaterBody::Lake, FlowClass::Calm);
        assert!(lily_placement_ok(&lake_column, false));
        let mut rapid = river;
        rapid.flow = FlowClass::Rapid;
        assert!(!lily_placement_ok(&rapid, true));
    }

    #[test]
    fn lily_site_filters_reject_ice_and_blocked_air() {
        assert!(lily_site_ok(true, true, true));
        assert!(!lily_site_ok(true, false, true));
        assert!(!lily_site_ok(true, true, false));
        assert!(!lily_site_ok(false, true, true));
    }

    #[test]
    fn accent_site_filters() {
        assert!(accent_site_ok(true, true));
        assert!(!accent_site_ok(false, true));
        assert!(!accent_site_ok(true, false));
    }

    #[test]
    fn neighbour_grid_queries() {
        let mut columns = [WaterColumn::default(); SIDE * SIDE];
        let center = 9 * SIDE + 9;
        // All dry: the center has dry neighbours.
        assert!(has_dry_neighbor(&columns, center));
        // Fill the ring around the center with water: no dry neighbour.
        for (dx, dz) in SIDES {
            columns[side_index(center, dx, dz)] =
                column(SEA_LEVEL + 5, SurfaceKind::Lake, FlowClass::Calm);
        }
        assert!(!has_dry_neighbor(&columns, center));
        // One river neighbour makes it watered; lake is not swamp.
        columns[side_index(center, 1, 0)] =
            column(SEA_LEVEL + 5, SurfaceKind::River, FlowClass::Calm);
        columns[side_index(center, -1, 0)] =
            column(SEA_LEVEL + 5, SurfaceKind::Lake, FlowClass::Calm);
        assert!(!has_swamp_neighbor(&columns, center));
        columns[side_index(center, 0, 1)] =
            column(SEA_LEVEL + 5, SurfaceKind::Swamp, FlowClass::Calm);
        assert!(has_swamp_neighbor(&columns, center));
        let mut body_swamp = columns[side_index(center, 0, -1)];
        body_swamp.kind = SurfaceKind::Lake;
        body_swamp.body = WaterBody::Swamp;
        assert!(is_swamp_column(&body_swamp));
        columns[side_index(center, 0, 1)] = WaterColumn::default();
        columns[side_index(center, 0, -1)] = body_swamp;
        assert!(has_swamp_neighbor(&columns, center));
    }
}
