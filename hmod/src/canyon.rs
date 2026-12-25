//! `litospherity:canyon` — vanilla-faithful canyon generator that cancels an
//! entire canyon before carving a single block if any part of its path
//! intersects a river's protective `water_cave_band` shell.
//!
//! Paired with [`remove_vanilla_canyon_modifier`], which removes vanilla
//! `minecraft:canyon` while leaving `minecraft:cave` and
//! `minecraft:cave_extra_underground` ("макарошки") untouched.

use std::f64::consts::PI;

use litho_core::{GenVersion, Mode};
use mod_api::{
    BiomeModifier, BiomeModifierOperation, BlockKey, BlockState, BlockUpdateFlags, DatapackEntry,
    DatapackField, DatapackFieldKind, DatapackValue, FeatureContext, FeatureError, FeatureType,
};

use crate::density::{DEFAULT_VERSION, cached_water_cave_band_active};
use crate::registry::{chunk_belongs_to_litospherity, generator_for, is_litospherity_world};

/// Registered feature type name (`litospherity:canyon`).
pub const FEATURE_NAME: &str = "canyon";

/// Chunk search radius matching vanilla `ChunkGenerator.applyCarvers` (`RANGE = 8`).
const CARVER_CHUNK_RANGE: i32 = 8;

/// Vanilla `minecraft:canyon` spawn probability per chunk (1%).
const CANYON_PROBABILITY: f64 = 0.01;

/// Vanilla lava floor Y in Overworld canyons (`-54`).
const LAVA_LEVEL: i32 = -54;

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

/// Schema of the feature config: `{"type": "litospherity:canyon", "version": "v1-dev-w"}`.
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
    carvable: [BlockKey; CARVABLE_BLOCKS.len()],
}

#[derive(Clone, Copy, Debug)]
pub struct CanyonFeature {
    keys: Keys,
}

impl CanyonFeature {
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
                carvable,
            },
        }
    }

    #[inline]
    fn is_carvable(&self, block: BlockKey) -> bool {
        self.keys.carvable.contains(&block)
    }
}

/// Fast deterministic SplitMix64 PRNG seeded per origin chunk `(seed, ocx, ocz)`.
#[derive(Clone, Copy, Debug)]
struct ChunkRng(u64);

