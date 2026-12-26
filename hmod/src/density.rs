//! Horizon `DensityFunctionType` / `DensityFunction` implementations for
//! `litospherity:field`, `litospherity:lava_aquifer` (step Г4, I-1 `#18350`)
//! and `litospherity:water_cave_buffer` (water update: thin solid shell under
//! rivers and lakes so vanilla noise caves and aquifers cannot undercut them).

use std::sync::Arc;

use litho_core::{Field, GenVersion, Mode, SurfaceKind, WaterColumn, to_f32};
use mod_api::{DensityFunction, DensityFunctionType};

use crate::json::parse_object_strings;
use crate::registry::{generator_for, record_density_chunk};

/// Default generator version for `.hmod` worlds (PLAN-HORIZON-PORT, Д-146).
pub const DEFAULT_VERSION: GenVersion = GenVersion::V1DevW2;

/// Safe finite range per field. Horizon panics if a value falls outside
/// `range()`, so these bounds intentionally cover both gameplay and tall
/// scientific worlds (e.g. scientific `y <= 447` gives `offset` up to ~2.5).
pub const fn field_range(field: Field) -> [f32; 2] {
    match field {
        Field::Offset => [-4.0, 4.0],
        Field::Factor => [0.0, 16.0],
        Field::Jaggedness => [0.0, 2.0],
        Field::Calm | Field::Lava => [0.0, 1.0],
        Field::Continents
        | Field::Erosion
        | Field::Ridges
        | Field::Temperature
        | Field::Vegetation
        | Field::Pv => [-2.0, 2.0],
    }
}

/// Safe finite range for `litospherity:lava_aquifer`.
pub const LAVA_AQUIFER_RANGE: [f32; 2] = [-1.0, 1.0];

#[inline]
fn clamp_to_range(value: f64, [lo, hi]: [f32; 2]) -> f32 {
    to_f32(value).clamp(lo, hi)
}

fn parse_mode_and_version(
    fields: &std::collections::BTreeMap<String, String>,
    kind: &str,
) -> Result<(Mode, GenVersion), String> {
    let mode_raw = fields
        .get("mode")
        .ok_or_else(|| format!("{kind}: missing required string field 'mode'"))?;
    let mode = Mode::parse(mode_raw).ok_or_else(|| {
        format!("{kind}: unknown mode '{mode_raw}' (expected 'gameplay' or 'scientific')")
    })?;

    let version = match fields.get("version") {
        Some(raw) => {
            let parsed = GenVersion::parse(raw)
                .ok_or_else(|| format!("{kind}: unknown generator version '{raw}'"))?;
            if parsed == GenVersion::V1 {
                return Err(format!(
                    "{kind}: generator version 'v1' is not yet supported"
                ));
            }
            parsed
        }
        None => DEFAULT_VERSION,
    };

    Ok((mode, version))
}

/// `{"type": "litospherity:field", "field": "<name>", "mode": "gameplay"|"scientific", "version": "v1-dev-w"}`
pub struct FieldDensityType;

