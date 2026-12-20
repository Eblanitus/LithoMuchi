//! Horizon `DensityFunctionType` / `DensityFunction` implementations for
//! `litospherity:field` and `litospherity:lava_aquifer` (step Г4, I-1 `#18350`).

use std::sync::Arc;

use litho_core::{Field, GenVersion, Mode, to_f32};
use mod_api::{DensityFunction, DensityFunctionType};

use crate::json::parse_object_strings;
use crate::registry::{generator_for, record_density_chunk};

/// Default generator version for `.hmod` worlds (PLAN-HORIZON-PORT, Д-146).
pub const DEFAULT_VERSION: GenVersion = GenVersion::V1DevW;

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
        if cx1.saturating_sub(cx0) <= 4 && cz1.saturating_sub(cz0) <= 4 {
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
        // Because all column fields are Y-invariant, evaluate litho-core once per (x, z).
        let mut index = 0;
        for iz in 0..count[2] {
            let bz = origin[2].wrapping_add((iz as i32).wrapping_mul(step[2]));
            let z = f64::from(bz);
            for ix in 0..count[0] {
                let bx = origin[0].wrapping_add((ix as i32).wrapping_mul(step[0]));
                let value =
                    clamp_to_range(generator.field_column(self.field, f64::from(bx), z), range);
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
}