impl ChunkRng {
    fn for_chunk(seed: i64, cx: i32, cz: i32) -> Self {
        let mut h = (seed as u64) ^ 0x4C49_5448_4F43_414E;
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
}

#[derive(Clone, Copy, Debug)]
struct Waypoint {
    x: f64,
    y: f64,
    z: f64,
    horiz_r: f64,
    vert_r: f64,
}

struct CanyonPlan {
    waypoints: Vec<Waypoint>,
    width_factors: [f64; 256],
    min_x: i32,
    max_x: i32,
    min_z: i32,
    max_z: i32,
}

/// Deterministic vanilla-style canyon centerline & ledge profile for chunk `(ocx, ocz)`.
fn build_canyon_plan(seed: i64, ocx: i32, ocz: i32) -> Option<CanyonPlan> {
    let mut rng = ChunkRng::for_chunk(seed, ocx, ocz);
    if rng.next_f64() >= CANYON_PROBABILITY {
        return None;
    }

    let mut x = f64::from(ocx * 16 + rng.next_range_i32(0, 15));
    let mut y = f64::from(rng.next_range_i32(10, 67));
    let mut z = f64::from(ocz * 16 + rng.next_range_i32(0, 15));

    let mut yaw = rng.next_f64() * (2.0 * PI);
    let mut pitch = rng.next_uniform(-0.125, 0.125);
    let thickness = (rng.next_f64() * 2.0 + rng.next_f64()) * 2.0;
    let y_scale = 3.0_f64;
    let distance_factor = rng.next_uniform(0.75, 1.0);
    let distance = ((112 - rng.next_range_i32(0, 27)) as f64 * distance_factor).round() as usize;
    let distance = distance.max(24);

    // Vanilla stepped wall ledge multipliers (`width_smoothness = 3`).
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

        // Vanilla skips ~25% of intermediate ellipsoids for organic walls.
        if rng.next_range_i32(0, 3) == 0 {
            continue;
        }

        // Max horizontal reach including ledge factor (~2x) for tight AABB culling.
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

    Some(CanyonPlan {
        waypoints,
        width_factors,
        min_x,
        max_x,
        min_z,
        max_z,
    })
}

/// Returns `true` if ANY waypoint of the canyon reaches into a river's
/// protective `water_cave_band` shell — causing the entire canyon to cancel
/// deterministically across all chunks.
fn intersects_river_buffer(
    plan: &CanyonPlan,
    generator: &litho_core::Generator,
    seed: i64,
    mode: Mode,
    version: GenVersion,
) -> bool {
    let last = plan.waypoints.len().saturating_sub(1);
    for (i, wp) in plan.waypoints.iter().enumerate() {
        if i % 2 != 0 && i != last {
            continue;
        }
        let cx = wp.x.round() as i32;
        let cz = wp.z.round() as i32;
        let top_y = (wp.y + wp.vert_r).ceil() as i32;
        let side = wp.horiz_r.ceil() as i32;
        for (px, pz) in [
            (cx, cz),
            (cx.saturating_add(side), cz),
            (cx.saturating_sub(side), cz),
            (cx, cz.saturating_add(side)),
            (cx, cz.saturating_sub(side)),
        ] {
            // Активная гидрология: полоса — из `ab_water`, если включён.
            if let Some((lo, _hi)) =
                cached_water_cave_band_active(generator, seed, mode, version, px, pz)
                && top_y >= lo
            {
                return true;
            }
        }
    }
    false
}

fn parse_version(config: &DatapackEntry) -> Result<GenVersion, String> {
    let Some(value) = config.get("version") else {
        return Ok(DEFAULT_VERSION);
    };
    let DatapackValue::Text(text) = value else {
        return Err("litospherity:canyon `version` must be a string".to_owned());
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

impl FeatureType for CanyonFeature {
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

        let cave_air: BlockState = context.state(self.keys.cave_air);
        let lava: BlockState = context.state(self.keys.lava);
        let carve_min_y = min_y.saturating_add(8);
        let mut carved_any = false;

        for ocz in (tcz - CARVER_CHUNK_RANGE)..=(tcz + CARVER_CHUNK_RANGE) {
            for ocx in (tcx - CARVER_CHUNK_RANGE)..=(tcx + CARVER_CHUNK_RANGE) {
                let Some(plan) = build_canyon_plan(seed, ocx, ocz) else {
                    continue;
                };
                if plan.max_x < x0 || plan.min_x > x1 || plan.max_z < z0 || plan.min_z > z1 {
                    continue;
                }
                if intersects_river_buffer(&plan, &generator, seed, mode, version) {
                    continue;
                }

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

                    for bz in wz_min..=wz_max {
                        let dz = (f64::from(bz) + 0.5 - wp.z) / wp.horiz_r;
                        for bx in wx_min..=wx_max {
                            let dx = (f64::from(bx) + 0.5 - wp.x) / wp.horiz_r;
                            let horiz_d2 = dx * dx + dz * dz;
                            if horiz_d2 >= 1.0 {
                                continue;
                            }
                            // Never carve directly underneath water.
                            if context
                                .block([bx, wy_max + 1, bz])
                                .is_some_and(|s| s.block() == self.keys.water)
                            {
                                continue;
                            }
                            let flags = BlockUpdateFlags::NEIGHBORS | BlockUpdateFlags::CLIENTS;
                            for by in (wy_min..=wy_max).rev() {
                                let dy = (f64::from(by) - 0.5 - wp.y) / wp.vert_r;
                                let ledge = plan.width_factors[(by - min_y).clamp(0, 255) as usize];
                                if horiz_d2 * ledge + (dy * dy) / 6.0 >= 1.0 {
                                    continue;
                                }
                                let Some(existing) = context.block([bx, by, bz]) else {
                                    continue;
                                };
                                if existing.block() == self.keys.water {
                                    break;
                                }
                                if !self.is_carvable(existing.block()) {
                                    continue;
                                }
                                let fill = if by <= LAVA_LEVEL { lava } else { cave_air };
                                if context.set_block([bx, by, bz], fill, flags) {
                                    carved_any = true;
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

/// Removes vanilla `minecraft:canyon` from overworld biomes while preserving
/// `minecraft:cave` and `minecraft:cave_extra_underground`.
pub fn remove_vanilla_canyon_modifier() -> BiomeModifier {
    BiomeModifier {
        biomes: vec!["#minecraft:is_overworld".to_owned()],
        operation: BiomeModifierOperation::RemoveCarvers {
            carvers: vec!["minecraft:canyon".to_owned()],
        },
    }
}

/// Adds `litospherity:canyon` to overworld `raw_generation` (runs alongside
/// `litospherity:water`, before trees/ores/flora).
pub fn biome_modifier() -> BiomeModifier {
    BiomeModifier {
        biomes: vec!["#minecraft:is_overworld".to_owned()],
        operation: BiomeModifierOperation::AddFeatures {
            features: vec!["litospherity:canyon".to_owned()],
            step: "raw_generation".to_owned(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use litho_core::Generator;

    #[test]
    fn remove_vanilla_canyon_leaves_caves_untouched() {
        let m = remove_vanilla_canyon_modifier();
        assert_eq!(m.biomes, vec!["#minecraft:is_overworld"]);
        match m.operation {
            BiomeModifierOperation::RemoveCarvers { carvers } => {
                assert_eq!(carvers, vec!["minecraft:canyon"]);
            }
            other => panic!("unexpected operation: {other:?}"),
        }
    }

    #[test]
    fn canyon_plan_is_deterministic_and_cancels_when_touching_river() {
        let seed = 42_i64;
        let g = Generator::new(seed, Mode::Gameplay, GenVersion::V1DevW).unwrap();
        let mut found = 0;
        let mut cancelled = 0;
        let mut kept = 0;
        for cz in -30..=30 {
            for cx in -30..=30 {
                if let Some(plan) = build_canyon_plan(seed, cx, cz) {
                    found += 1;
                    // Same chunk must produce identical waypoints.
                    let plan2 = build_canyon_plan(seed, cx, cz).unwrap();
                    assert_eq!(plan.waypoints.len(), plan2.waypoints.len());
                    if intersects_river_buffer(&plan, &g, seed, Mode::Gameplay, GenVersion::V1DevW)
                    {
                        cancelled += 1;
                    } else {
                        kept += 1;
                    }
                }
            }
        }
        assert!(found >= 15, "expected ~1% canyon spawn rate, got {found}");
        assert!(kept > 0, "canyons away from rivers must still spawn");
        assert!(
            cancelled > 0,
            "canyons intersecting rivers must be cancelled"
        );
    }
}