impl DensityFunctionType for FieldDensityType {
    fn decode(&self, json: &str) -> Result<Arc<dyn DensityFunction>, String> {
        let fields = parse_object_strings(json)?;
        let field_raw = fields.get("field").ok_or_else(|| {
            "litospherity:field: missing required string field 'field'".to_string()
        })?;
        let field = Field::parse(field_raw)
            .ok_or_else(|| format!("litospherity:field: unknown field '{field_raw}'"))?;
        let (mode, version) = parse_mode_and_version(&fields, "litospherity:field")?;
        Ok(Arc::new(FieldDensity {
            field,
            mode,
            version,
        }))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FieldDensity {
    pub field: Field,
    pub mode: Mode,
    pub version: GenVersion,
}

impl FieldDensity {
    /// Значение поля с биомными поправками новой гидрологии (`ab_water`):
    /// - `Ridges`: новая пресная река/озеро -> 0.0; старая полоса реки на
    ///   суше нового движка выталкивается наружу (±0.16);
    /// - `Erosion`: пресная вода при `raw < -0.35` -> 0.15; болото и
    ///   тропическое устье -> 0.78;
    /// - `Vegetation`: влажность поднимается по `gallery_strength` вдоль
    ///   новых рек и на тропических устьях (мангры).
    fn apply_biome_hint(&self, raw: f64, hint: Option<crate::ab_water::BiomeHint>) -> f64 {
        match self.field {
            Field::Ridges => {
                if let Some(hint) = hint
                    && hint.is_fresh_water
                    && !hint.is_swamp
                    && !hint.is_salt_or_dry
                {
                    return 0.0;
                }
                // Суша вне новых рек/озёр: гарантированно выталкиваем `Ridges`
                // за пределы ванильного интервала `minecraft:river` ([-0.05, 0.05]
                // с запасом под 4×4 сглаживание биомов), без привязки к старым
                // рекам `litho-core`.
                if raw.abs() < 0.14 {
                    return if raw >= 0.0 { 0.18 } else { -0.18 };
                }
                raw
            }
            Field::Erosion => {
                if let Some(hint) = hint {
                    if hint.is_swamp || hint.is_tropical_estuary {
                        return 0.78;
                    }
                    if hint.is_fresh_water && !hint.is_salt_or_dry && !(-0.35..=0.50).contains(&raw)
                    {
                        return 0.15;
                    }
                }
                raw
            }
            Field::Vegetation => {
                let mut value = raw;
                if let Some(hint) = hint {
                    value += f64::from(hint.gallery_strength) * 1.2;
                    if hint.is_tropical_estuary {
                        value = value.max(1.2);
                    }
                }
                value
            }
            _ => raw,
        }
    }

    fn column_value(
        &self,
        generator: &litho_core::Generator,
        seed: i64,
        x: i32,
        z: i32,
        cached_only: bool,
    ) -> f64 {
        let raw = generator.field_column(self.field, f64::from(x), f64::from(z));
        let use_pflood = crate::pflood_water::PFLOOD_ACTIVE && self.version.is_w2();
        if !use_pflood && !crate::ab_water::AB_TEST_ACTIVE {
            return raw;
        }
        if !matches!(
            self.field,
            Field::Ridges | Field::Erosion | Field::Vegetation
        ) {
            return raw;
        }
        let hint = if use_pflood {
            crate::pflood_water::biome_override(
                seed,
                self.mode,
                self.version,
                generator,
                x,
                z,
                cached_only,
            )
        } else {
            crate::ab_water::biome_override(
                seed,
                self.mode,
                self.version,
                generator,
                x,
                z,
                cached_only,
            )
        };
        self.apply_biome_hint(raw, hint)
    }
}

impl DensityFunction for FieldDensity {
    fn range(&self) -> [f32; 2] {
        field_range(self.field)
    }

    fn varies_with_y(&self) -> bool {
        false
    }

    fn sample(&self, position: [i32; 3], seed: i64) -> f32 {
        record_density_chunk(seed, self.mode, position[0] >> 4, position[2] >> 4);
        let range = self.range();
        let Ok(generator) = generator_for(seed, self.version, self.mode) else {
            return clamp_to_range(0.0, range);
        };
        if crate::pflood_water::PFLOOD_ACTIVE
            && self.version.is_w2()
            && matches!(self.field, Field::Offset | Field::Calm)
        {
            let (sy, calm) = crate::pflood_water::terrain_fields_cached_only(
                seed,
                self.mode,
                self.version,
                &generator,
                position[0],
                position[2],
            );
            let raw = match self.field {
                Field::Offset => (sy - 128.0) / 128.0,
                Field::Calm => calm,
                _ => 0.0,
            };
            return clamp_to_range(raw, range);
        }
        if crate::ab_water::AB_TEST_ACTIVE
            && self.version.is_w2()
            && matches!(self.field, Field::Offset | Field::Calm)
        {
            let (sy, calm) = crate::ab_water::terrain_fields_cached_only(
                seed,
                self.mode,
                self.version,
                &generator,
                position[0],
                position[2],
            );
            let raw = match self.field {
                Field::Offset => (sy - 128.0) / 128.0,
                Field::Calm => calm,
                _ => 0.0,
            };
            return clamp_to_range(raw, range);
        }
        if (crate::pflood_water::PFLOOD_ACTIVE || crate::ab_water::AB_TEST_ACTIVE)
            && self.version.is_w2()
            && matches!(
                self.field,
                Field::Ridges | Field::Erosion | Field::Vegetation
            )
        {
            // `sample()` (поиск спавна, структур, LOD) не строит тайлы на
            // далёких точках и не вымывает кеш; выталкивание старых рек в
            // `column_value` уже работает при `hint = None`. В `fill()`
            // (реальная генерация чанков) остаётся `cached_only = false`.
            return clamp_to_range(
                self.column_value(&generator, seed, position[0], position[2], true),
                range,
            );
        }
        clamp_to_range(
            generator.field_column(self.field, f64::from(position[0]), f64::from(position[2])),
            range,
        )
    }

    fn fill(
        &self,
        origin: [i32; 3],
        step: [i32; 3],
        count: [usize; 3],
        seed: i64,
        out: &mut [f32],
    ) {
        let total = count[0]
            .checked_mul(count[1])
            .and_then(|n| n.checked_mul(count[2]))
            .expect("litospherity:field fill volume overflow");
        assert!(
            out.len() >= total,
            "litospherity:field fill buffer too short: {} < {total}",
            out.len()
        );
        if total == 0 {
            return;
        }

        // Record chunk(s) covered by this fill so WaterFeature / WaterFloraFeature
        // know this world & chunk came from Litospherity (ГА-3).
        let x_end = origin[0].wrapping_add(((count[0] - 1) as i32).wrapping_mul(step[0]));
        let z_end = origin[2].wrapping_add(((count[2] - 1) as i32).wrapping_mul(step[2]));
        let (cx0, cx1) = (
            (origin[0] >> 4).min(x_end >> 4),
            (origin[0] >> 4).max(x_end >> 4),
        );
        let (cz0, cz1) = (
            (origin[2] >> 4).min(z_end >> 4),
            (origin[2] >> 4).max(z_end >> 4),
        );
        if cx0 == cx1 && cz0 == cz1 {
            // Обычный случай Horizon: латтис одного чанка.
            record_density_chunk(seed, self.mode, cx0, cz0);
        } else if cx1.saturating_sub(cx0) <= 4 && cz1.saturating_sub(cz0) <= 4 {
            for cz in cz0..=cz1 {
                for cx in cx0..=cx1 {
                    record_density_chunk(seed, self.mode, cx, cz);
                }
            }
        } else {
            record_density_chunk(seed, self.mode, origin[0] >> 4, origin[2] >> 4);
        }

        let range = self.range();
        let Ok(generator) = generator_for(seed, self.version, self.mode) else {
            out[..total].fill(clamp_to_range(0.0, range));
            return;
        };

        // Buffer layout is strictly Y fastest, then X, then Z.
        // Because all column fields are Y-invariant, evaluate once per (x, z).
        let use_pflood = crate::pflood_water::PFLOOD_ACTIVE
            && self.version.is_w2()
            && matches!(self.field, Field::Offset | Field::Calm);
        let use_pflood_biome = crate::pflood_water::PFLOOD_ACTIVE
            && self.version.is_w2()
            && matches!(
                self.field,
                Field::Ridges | Field::Erosion | Field::Vegetation
            );
        let use_ab = !use_pflood
            && crate::ab_water::AB_TEST_ACTIVE
            && self.version.is_w2()
            && matches!(self.field, Field::Offset | Field::Calm);
        let use_ab_biome = !use_pflood_biome
            && crate::ab_water::AB_TEST_ACTIVE
            && self.version.is_w2()
            && matches!(
                self.field,
                Field::Ridges | Field::Erosion | Field::Vegetation
            );
        let mut last_pf: Option<crate::pflood_water::TileHandle> = None;
        let mut last_tile: Option<crate::ab_water::TileHandle> = None;
        let mut index = 0;
        for iz in 0..count[2] {
            let bz = origin[2].wrapping_add((iz as i32).wrapping_mul(step[2]));
            let z = f64::from(bz);
            for ix in 0..count[0] {
                let bx = origin[0].wrapping_add((ix as i32).wrapping_mul(step[0]));
                let raw = if use_pflood {
                    if !last_pf.as_ref().is_some_and(|t| t.contains(bx, bz)) {
                        last_pf = crate::pflood_water::tile_for_block(
                            seed,
                            self.mode,
                            self.version,
                            &generator,
                            bx,
                            bz,
                        );
                    }
                    let (sy, calm) = match &last_pf {
                        Some(tile) => tile.terrain_fields(bx, bz),
                        None => crate::pflood_water::terrain_fields(
                            seed,
                            self.mode,
                            self.version,
                            &generator,
                            bx,
                            bz,
                        ),
                    };
                    match self.field {
                        Field::Offset => (sy - 128.0) / 128.0,
                        Field::Calm => calm,
                        _ => 0.0,
                    }
                } else if use_pflood_biome {
                    if !last_pf.as_ref().is_some_and(|t| t.contains(bx, bz)) {
                        last_pf = crate::pflood_water::tile_for_block(
                            seed,
                            self.mode,
                            self.version,
                            &generator,
                            bx,
                            bz,
                        );
                    }
                    let raw = generator.field_column(self.field, f64::from(bx), z);
                    let hint = last_pf
                        .as_ref()
                        .and_then(|tile| tile.biome_override(&generator, bx, bz));
                    self.apply_biome_hint(raw, hint)
                } else if use_ab {
                    if !last_tile.as_ref().is_some_and(|t| t.contains(bx, bz)) {
                        last_tile = crate::ab_water::tile_for_block(
                            seed,
                            self.mode,
                            self.version,
                            &generator,
                            bx,
                            bz,
                        );
                    }
                    let (sy, calm) = match &last_tile {
                        Some(tile) => tile.terrain_fields(bx, bz),
                        None => crate::ab_water::terrain_fields(
                            seed,
                            self.mode,
                            self.version,
                            &generator,
                            bx,
                            bz,
                        ),
                    };
                    match self.field {
                        Field::Offset => (sy - 128.0) / 128.0,
                        Field::Calm => calm,
                        _ => 0.0,
                    }
                } else if use_ab_biome {
                    // В `fill` тайлы строим свободно, но кэшируем `TileHandle` на чанк.
                    if !last_tile.as_ref().is_some_and(|t| t.contains(bx, bz)) {
                        last_tile = crate::ab_water::tile_for_block(
                            seed,
                            self.mode,
                            self.version,
                            &generator,
                            bx,
                            bz,
                        );
                    }
                    let raw = generator.field_column(self.field, f64::from(bx), z);
                    let hint = last_tile
                        .as_ref()
                        .and_then(|tile| tile.biome_override(&generator, bx, bz));
                    self.apply_biome_hint(raw, hint)
                } else {
                    generator.field_column(self.field, f64::from(bx), z)
                };
                let value = clamp_to_range(raw, range);
                let end = index + count[1];
                out[index..end].fill(value);
                index = end;
            }
        }
    }
}

/// `{"type": "litospherity:lava_aquifer", "mode": "gameplay"|"scientific", "version": "v1-dev-w"}`
pub struct LavaAquiferDensityType;

impl DensityFunctionType for LavaAquiferDensityType {
    fn decode(&self, json: &str) -> Result<Arc<dyn DensityFunction>, String> {
        let fields = parse_object_strings(json)?;
        let (mode, version) = parse_mode_and_version(&fields, "litospherity:lava_aquifer")?;
        Ok(Arc::new(LavaAquiferDensity { mode, version }))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LavaAquiferDensity {
    pub mode: Mode,
    pub version: GenVersion,
}

impl DensityFunction for LavaAquiferDensity {
    fn range(&self) -> [f32; 2] {
        LAVA_AQUIFER_RANGE
    }

    fn varies_with_y(&self) -> bool {
        true
    }

    fn sample(&self, position: [i32; 3], seed: i64) -> f32 {
        let Ok(generator) = generator_for(seed, self.version, self.mode) else {
            return 0.0;
        };
        clamp_to_range(
            generator.lava_aquifer(
                i64::from(position[0]),
                i64::from(position[1]),
                i64::from(position[2]),
            ),
            LAVA_AQUIFER_RANGE,
        )
    }

    fn fill(
        &self,
        origin: [i32; 3],
        step: [i32; 3],
        count: [usize; 3],
        seed: i64,
        out: &mut [f32],
    ) {
        let total = count[0]
            .checked_mul(count[1])
            .and_then(|n| n.checked_mul(count[2]))
            .expect("litospherity:lava_aquifer fill volume overflow");
        assert!(
            out.len() >= total,
            "litospherity:lava_aquifer fill buffer too short: {} < {total}",
            out.len()
        );
        if total == 0 {
            return;
        }

        let Ok(generator) = generator_for(seed, self.version, self.mode) else {
            out[..total].fill(0.0);
            return;
        };

        let mut index = 0;
        for iz in 0..count[2] {
            let cz = i64::from(origin[2].wrapping_add((iz as i32).wrapping_mul(step[2])));
            for ix in 0..count[0] {
                let cx = i64::from(origin[0].wrapping_add((ix as i32).wrapping_mul(step[0])));
                for iy in 0..count[1] {
                    let cy = i64::from(origin[1].wrapping_add((iy as i32).wrapping_mul(step[1])));
                    out[index] =
                        clamp_to_range(generator.lava_aquifer(cx, cy, cz), LAVA_AQUIFER_RANGE);
                    index += 1;
                }
            }
        }
    }
}

/// Safe finite range for `litospherity:water_cave_buffer`.
///
/// The node is wired as `max(vanilla_final_density, buffer)`: outside the shell
/// it returns [`WATER_CAVE_BUFFER_OPEN`] (`-1e6`, exactly representable in
/// `f32` and the floor vanilla itself uses for pillars), inside it returns
/// [`WATER_CAVE_BUFFER_SOLID`]. Both values live in this range.
pub const WATER_CAVE_BUFFER_RANGE: [f32; 2] = [-1_000_000.0, 1.0];

/// Value returned outside the sealed shell: `max(old, OPEN)` leaves `old` intact.
pub const WATER_CAVE_BUFFER_OPEN: f32 = -1_000_000.0;

/// Value returned inside the sealed shell: `max(old, SOLID) >= 1.0` is solid.
pub const WATER_CAVE_BUFFER_SOLID: f32 = 1.0;

/// Shell depth below a wet column's bed, in blocks: `bed - 5 ..= bed`.
pub const WATER_CAVE_BUFFER_DEPTH: i32 = 6;

/// Horizontal radius in blocks (Euclidean) around a dry column whose wet
/// neighbours widen the shell up to the mirror (`level - 1`).
pub const WATER_CAVE_BUFFER_RADIUS: i32 = 3;

/// All rivers (water level `>= 63`) get the widened, gently sloping
/// cave ceiling out to [`WATER_CAVE_BUFFER_RIVER_RADIUS`] blocks from the
/// bank, so vanilla flooded caves cannot leave a thin 3–4 block dam between
/// the river and the cave.
pub const WATER_CAVE_BUFFER_RIVER_LEVEL_MIN: i32 = 63;

/// Horizontal reach (Euclidean, blocks) of the widened river buffer.
pub const WATER_CAVE_BUFFER_RIVER_RADIUS: i32 = 44;

/// A dry column only searches neighbours when `calm` is below this gate.
///
/// A dry column within [`WATER_CAVE_BUFFER_RADIUS`] blocks of a wet column has
/// `calm <= smoothstep(1.5, 6.0, 3.0) = 0.26` (gameplay) or
/// `smoothstep(2.0, 10.0, 3.0) = 0.043` (scientific); lake pads only lower it.
/// So `0.3` keeps every column that can have a wet neighbour in radius while
/// skipping the rest of the calm corridor.
pub const WATER_CAVE_BUFFER_CALM_GATE: f64 = 0.3;

const BAND_CACHE_SIZE: usize = 4096;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct BandKey {
    seed: i64,
    x: i32,
    z: i32,
    mode: u8,
}

#[derive(Clone, Copy, Debug)]
struct BandEntry {
    key: Option<BandKey>,
    band: Option<(i32, i32)>,
}

impl BandEntry {
    const EMPTY: Self = Self {
        key: None,
        band: None,
    };
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct CoarseRiverKey {
    seed: i64,
    gx: i32,
    gz: i32,
    mode: u8,
}

#[derive(Clone, Copy, Debug)]
struct NearestRiverInfo {
    rx: i32,
    rz: i32,
    bed: i32,
    depth: i32,
    bank_radius: f64,
    level: i32,
}

#[derive(Clone, Copy, Debug)]
struct CoarseRiverEntry {
    key: Option<CoarseRiverKey>,
    info: Option<NearestRiverInfo>,
}

impl CoarseRiverEntry {
    const EMPTY: Self = Self {
        key: None,
        info: None,
    };
}

thread_local! {
    static BAND_CACHE: std::cell::RefCell<Vec<BandEntry>> =
        const { std::cell::RefCell::new(Vec::new()) };
    static PHASE2_CACHE: std::cell::RefCell<Vec<CoarseRiverEntry>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

#[inline]
fn mode_tag(mode: Mode) -> u8 {
    match mode {
        Mode::Gameplay => 0,
        Mode::Scientific => 1,
    }
}

#[inline]
fn band_hash(key: BandKey) -> usize {
    let mut h = key.seed as u64;
    h ^= (key.x as u32 as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    h = h.rotate_left(27).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    h ^= (key.z as u32 as u64).wrapping_mul(0xC2B2_AE3D_27D4_EB4F);
    h = h.rotate_left(31) ^ (u64::from(key.mode) << 56);
    (h ^ (h >> 33)) as usize
}

#[inline]
fn coarse_hash(key: CoarseRiverKey) -> usize {
    band_hash(BandKey {
        seed: key.seed,
        x: key.gx,
        z: key.gz,
        mode: key.mode,
    })
}

/// A column the water feature fills: above the sea, or the sea-mouth river
/// (level 63, river only), mirroring `hmod/src/water.rs`.
#[inline]
fn is_wet_column(column: &WaterColumn) -> bool {
    column.level != WaterColumn::NONE
        && (column.level > crate::water::SEA_LEVEL
            || (column.level == crate::water::SEA_LEVEL && column.kind == SurfaceKind::River))
}

/// Logarithmic stone shell thickness below a water bed of depth `d` blocks.
#[inline]
pub(crate) fn shell_depth_for_water_depth(water_depth: i32) -> i32 {
    let d = f64::from(water_depth.max(0));
    (3.0 + 8.5 * (1.0 + 0.5 * d).ln()).round() as i32
}

/// Inclusive Y band `(lo, hi)` sealed to solid for `(x, z)`, or `None` when
/// the column is not part of the shell.
#[inline]
fn river_shell_depth(col: &WaterColumn) -> i32 {
    shell_depth_for_water_depth(col.level.saturating_sub(col.bed))
}

#[inline]
fn river_bank_radius(width: f64) -> f64 {
    (18.0 * (1.0 + 0.25 * width.max(1.0)).ln())
        .clamp(8.0, f64::from(WATER_CAVE_BUFFER_RIVER_RADIUS))
}

#[inline]
fn is_submerged_sea_column(col: &WaterColumn) -> bool {
    col.surface != WaterColumn::NONE && col.surface < crate::water::SEA_LEVEL
}

const VANILLA_WATER_SHIELD_MIN_Y: i32 = crate::water::SEA_LEVEL - 8;
const VANILLA_WATER_SHIELD_MAX_Y: i32 = crate::water::SEA_LEVEL + 1;

#[inline]
fn in_vanilla_water_shield_y(y: i32) -> bool {
    (VANILLA_WATER_SHIELD_MIN_Y..=VANILLA_WATER_SHIELD_MAX_Y).contains(&y)
}

/// Checks if a dry column at (x, z) is within the river bank radius (`info.bank_radius`,
/// the same width-scaled formula as the cave buffer) of a river with level > SEA_LEVEL,
/// and thus should be sealed in the shallow surface band (Y = 55..=64) to prevent vanilla Y=63 water.
fn is_dry_column_near_river(
    generator: &litho_core::Generator,
    seed: i64,
    x: i32,
    z: i32,
    mode: Mode,
) -> bool {
    // Fast O(1) check against the 8x8 coarse nearest-river cache first so dry chunks
    // far from rivers never pay for extra `water_column` calls.
    let Some(info) = cached_nearest_river(generator, seed, x, z, mode) else {
        return false;
    };
    if info.level <= crate::water::SEA_LEVEL {
        return false;
    }
    let dx = f64::from(x.saturating_sub(info.rx));
    let dz = f64::from(z.saturating_sub(info.rz));
    if dx.hypot(dz) > info.bank_radius {
        return false;
    }
    let column = generator.water_column(f64::from(x), f64::from(z));
    !is_wet_column(&column) && !is_submerged_sea_column(&column)
}

#[inline]
fn column_water_bed_and_depth(col: &WaterColumn) -> Option<(i32, i32)> {
    if is_wet_column(col) && col.bed != WaterColumn::NONE {
        return Some((col.bed, river_shell_depth(col)));
    }
    if is_submerged_sea_column(col) {
        let bed = if col.bed != WaterColumn::NONE {
            col.bed.min(col.surface)
        } else {
            col.surface
        };
        let water_depth = crate::water::SEA_LEVEL.saturating_sub(bed).max(1);
        return Some((bed, shell_depth_for_water_depth(water_depth)));
    }
    None
}

pub(crate) fn estimate_river_width(g: &litho_core::Generator, rx: i32, rz: i32) -> f64 {
    let (mut sx, mut sz) = (1_i32, 1_i32);
    for dir in [-1_i32, 1] {
        for k in 1..=8 {
            let c = g.water_column(f64::from(rx + dir * k * 3), f64::from(rz));
            if (is_wet_column(&c) || is_submerged_sea_column(&c)) && c.kind == SurfaceKind::River {
                sx += 3;
            } else {
                break;
            }
        }
    }
    for dir in [-1_i32, 1] {
        for k in 1..=8 {
            let c = g.water_column(f64::from(rx), f64::from(rz + dir * k * 3));
            if (is_wet_column(&c) || is_submerged_sea_column(&c)) && c.kind == SurfaceKind::River {
                sz += 3;
            } else {
                break;
            }
        }
    }
    f64::from(sx.min(sz))
}

/// [`estimate_river_width`] с активной гидрологией: при `AB_TEST_ACTIVE`
/// колонки берутся из единого бесшовного движка `ab_water` (те же клетки,
/// что видит игра), иначе — из старого генератора.
pub(crate) fn estimate_river_width_active(
    g: &litho_core::Generator,
    seed: i64,
    mode: Mode,
    version: GenVersion,
    rx: i32,
    rz: i32,
) -> f64 {
    if crate::pflood_water::PFLOOD_ACTIVE && version.is_w2() {
        let column =
            |x: i32, z: i32| crate::pflood_water::water_column_cell(seed, mode, version, g, x, z);
        let (mut sx, mut sz) = (1_i32, 1_i32);
        for dir in [-1_i32, 1] {
            for k in 1..=8 {
                let c = column(rx + dir * k * 3, rz);
                if (is_wet_column(&c) || is_submerged_sea_column(&c))
                    && c.kind == SurfaceKind::River
                {
                    sx += 3;
                } else {
                    break;
                }
            }
        }
        for dir in [-1_i32, 1] {
            for k in 1..=8 {
                let c = column(rx, rz + dir * k * 3);
                if (is_wet_column(&c) || is_submerged_sea_column(&c))
                    && c.kind == SurfaceKind::River
                {
                    sz += 3;
                } else {
                    break;
                }
            }
        }
        return f64::from(sx.min(sz));
    }
    if crate::ab_water::AB_TEST_ACTIVE && version.is_w2() {
        let column =
            |x: i32, z: i32| crate::ab_water::water_column_cell(seed, mode, version, g, x, z);
        let (mut sx, mut sz) = (1_i32, 1_i32);
        for dir in [-1_i32, 1] {
            for k in 1..=8 {
                let c = column(rx + dir * k * 3, rz);
                if (is_wet_column(&c) || is_submerged_sea_column(&c))
                    && c.kind == SurfaceKind::River
                {
                    sx += 3;
                } else {
                    break;
                }
            }
        }
        for dir in [-1_i32, 1] {
            for k in 1..=8 {
                let c = column(rx, rz + dir * k * 3);
                if (is_wet_column(&c) || is_submerged_sea_column(&c))
                    && c.kind == SurfaceKind::River
                {
                    sz += 3;
                } else {
                    break;
                }
            }
        }
        f64::from(sx.min(sz))
    } else {
        estimate_river_width(g, rx, rz)
    }
}

fn scan_nearest_river(
    generator: &litho_core::Generator,
    cx: i32,
    cz: i32,
) -> Option<NearestRiverInfo> {
    let mut nearest_dist2 = i32::MAX;
    let mut nearest_bed = i32::MIN;
    let mut nearest_depth = WATER_CAVE_BUFFER_DEPTH;
    let mut nearest_pos = (cx, cz);
    // Search slightly beyond max bank radius (44 + 4) so coarse 8x8 cell corners
    // never miss a river within bank_radius.
    let search_radius = WATER_CAVE_BUFFER_RIVER_RADIUS + 4;
    let step: i32 = 8;
    for dz in (-search_radius..=search_radius).step_by(step as usize) {
        for dx in (-search_radius..=search_radius).step_by(step as usize) {
            let dist2 = dx * dx + dz * dz;
            if dist2 > search_radius * search_radius {
                continue;
            }
            let (Some(nx), Some(nz)) = (cx.checked_add(dx), cz.checked_add(dz)) else {
                continue;
            };
            let neighbor = generator.water_column(f64::from(nx), f64::from(nz));
            let Some((bed, depth)) = column_water_bed_and_depth(&neighbor) else {
                continue;
            };
            let is_river = neighbor.kind == SurfaceKind::River
                && (is_submerged_sea_column(&neighbor)
                    || neighbor.level >= WATER_CAVE_BUFFER_RIVER_LEVEL_MIN);
            if !is_river {
                continue;
            }
            if dist2 < nearest_dist2 {
                nearest_dist2 = dist2;
                nearest_bed = bed;
                nearest_depth = depth;
                nearest_pos = (nx, nz);
            }
        }
    }
    if nearest_dist2 == i32::MAX {
        return None;
    }
    let width = estimate_river_width(generator, nearest_pos.0, nearest_pos.1);
    let river_col = generator.water_column(f64::from(nearest_pos.0), f64::from(nearest_pos.1));
    Some(NearestRiverInfo {
        rx: nearest_pos.0,
        rz: nearest_pos.1,
        bed: nearest_bed,
        depth: nearest_depth,
        bank_radius: river_bank_radius(width),
        level: river_col.level,
    })
}

fn cached_nearest_river(
    generator: &litho_core::Generator,
    seed: i64,
    x: i32,
    z: i32,
    mode: Mode,
) -> Option<NearestRiverInfo> {
    let gx = x >> 3;
    let gz = z >> 3;
    let key = CoarseRiverKey {
        seed,
        gx,
        gz,
        mode: mode_tag(mode),
    };
    let slot = coarse_hash(key) & (BAND_CACHE_SIZE - 1);
    let cached = PHASE2_CACHE.with(|cache| {
        let cache = cache.borrow();
        cache
            .get(slot)
            .filter(|entry| entry.key == Some(key))
            .map(|entry| entry.info)
    });
    if let Some(info) = cached {
        return info;
    }
    let cx = (gx << 3).wrapping_add(4);
    let cz = (gz << 3).wrapping_add(4);
    let info = scan_nearest_river(generator, cx, cz);
    PHASE2_CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        if cache.is_empty() {
            cache.resize(BAND_CACHE_SIZE, CoarseRiverEntry::EMPTY);
        }
        cache[slot] = CoarseRiverEntry {
            key: Some(key),
            info,
        };
    });
    info
}

fn water_cave_band_with_phase2(
    generator: &litho_core::Generator,
    x: i32,
    z: i32,
    nearest_river: impl FnOnce() -> Option<NearestRiverInfo>,
) -> Option<(i32, i32)> {
    let own = generator.water_column(f64::from(x), f64::from(z));
    if let Some((bed, depth)) = column_water_bed_and_depth(&own) {
        return Some((bed.saturating_sub(depth - 1), bed));
    }
    // Dry column: the shell only exists beside water. `calm` is 1.0 far from
    // wet channels and lakes, so this cheap gate skips the neighbour search.
    let calm = generator.field_column(Field::Calm, f64::from(x), f64::from(z));
    let run_p1 = !calm.is_nan() && calm < WATER_CAVE_BUFFER_CALM_GATE;
    let mut lo = i32::MAX;
    let mut hi = i32::MIN;
    // Phase 1: original narrow mirror shell (~3 blocks) over any wet neighbour.
    // This keeps the bank behaviour right beside the river unchanged.
    if run_p1 {
        for dz in -WATER_CAVE_BUFFER_RADIUS..=WATER_CAVE_BUFFER_RADIUS {
            for dx in -WATER_CAVE_BUFFER_RADIUS..=WATER_CAVE_BUFFER_RADIUS {
                let dist2 = dx * dx + dz * dz;
                if (dx == 0 && dz == 0)
                    || dist2 > WATER_CAVE_BUFFER_RADIUS * WATER_CAVE_BUFFER_RADIUS
                {
                    continue;
                }
                let (Some(nx), Some(nz)) = (x.checked_add(dx), z.checked_add(dz)) else {
                    continue;
                };
                let neighbor = generator.water_column(f64::from(nx), f64::from(nz));
                let Some((bed, depth)) = column_water_bed_and_depth(&neighbor) else {
                    continue;
                };
                let mirror = if is_wet_column(&neighbor) {
                    neighbor.level.saturating_sub(1)
                } else {
                    crate::water::SEA_LEVEL.saturating_sub(1)
                };
                lo = lo.min(bed.saturating_sub(depth - 1));
                hi = hi.max(mirror);
            }
        }
    }
    if lo <= hi {
        let top = if own.surface <= WATER_CAVE_BUFFER_RIVER_LEVEL_MIN + 9 {
            own.surface
        } else {
            hi.min(own.surface)
        };
        return Some((lo, top));
    }
    if own.surface < WATER_CAVE_BUFFER_RIVER_LEVEL_MIN - 2
        || own.surface > WATER_CAVE_BUFFER_RIVER_LEVEL_MIN + 9 + WATER_CAVE_BUFFER_RIVER_RADIUS
    {
        return None;
    }
    // Phase 2: extended reach (8..44 blocks, scaled logarithmically by river width)
    // for all rivers, backed by an 8x8 coarse grid cache.
    let info = nearest_river()?;
    let dx = f64::from(x.saturating_sub(info.rx));
    let dz = f64::from(z.saturating_sub(info.rz));
    let d = dx.hypot(dz);
    if d > info.bank_radius {
        return None;
    }
    let hi = own.surface;
    let full_shell_lo = info.bed.saturating_sub(info.depth - 1);
    let span = (info.bank_radius - 4.0).max(1.0);
    let t = ((d - 4.0) / span).clamp(0.0, 1.0);
    let target = own.surface.max(full_shell_lo);
    let t2 = t * t;
    let raised = (full_shell_lo as f64 + (target as f64 - full_shell_lo as f64) * t2) as i32;
    let lo = full_shell_lo.max(raised);
    if lo > hi {
        return None;
    }
    (hi >= lo).then_some((lo, hi))
}

/// Небуферизованный запрос полосы старого движка: только для тестов,
/// рабочий код идёт через [`cached_water_cave_band`] или активный `ab_water`.
#[cfg(test)]
fn water_cave_band(generator: &litho_core::Generator, x: i32, z: i32) -> Option<(i32, i32)> {
    water_cave_band_with_phase2(generator, x, z, || scan_nearest_river(generator, x, z))
}

/// Band with a thread-local direct-mapped 2D cache (mode is part of the key;
/// the cache is only consulted for the water-update version).
pub(crate) fn cached_water_cave_band(
    generator: &litho_core::Generator,
    seed: i64,
    x: i32,
    z: i32,
    mode: Mode,
) -> Option<(i32, i32)> {
    let key = BandKey {
        seed,
        x,
        z,
        mode: mode_tag(mode),
    };
    let slot = band_hash(key) & (BAND_CACHE_SIZE - 1);
    let cached = BAND_CACHE.with(|cache| {
        let cache = cache.borrow();
        cache
            .get(slot)
            .filter(|entry| entry.key == Some(key))
            .map(|entry| entry.band)
    });
    if let Some(band) = cached {
        return band;
    }
    let band = water_cave_band_with_phase2(generator, x, z, || {
        cached_nearest_river(generator, seed, x, z, mode)
    });
    BAND_CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        if cache.is_empty() {
            cache.resize(BAND_CACHE_SIZE, BandEntry::EMPTY);
        }
        cache[slot] = BandEntry {
            key: Some(key),
            band,
        };
    });
    band
}

/// [`cached_water_cave_band`] с активной гидрологией: при `AB_TEST_ACTIVE`
/// полоса пещер берётся из `ab_water` (глобальный кеш тайлов строится
/// по требованию), иначе — из старого кеша по старому генератору.
pub(crate) fn cached_water_cave_band_active(
    generator: &litho_core::Generator,
    seed: i64,
    mode: Mode,
    version: GenVersion,
    x: i32,
    z: i32,
) -> Option<(i32, i32)> {
    if crate::pflood_water::PFLOOD_ACTIVE && version.is_w2() {
        crate::pflood_water::cave_band(seed, mode, version, generator, x, z)
    } else if crate::ab_water::AB_TEST_ACTIVE && version.is_w2() {
        crate::ab_water::cave_band(seed, mode, version, generator, x, z)
    } else {
        cached_water_cave_band(generator, seed, x, z, mode)
    }
}

/// `{"type": "litospherity:water_cave_buffer", "mode": "gameplay"|"scientific", "version": "v1-dev-w"}`
pub struct WaterCaveBufferType;

impl DensityFunctionType for WaterCaveBufferType {
    fn decode(&self, json: &str) -> Result<Arc<dyn DensityFunction>, String> {
        let fields = parse_object_strings(json)?;
        let (mode, version) = parse_mode_and_version(&fields, "litospherity:water_cave_buffer")?;
        Ok(Arc::new(WaterCaveBuffer { mode, version }))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WaterCaveBuffer {
    pub mode: Mode,
    pub version: GenVersion,
}

impl WaterCaveBuffer {
    #[inline]
    fn value_in_band(band: Option<(i32, i32)>, y: i32) -> f32 {
        match band {
            Some((lo, hi)) if y >= lo && y <= hi => WATER_CAVE_BUFFER_SOLID,
            _ => WATER_CAVE_BUFFER_OPEN,
        }
    }
}

impl DensityFunction for WaterCaveBuffer {
    fn range(&self) -> [f32; 2] {
        WATER_CAVE_BUFFER_RANGE
    }

    fn varies_with_y(&self) -> bool {
        true
    }

    fn sample(&self, position: [i32; 3], seed: i64) -> f32 {
        if !self.version.is_water_update() {
            return WATER_CAVE_BUFFER_OPEN;
        }
        let Ok(generator) = generator_for(seed, self.version, self.mode) else {
            return WATER_CAVE_BUFFER_OPEN;
        };
        let x = position[0];
        let z = position[2];
        let y = position[1];
        if crate::pflood_water::PFLOOD_ACTIVE && self.version.is_w2() {
            let band =
                crate::pflood_water::cave_band_cached_only(seed, self.mode, self.version, x, z);
            return Self::value_in_band(band, y);
        }
        if crate::ab_water::AB_TEST_ACTIVE && self.version.is_w2() {
            let band = crate::ab_water::cave_band_cached_only(seed, self.mode, self.version, x, z);
            return Self::value_in_band(band, y);
        }

        // Check the regular water cave band first
        let band = cached_water_cave_band(generator.as_ref(), seed, x, z, self.mode);
        let band_value = Self::value_in_band(band, y);

        // If band already returns SOLID, use it
        if band_value == WATER_CAVE_BUFFER_SOLID {
            return band_value;
        }

        // Shield for dry columns near rivers: seal shallow band Y=55..=64
        // to prevent vanilla Y=63 water from spawning without sealing down to bedrock
        if in_vanilla_water_shield_y(y)
            && is_dry_column_near_river(generator.as_ref(), seed, x, z, self.mode)
        {
            return WATER_CAVE_BUFFER_SOLID;
        }

        WATER_CAVE_BUFFER_OPEN
    }

    fn fill(
        &self,
        origin: [i32; 3],
        step: [i32; 3],
        count: [usize; 3],
        seed: i64,
        out: &mut [f32],
    ) {
        let total = count[0]
            .checked_mul(count[1])
            .and_then(|n| n.checked_mul(count[2]))
            .expect("litospherity:water_cave_buffer fill volume overflow");
        assert!(
            out.len() >= total,
            "litospherity:water_cave_buffer fill buffer too short: {} < {total}",
            out.len()
        );
        if total == 0 {
            return;
        }
        if !self.version.is_water_update() {
            out[..total].fill(WATER_CAVE_BUFFER_OPEN);
            return;
        }
        let generator = generator_for(seed, self.version, self.mode).ok();

        let y_end = origin[1].wrapping_add(((count[1] - 1) as i32).wrapping_mul(step[1]));
        let (y_lo, y_hi) = if origin[1] <= y_end {
            (origin[1], y_end)
        } else {
            (y_end, origin[1])
        };
        let y_overlaps_shield =
            y_hi >= VANILLA_WATER_SHIELD_MIN_Y && y_lo <= VANILLA_WATER_SHIELD_MAX_Y;

        if crate::pflood_water::PFLOOD_ACTIVE && self.version.is_w2() {
            let mut last_tile: Option<crate::pflood_water::TileHandle> = None;
            let mut index = 0;
            for iz in 0..count[2] {
                let bz = origin[2].wrapping_add((iz as i32).wrapping_mul(step[2]));
                for ix in 0..count[0] {
                    let bx = origin[0].wrapping_add((ix as i32).wrapping_mul(step[0]));
                    let band = generator.as_deref().and_then(|g| {
                        if !last_tile.as_ref().is_some_and(|t| t.contains(bx, bz)) {
                            last_tile = crate::pflood_water::tile_for_block(
                                seed,
                                self.mode,
                                self.version,
                                g,
                                bx,
                                bz,
                            );
                        }
                        last_tile.as_ref().and_then(|tile| tile.cave_band(bx, bz))
                    });
                    let end = index + count[1];
                    match band {
                        None => out[index..end].fill(WATER_CAVE_BUFFER_OPEN),
                        Some((lo, hi)) => {
                            for (iy, value) in out[index..end].iter_mut().enumerate() {
                                let by = origin[1].wrapping_add((iy as i32).wrapping_mul(step[1]));
                                *value = Self::value_in_band(Some((lo, hi)), by);
                            }
                        }
                    }
                    index = end;
                }
            }
            return;
        }
        if crate::ab_water::AB_TEST_ACTIVE && self.version.is_w2() {
            let mut last_tile: Option<crate::ab_water::TileHandle> = None;
            let mut index = 0;
            for iz in 0..count[2] {
                let bz = origin[2].wrapping_add((iz as i32).wrapping_mul(step[2]));
                for ix in 0..count[0] {
                    let bx = origin[0].wrapping_add((ix as i32).wrapping_mul(step[0]));
                    let band = generator.as_deref().and_then(|g| {
                        if !last_tile.as_ref().is_some_and(|t| t.contains(bx, bz)) {
                            last_tile = crate::ab_water::tile_for_block(
                                seed,
                                self.mode,
                                self.version,
                                g,
                                bx,
                                bz,
                            );
                        }
                        last_tile.as_ref().and_then(|tile| tile.cave_band(bx, bz))
                    });
                    let end = index + count[1];
                    match band {
                        None => out[index..end].fill(WATER_CAVE_BUFFER_OPEN),
                        Some((lo, hi)) => {
                            for (iy, value) in out[index..end].iter_mut().enumerate() {
                                let by = origin[1].wrapping_add((iy as i32).wrapping_mul(step[1]));
                                *value = Self::value_in_band(Some((lo, hi)), by);
                            }
                        }
                    }
                    index = end;
                }
            }
            return;
        }
        // Buffer layout is strictly Y fastest, then X, then Z; the band is a 2D
        // property of the column, so it is resolved once per (x, z).
        let mut index = 0;
        for iz in 0..count[2] {
            let bz = origin[2].wrapping_add((iz as i32).wrapping_mul(step[2]));
            for ix in 0..count[0] {
                let bx = origin[0].wrapping_add((ix as i32).wrapping_mul(step[0]));
                let band = generator.as_deref().and_then(|generator| {
                    cached_water_cave_band(generator, seed, bx, bz, self.mode)
                });
                let end = index + count[1];

                // Check once per column if it needs the shallow vanilla water shield
                let needs_shield = y_overlaps_shield
                    && generator
                        .as_deref()
                        .is_some_and(|g| is_dry_column_near_river(g, seed, bx, bz, self.mode));

                match band {
                    None => {
                        if needs_shield {
                            for (iy, value) in out[index..end].iter_mut().enumerate() {
                                let by = origin[1].wrapping_add((iy as i32).wrapping_mul(step[1]));
                                *value = if in_vanilla_water_shield_y(by) {
                                    WATER_CAVE_BUFFER_SOLID
                                } else {
                                    WATER_CAVE_BUFFER_OPEN
                                };
                            }
                        } else {
                            out[index..end].fill(WATER_CAVE_BUFFER_OPEN);
                        }
                    }
                    Some((lo, hi)) => {
                        for (iy, value) in out[index..end].iter_mut().enumerate() {
                            let by = origin[1].wrapping_add((iy as i32).wrapping_mul(step[1]));
                            let band_value = Self::value_in_band(Some((lo, hi)), by);
                            *value = if band_value == WATER_CAVE_BUFFER_SOLID {
                                band_value
                            } else if needs_shield && in_vanilla_water_shield_y(by) {
                                WATER_CAVE_BUFFER_SOLID
                            } else {
                                WATER_CAVE_BUFFER_OPEN
                            };
                        }
                    }
                }
                index = end;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use litho_core::Generator;

    const PARITY_FIELDS: [Field; 9] = [
        Field::Continents,
        Field::Erosion,
        Field::Ridges,
        Field::Temperature,
        Field::Vegetation,
        Field::Offset,
        Field::Pv,
        Field::Factor,
        Field::Calm,
    ];

    #[test]
    fn decode_valid_and_invalid_configs() {
        let df = FieldDensityType
            .decode(r#"{"type":"litospherity:field","field":"offset","mode":"gameplay"}"#)
            .unwrap();
        assert_eq!(df.range(), field_range(Field::Offset));
        assert!(!df.varies_with_y());

        let lava = LavaAquiferDensityType
            .decode(
                r#"{"type":"litospherity:lava_aquifer","mode":"scientific","version":"v1-dev-w"}"#,
            )
            .unwrap();
        assert_eq!(lava.range(), LAVA_AQUIFER_RANGE);
        assert!(lava.varies_with_y());

        assert!(
            FieldDensityType
                .decode(r#"{"type":"litospherity:field","mode":"gameplay"}"#)
                .is_err()
        );
        assert!(
            FieldDensityType
                .decode(r#"{"type":"litospherity:field","field":"offset"}"#)
                .is_err()
        );
        assert!(
            FieldDensityType
                .decode(r#"{"type":"litospherity:field","field":"nope","mode":"gameplay"}"#)
                .is_err()
        );
        assert!(FieldDensityType.decode(r#"{"type":"litospherity:field","field":"offset","mode":"gameplay","version":"v1"}"#).is_err());
        assert!(
            LavaAquiferDensityType
                .decode(r#"{"type":"litospherity:lava_aquifer"}"#)
                .is_err()
        );
    }

    #[test]
    fn parity_5000_points_both_modes_bit_exact() {
        // Г4 DoD: bit-exact match against litho-core on 5,000 points in both modes,
        // and every value is finite and strictly inside declared `range()`.
        let seed = 42_i64;
        // 50 x 100 = 5,000 distinct columns spread across ~4000 blocks.
        let count = [50_usize, 2_usize, 100_usize];
        let origin = [-2000_i32, 64_i32, -4000_i32];
        let step = [80_i32, 32_i32, 80_i32];
        let total = count[0] * count[1] * count[2];
        let mut buf = vec![f32::NAN; total];

        for mode in [Mode::Gameplay, Mode::Scientific] {
            let direct = Generator::new(seed, mode, GenVersion::V1DevW).unwrap();
            for field in PARITY_FIELDS {
                let df = FieldDensity {
                    field,
                    mode,
                    version: GenVersion::V1DevW,
                };
                let [lo, hi] = df.range();
                buf.fill(f32::NAN);
                df.fill(origin, step, count, seed, &mut buf);

                let mut idx = 0;
                for iz in 0..count[2] {
                    let bz = origin[2] + (iz as i32) * step[2];
                    for ix in 0..count[0] {
                        let bx = origin[0] + (ix as i32) * step[0];
                        let expected =
                            to_f32(direct.field_column(field, f64::from(bx), f64::from(bz)));
                        assert!(
                            expected.is_finite() && expected >= lo && expected <= hi,
                            "field {:?} ({:?}) out of declared range [{lo}, {hi}]: {expected} at ({bx}, {bz})",
                            field,
                            mode,
                        );
                        // Spot-check sample() on every 50th column (100 points per field)
                        if (ix + iz) % 50 == 0 {
                            let s = df.sample([bx, 64, bz], seed);
                            assert_eq!(s.to_bits(), expected.to_bits());
                        }
                        for _iy in 0..count[1] {
                            assert_eq!(
                                buf[idx].to_bits(),
                                expected.to_bits(),
                                "bit mismatch for {:?} ({:?}) at ({bx}, {bz})",
                                field,
                                mode,
                            );
                            idx += 1;
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn water_cave_buffer_decode_valid_and_invalid_configs() {
        let df = WaterCaveBufferType
            .decode(
                r#"{"type":"litospherity:water_cave_buffer","mode":"gameplay","version":"v1-dev-w"}"#,
            )
            .unwrap();
        assert_eq!(df.range(), WATER_CAVE_BUFFER_RANGE);
        assert!(df.varies_with_y());
        for bad in [
            r#"{"type":"litospherity:water_cave_buffer"}"#,
            r#"{"type":"litospherity:water_cave_buffer","mode":"nope"}"#,
            r#"{"type":"litospherity:water_cave_buffer","mode":"gameplay","version":"v1"}"#,
            r#"{"type":"litospherity:water_cave_buffer","mode":"gameplay","version":"v9"}"#,
        ] {
            assert!(WaterCaveBufferType.decode(bad).is_err(), "{bad}");
        }
    }

    /// The water feature's known 1-block-plug suspension (seed 42, gameplay,
    /// v1-dev-w): a river at level 66 with its bed at 64.
    const RIVER: (i32, i32) = (-73, 133);

    #[test]
    fn water_cave_buffer_seals_shell_below_wet_bed_only() {
        let seed = 42_i64;
        let g = Generator::new(seed, Mode::Gameplay, GenVersion::V1DevW).unwrap();
        let c = g.water_column(f64::from(RIVER.0), f64::from(RIVER.1));
        assert!(is_wet_column(&c), "expected a wet river column, got {c:?}");
        let band = water_cave_band(&g, RIVER.0, RIVER.1).expect("wet column has a band");
        assert_eq!(band, (c.bed - (river_shell_depth(&c) - 1), c.bed));
        assert_eq!(band.1, 64, "shell tops out on the bed, not the water");
        let df = WaterCaveBuffer {
            mode: Mode::Gameplay,
            version: GenVersion::V1DevW,
        };
        for y in band.0..=band.1 {
            assert_eq!(
                df.sample([RIVER.0, y, RIVER.1], seed),
                WATER_CAVE_BUFFER_SOLID,
                "y={y}"
            );
        }
        // Deep caves below the shell and the water body above the bed stay open.
        assert_eq!(
            df.sample([RIVER.0, band.0 - 1, RIVER.1], seed),
            WATER_CAVE_BUFFER_OPEN
        );
        assert_eq!(
            df.sample([RIVER.0, c.level - 1, RIVER.1], seed),
            WATER_CAVE_BUFFER_OPEN
        );
        assert_eq!(
            df.sample([RIVER.0, band.1 + 1, RIVER.1], seed),
            WATER_CAVE_BUFFER_OPEN
        );
    }

    #[test]
    fn water_cave_buffer_dry_bank_seals_up_to_mirror() {
        let seed = 42_i64;
        let g = Generator::new(seed, Mode::Gameplay, GenVersion::V1DevW).unwrap();
        // Find a dry bank column next to the river whose band exists.
        let mut bank = None;
        for dz in -WATER_CAVE_BUFFER_RADIUS..=WATER_CAVE_BUFFER_RADIUS {
            for dx in -WATER_CAVE_BUFFER_RADIUS..=WATER_CAVE_BUFFER_RADIUS {
                let (x, z) = (RIVER.0 + dx, RIVER.1 + dz);
                let c = g.water_column(f64::from(x), f64::from(z));
                if is_wet_column(&c) {
                    continue;
                }
                if let Some(band) = water_cave_band(&g, x, z) {
                    bank = Some((x, z, c, band));
                    break;
                }
            }
            if bank.is_some() {
                break;
            }
        }
        let (x, z, own, band) = bank.expect("a dry bank column beside the river must be sealed");
        assert!(water_cave_band(&g, x, z).is_some());
        // Expected band from the wet neighbours in radius 3.
        let mut lo = i32::MAX;
        let mut hi = i32::MIN;
        for dz in -WATER_CAVE_BUFFER_RADIUS..=WATER_CAVE_BUFFER_RADIUS {
            for dx in -WATER_CAVE_BUFFER_RADIUS..=WATER_CAVE_BUFFER_RADIUS {
                if dx * dx + dz * dz > WATER_CAVE_BUFFER_RADIUS * WATER_CAVE_BUFFER_RADIUS {
                    continue;
                }
                let n = g.water_column(f64::from(x + dx), f64::from(z + dz));
                if is_wet_column(&n) {
                    lo = lo.min(n.bed - (river_shell_depth(&n) - 1));
                    hi = hi.max(n.level - 1);
                }
            }
        }
        assert!(lo <= hi);
        let exp_hi = if own.surface <= WATER_CAVE_BUFFER_RIVER_LEVEL_MIN + 9 {
            own.surface
        } else {
            hi.min(own.surface)
        };
        assert_eq!(band, (lo, exp_hi));
        assert!(band.1 <= own.surface, "must not seal air above the bank");
        assert!(
            band.1 >= 65 - 1,
            "mirror of the river is sealed on the bank"
        );

        let df = WaterCaveBuffer {
            mode: Mode::Gameplay,
            version: GenVersion::V1DevW,
        };
        for y in band.0..=band.1 {
            assert_eq!(df.sample([x, y, z], seed), WATER_CAVE_BUFFER_SOLID, "y={y}");
        }
        // Below the band: with the vanilla water shield, dry columns within 10 blocks
        // of rivers (level > SEA_LEVEL) are sealed down to Y=64 (SEA_LEVEL + 1).
        // Since this column is a dry bank near the river, check if band.0 - 1 <= 64.
        let below_band = band.0 - 1;
        let expected_below = if in_vanilla_water_shield_y(below_band) {
            WATER_CAVE_BUFFER_SOLID
        } else {
            WATER_CAVE_BUFFER_OPEN
        };
        assert_eq!(df.sample([x, below_band, z], seed), expected_below);
        assert_eq!(df.sample([x, band.1 + 1, z], seed), WATER_CAVE_BUFFER_OPEN);

        // A column far from any water (calm at the top of its ramp) has no band.
        let (fx, fz) = (RIVER.0 + 160, RIVER.1 + 160);
        assert!(
            g.field_column(Field::Calm, f64::from(fx), f64::from(fz))
                >= WATER_CAVE_BUFFER_CALM_GATE
        );
        assert_eq!(water_cave_band(&g, fx, fz), None);
        assert_eq!(df.sample([fx, 64, fz], seed), WATER_CAVE_BUFFER_OPEN);
    }

    #[test]
    fn vanilla_water_shield_at_known_river_point() {
        // Test the specific point mentioned: seed 42, (3633, -6374) near river (3633, -6362)
        // The dry column at (3633, -6374) is within 10 blocks of the river at (3633, -6362)
        // and should be sealed down to Y=64 to prevent vanilla Y=63 water.
        let seed = 42_i64;
        let g = Generator::new(seed, Mode::Gameplay, GenVersion::V1DevW).unwrap();

        let river_x = 3633;
        let river_z = -6362;
        let dry_x = 3633;
        let dry_z = -6374;

        // Verify the river column is our river (level > SEA_LEVEL, kind == River)
        let river_col = g.water_column(f64::from(river_x), f64::from(river_z));
        assert!(
            river_col.level > crate::water::SEA_LEVEL,
            "River should be above sea level"
        );
        assert_eq!(river_col.kind, SurfaceKind::River, "Should be a river");

        // Verify the dry column is dry
        let dry_col = g.water_column(f64::from(dry_x), f64::from(dry_z));
        assert!(!is_wet_column(&dry_col), "Dry column should not be wet");
        assert!(
            !is_submerged_sea_column(&dry_col),
            "Dry column should not be submerged sea"
        );

        let info = cached_nearest_river(&g, seed, dry_x, dry_z, Mode::Gameplay)
            .expect("nearest river exists");
        let dx = f64::from(dry_x.saturating_sub(info.rx));
        let dz = f64::from(dry_z.saturating_sub(info.rz));
        assert!(
            dx.hypot(dz) <= info.bank_radius,
            "Dry column should be within river bank radius"
        );

        // Test the shield: at Y=64 and below, should be SOLID
        let df = WaterCaveBuffer {
            mode: Mode::Gameplay,
            version: GenVersion::V1DevW,
        };

        // At Y=64 (SEA_LEVEL + 1) - should be SOLID due to shield
        assert_eq!(
            df.sample([dry_x, crate::water::SEA_LEVEL + 1, dry_z], seed),
            WATER_CAVE_BUFFER_SOLID
        );

        // At Y=63 (SEA_LEVEL) - should be SOLID due to shield
        assert_eq!(
            df.sample([dry_x, crate::water::SEA_LEVEL, dry_z], seed),
            WATER_CAVE_BUFFER_SOLID
        );

        // At Y=62 - should be SOLID due to shield
        assert_eq!(
            df.sample([dry_x, crate::water::SEA_LEVEL - 1, dry_z], seed),
            WATER_CAVE_BUFFER_SOLID
        );

        // At Y=65 (above SEA_LEVEL + 1) - should be OPEN (no band, no shield above 64)
        assert_eq!(
            df.sample([dry_x, crate::water::SEA_LEVEL + 2, dry_z], seed),
            WATER_CAVE_BUFFER_OPEN
        );
    }

    #[test]
    fn water_cave_buffer_fill_matches_sample_and_layout() {
        let seed = 42_i64;
        let mode = Mode::Gameplay;
        let df = WaterCaveBuffer {
            mode,
            version: GenVersion::V1DevW,
        };
        let [lo, hi] = df.range();
        // Unit steps covering the river and its banks; Y fastest, then X, then Z.
        let origin = [RIVER.0 - 3, 58, RIVER.1 - 4];
        let step = [1, 1, 1];
        let count = [8, 9, 9];
        let mut buf = vec![f32::NAN; count[0] * count[1] * count[2]];
        df.fill(origin, step, count, seed, &mut buf);
        let mut idx = 0;
        let mut solid = 0;
        for iz in 0..count[2] {
            let z = origin[2] + iz as i32 * step[2];
            for ix in 0..count[0] {
                let x = origin[0] + ix as i32 * step[0];
                for iy in 0..count[1] {
                    let y = origin[1] + iy as i32 * step[1];
                    let expected = df.sample([x, y, z], seed);
                    assert!(expected.is_finite() && expected >= lo && expected <= hi);
                    assert_eq!(buf[idx].to_bits(), expected.to_bits(), "({x},{y},{z})");
                    if expected == WATER_CAVE_BUFFER_SOLID {
                        solid += 1;
                    }
                    idx += 1;
                }
            }
        }
        assert!(
            solid > 0,
            "the river cell lattice must contain sealed cells"
        );

        // Non-unit strides keep the same layout.
        let origin = [RIVER.0 - 4, 56, RIVER.1 - 4];
        let step = [2, 2, 2];
        let count = [5, 6, 5];
        let mut buf = vec![f32::NAN; count[0] * count[1] * count[2]];
        df.fill(origin, step, count, seed, &mut buf);
        let mut idx = 0;
        for iz in 0..count[2] {
            let z = origin[2] + iz as i32 * step[2];
            for ix in 0..count[0] {
                let x = origin[0] + ix as i32 * step[0];
                for iy in 0..count[1] {
                    let y = origin[1] + iy as i32 * step[1];
                    assert_eq!(buf[idx], df.sample([x, y, z], seed), "({x},{y},{z})");
                    idx += 1;
                }
            }
        }

        // Zero-sized volumes are a no-op.
        df.fill(origin, step, [0, 5, 5], seed, &mut []);
        df.fill(origin, step, [5, 0, 5], seed, &mut []);
    }

    #[test]
    fn water_cave_buffer_is_open_before_water_update() {
        for version in [
            GenVersion::V0,
            GenVersion::V1,
            GenVersion::V1Dev,
            GenVersion::V1DevR2,
        ] {
            let df = WaterCaveBuffer {
                mode: Mode::Gameplay,
                version,
            };
            assert_eq!(
                df.sample([RIVER.0, 60, RIVER.1], 42),
                WATER_CAVE_BUFFER_OPEN,
                "{version:?}"
            );
            let mut buf = [f32::NAN; 12];
            df.fill([RIVER.0, 58, RIVER.1], [1, 1, 1], [1, 12, 1], 42, &mut buf);
            assert!(
                buf.iter().all(|v| *v == WATER_CAVE_BUFFER_OPEN),
                "{version:?}"
            );
        }
    }

    #[test]
    fn water_cave_buffer_cache_is_keyed_by_mode() {
        let seed = 42_i64;
        let gp = Generator::new(seed, Mode::Gameplay, GenVersion::V1DevW).unwrap();
        let sc = Generator::new(seed, Mode::Scientific, GenVersion::V1DevW).unwrap();
        let a = cached_water_cave_band(&gp, seed, RIVER.0, RIVER.1, Mode::Gameplay);
        let b = cached_water_cave_band(&sc, seed, RIVER.0, RIVER.1, Mode::Scientific);
        assert_eq!(a, water_cave_band(&gp, RIVER.0, RIVER.1));
        assert_eq!(b, water_cave_band(&sc, RIVER.0, RIVER.1));
        let key = BandKey {
            seed,
            x: RIVER.0,
            z: RIVER.1,
            mode: mode_tag(Mode::Scientific),
        };
        let slot = band_hash(key) & (BAND_CACHE_SIZE - 1);
        let stored = BAND_CACHE.with(|cache| cache.borrow()[slot].key);
        assert_eq!(stored, Some(key));
        // A cache hit repeats the stored band.
        assert_eq!(
            cached_water_cave_band(&sc, seed, RIVER.0, RIVER.1, Mode::Scientific),
            b
        );
    }

    #[test]
    #[ignore = "timing diagnostic, run with --ignored --nocapture"]
    fn bench_water_cave_buffer() {
        let seed = 42_i64;
        let mode = Mode::Gameplay;
        let df = WaterCaveBuffer {
            mode,
            version: GenVersion::V1DevW,
        };
        // Warm the generator cache (generator_for) but not the band cache.
        let g = Generator::new(seed, mode, GenVersion::V1DevW).unwrap();
        let _ = g.water_column(f64::from(RIVER.0), f64::from(RIVER.1));
        let run = |label: &str, origin: [i32; 3], step: [i32; 3], count: [usize; 3], n: usize| {
            let total = count[0] * count[1] * count[2];
            let mut buf = vec![0.0_f32; total];
            // Clear the TLS band cache so every run starts cold.
            BAND_CACHE.with(|cache| cache.borrow_mut().clear());
            for i in 0..n {
                let t0 = std::time::Instant::now();
                df.fill(origin, step, count, seed, &mut buf);
                let dt = t0.elapsed();
                let solid = buf
                    .iter()
                    .filter(|v| **v == WATER_CAVE_BUFFER_SOLID)
                    .count();
                println!(
                    "{label} run {i}: {:?} total ({} cells, {solid} solid) = {:.3} ms",
                    dt,
                    total,
                    dt.as_secs_f64() * 1e3
                );
            }
        };
        // Horizon router lattice: 4x8x4 steps, 5x5 columns x 65 y cells per chunk.
        let river_chunk = [-80, -64, 128];
        run("river lattice", river_chunk, [4, 8, 4], [5, 65, 5], 2);
        run(
            "river lattice (warm)",
            river_chunk,
            [4, 8, 4],
            [5, 65, 5],
            1,
        );
        // One-block resolution over the whole river chunk (worst case).
        run("river 1x1", river_chunk, [1, 1, 1], [16, 384, 16], 2);
        // Far from water.
        run("dry lattice", [1016, -64, 1016], [4, 8, 4], [5, 65, 5], 2);
        run("dry 1x1", [1024, -64, 1024], [1, 1, 1], [16, 384, 16], 2);
    }

    #[test]
    fn lava_aquifer_parity_sample_and_fill() {
        let seed = 42_i64;
        for mode in [Mode::Gameplay, Mode::Scientific] {
            let direct = Generator::new(seed, mode, GenVersion::V1DevW).unwrap();
            let df = LavaAquiferDensity {
                mode,
                version: GenVersion::V1DevW,
            };
            let [lo, hi] = df.range();
            let origin = [-8, -2, -8];
            let step = [2, 1, 2];
            let count = [8, 4, 8];
            let mut buf = vec![f32::NAN; 8 * 4 * 8];
            df.fill(origin, step, count, seed, &mut buf);

            let mut idx = 0;
            for iz in 0..count[2] {
                let cz = origin[2] + (iz as i32) * step[2];
                for ix in 0..count[0] {
                    let cx = origin[0] + (ix as i32) * step[0];
                    for iy in 0..count[1] {
                        let cy = origin[1] + (iy as i32) * step[1];
                        let expected = to_f32(direct.lava_aquifer(
                            i64::from(cx),
                            i64::from(cy),
                            i64::from(cz),
                        ));
                        assert!(expected.is_finite() && expected >= lo && expected <= hi);
                        assert_eq!(buf[idx].to_bits(), expected.to_bits());
                        assert_eq!(df.sample([cx, cy, cz], seed).to_bits(), expected.to_bits());
                        idx += 1;
                    }
                }
            }
        }
    }

    /// FNV-1a 64 по битам всех `f32` буфера — доказательство побитового
    /// совпадения вывода генератора «до» и «после» оптимизаций.
    fn fnv1a64_words(h: u64, words: &[f32]) -> u64 {
        let mut h = h;
        for w in words {
            for b in w.to_bits().to_le_bytes() {
                h = (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01B3);
            }
        }
        h
    }

    /// Замер реальной нагрузки Horizon: сетка 8×8 = 64 чанков, 8 полей на
    /// 4×8×4-латтисе (`step=[4,8,4]`, `count=[5,49,5]` gameplay /
    /// `[5,65,5]` scientific), сид 42, `V1DevW`. Хеш всех выданных `f32`
    /// не должен измениться ни на бит ни от одной оптимизации ядра.
    #[test]
    #[ignore = "timing diagnostic, run with --ignored --nocapture"]
    fn bench_chunk_fields_mt() {
        const FIELDS: [Field; 8] = [
            Field::Continents,
            Field::Erosion,
            Field::Ridges,
            Field::Pv,
            Field::Temperature,
            Field::Vegetation,
            Field::Offset,
            Field::Factor,
        ];
        const GRID: i32 = 8; // 8×8 чанков вокруг нуля
        const STEP: [i32; 3] = [4, 8, 4];
        const SEED: i64 = 42;
        let dfs = |mode: Mode| {
            FIELDS.map(|field| FieldDensity {
                field,
                mode,
                version: GenVersion::V1DevW,
            })
        };

        // Один чанк: 8 полей на латтисе чанка; возвращает FNV-хеш битов всех
        // выданных значений (порядок полей и буфера фиксирован).
        let chunk_hash = |mode: Mode, count_y: usize, cx: i32, cz: i32| -> u64 {
            let count = [5, count_y, 5];
            let total = 5 * count_y * 5;
            let mut buf = vec![0.0_f32; total];
            let mut h = 0xCBF2_9CE4_8422_2325_u64;
            for df in dfs(mode) {
                df.fill([cx * 16, -64, cz * 16], STEP, count, SEED, &mut buf);
                h = fnv1a64_words(h, &buf);
            }
            h
        };
        let chunks: Vec<(i32, i32)> = (0..GRID)
            .flat_map(|cz| (0..GRID).map(move |cx| (cx - GRID / 2, cz - GRID / 2)))
            .collect();

        // --- 1. Gameplay, 1 поток: холодный и тёплый прогон 64 чанков ---
        let mut cold_ms = 0.0_f64;
        let mut cold_hash = 0xCBF2_9CE4_8422_2325_u64;
        for &(cx, cz) in &chunks {
            let t = std::time::Instant::now();
            let h = chunk_hash(Mode::Gameplay, 49, cx, cz);
            cold_ms += t.elapsed().as_secs_f64() * 1e3;
            cold_hash = (cold_hash ^ h).wrapping_mul(0x0000_0100_0000_01B3);
        }
        let t = std::time::Instant::now();
        let mut warm_hash = 0xCBF2_9CE4_8422_2325_u64;
        for &(cx, cz) in &chunks {
            warm_hash = (warm_hash ^ chunk_hash(Mode::Gameplay, 49, cx, cz))
                .wrapping_mul(0x0000_0100_0000_01B3);
        }
        let warm_ms = t.elapsed().as_secs_f64() * 1e3;

        // --- 2/3. 8 потоков: 64 чанка распределены по 8 потокам разом ---
        let mt = |mode: Mode, count_y: usize, chunks: &[(i32, i32)]| -> (f64, u64) {
            const THREADS: usize = 8;
            let t = std::time::Instant::now();
            let results: Vec<Vec<(usize, u64)>> = std::thread::scope(|scope| {
                let handles: Vec<_> = (0..THREADS)
                    .map(|tid| {
                        scope.spawn(move || {
                            let mut out = Vec::new();
                            let mut k = tid;
                            while k < chunks.len() {
                                let (cx, cz) = chunks[k];
                                out.push((k, chunk_hash(mode, count_y, cx, cz)));
                                k += THREADS;
                            }
                            out
                        })
                    })
                    .collect();
                handles.into_iter().map(|h| h.join().unwrap()).collect()
            });
            let ms = t.elapsed().as_secs_f64() * 1e3;
            let mut hashes = vec![0_u64; chunks.len()];
            for part in results {
                for (k, h) in part {
                    hashes[k] = h;
                }
            }
            let mut h = 0xCBF2_9CE4_8422_2325_u64;
            for chunk in hashes {
                h = (h ^ chunk).wrapping_mul(0x0000_0100_0000_01B3);
            }
            (ms, h)
        };

        let (gp_mt_ms, gp_mt_hash) = mt(Mode::Gameplay, 49, &chunks);
        let (sc_mt_ms, sc_mt_hash) = mt(Mode::Scientific, 65, &chunks);

        let n = chunks.len() as f64;
        println!("=== bench_chunk_fields_mt: {n} chunks, 8 fields, seed {SEED}, V1DevW ===");
        println!(
            "gameplay 1t cold : {cold_ms:9.1} ms total, {:7.3} ms/chunk, fnv1a={cold_hash:016x}",
            cold_ms / n
        );
        println!(
            "gameplay 1t warm : {warm_ms:9.1} ms total, {:7.3} ms/chunk, fnv1a={warm_hash:016x}",
            warm_ms / n
        );
        println!(
            "gameplay 8t      : {gp_mt_ms:9.1} ms total, {:7.3} ms/chunk, fnv1a={gp_mt_hash:016x}",
            gp_mt_ms / n
        );
        println!(
            "scientific 8t    : {sc_mt_ms:9.1} ms total, {:7.3} ms/chunk, fnv1a={sc_mt_hash:016x}",
            sc_mt_ms / n
        );
        // Кэш не меняет ответ: холод, тепло и потоки обязаны совпасть побитово.
        assert_eq!(cold_hash, warm_hash, "gameplay cold == warm");
        assert_eq!(cold_hash, gp_mt_hash, "gameplay 1t == 8t");
    }
}
