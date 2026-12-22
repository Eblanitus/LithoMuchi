//! Реальный рельеф ванильного генератора 26.3 для `v1-dev-w` (`gameplay`):
//! `offset/factor/jaggedness/calm` из ядра + ванильный `old_blended_noise`,
//! `minecraft:jagged`, слайды и 4×8 интерполяция из `final_density.json`.
//! Пещеры (`cave_layer`, `noodle`, `pillars`, …) и `beardifier` игнорируются:
//! для поверхности они не нужны.

use horizon_core::density::{BlendedNoise, DensitySampler, LerpSampler, SamplerContext};
use horizon_core::noise::{Noise, NoiseStack, NormalNoise};
use horizon_core::random::{PositionalRandom, RandomSource, XoroshiroRandom};
use litho_core::{Field, Generator};

pub const MIN_Y: i32 = -64;
pub const MAX_Y: i32 = 319;

/// Ячейка `minecraft:interpolated` из `final_density.json`.
const CELL_XZ: i32 = 4;
const CELL_Y: i32 = 8;
/// Уровней по Y на латтисе: от -64 до 320 включительно.
const Y_LEVELS: usize = 49;

/// Ванильные шумы поверхности, скомпилированные из мирового сида.
#[derive(Clone, Debug)]
pub struct VanillaTerrain {
    blended: LerpSampler,
    jagged: NoiseStack,
}

impl VanillaTerrain {
    pub fn new(seed: i64) -> Result<Self, String> {
        let factory = XoroshiroRandom::new(seed).fork_positional();
        let blended = BlendedNoise {
            xz_scale: 0.25,
            y_scale: 0.125,
            xz_factor: 80.0,
            y_factor: 160.0,
            smear_scale_multiplier: 8.0,
        }
        .compile(&mut factory.from_hash_of("minecraft:terrain"))
        .map_err(|e| format!("minecraft:terrain: {e}"))?;

        let mut jagged_builder = NormalNoise::builder();
        jagged_builder
            .set_base_amplitude(1.0383104856073737)
            .set_base_octave(-16)
            .set_octave_count(16)
            .map_err(|e| format!("minecraft:jagged: {e}"))?;
        let jagged = jagged_builder
            .build()
            .map_err(|e| format!("minecraft:jagged: {e}"))?
            .create(&mut factory.from_hash_of("minecraft:jagged"))
            .map_err(|e| format!("minecraft:jagged: {e}"))?;

        Ok(Self { blended, jagged })
    }

    /// Верхний твёрдый блок колонки (`плотность > 0`), от 319 вниз до -64.
    pub fn real_surface_y(&self, generator: &Generator, x: i32, z: i32) -> i32 {
        let x0 = x.div_euclid(CELL_XZ) * CELL_XZ;
        let z0 = z.div_euclid(CELL_XZ) * CELL_XZ;
        let corners = [
            (x0, z0),
            (x0 + CELL_XZ, z0),
            (x0, z0 + CELL_XZ),
            (x0 + CELL_XZ, z0 + CELL_XZ),
        ];
        let mut raw = [[0.0_f32; Y_LEVELS]; 4];
        let mut ctx = SamplerContext::default();
        for (index, &(cx, cz)) in corners.iter().enumerate() {
            let fields = self.lattice_fields(generator, cx, cz);
            for iy in 0..Y_LEVELS {
                let y = MIN_Y + iy as i32 * CELL_Y;
                raw[index][iy] = self.raw_corner(&mut ctx, cx, y, cz, &fields);
            }
        }
        let outer = self.outer_fields(generator, x, z);
        let rem_x = x.rem_euclid(CELL_XZ);
        let rem_z = z.rem_euclid(CELL_XZ);
        let alpha_x = rem_x as f32 / CELL_XZ as f32;
        let alpha_z = rem_z as f32 / CELL_XZ as f32;
        for y in (MIN_Y..=MAX_Y).rev() {
            let rem_y = y.rem_euclid(CELL_Y);
            let iy0 = ((y - rem_y - MIN_Y) / CELL_Y) as usize;
            let iy1 = iy0 + 1;
            let c = [
                raw[0][iy0],
                raw[0][iy1],
                raw[1][iy0],
                raw[1][iy1],
                raw[2][iy0],
                raw[2][iy1],
                raw[3][iy0],
                raw[3][iy1],
            ];
            let alpha_y = rem_y as f32 / CELL_Y as f32;
            let value = interpolate_corners(c, alpha_x, alpha_y, alpha_z);
            if self.final_density(value, &outer, y) > 0.0 {
                return y;
            }
        }
        MIN_Y
    }

    /// Пакетный проход по прямоугольной сетке: `nx × nz` колонок с шагом
    /// `step`, начиная с `(x0, z0)`, строками по Z. Углы 4×8 ячеек
    /// переиспользуются между колонками.
    pub fn surface_rect(
        &self,
        generator: &Generator,
        x0: i32,
        z0: i32,
        nx: usize,
        nz: usize,
        step: i32,
    ) -> Vec<i32> {
        if nx == 0 || nz == 0 {
            return Vec::new();
        }
        let step = step.max(1);
        let x_min = x0;
        let x_max = x0 + (nx as i32 - 1) * step;
        let z_min = z0;
        let z_max = z0 + (nz as i32 - 1) * step;
        let lx_min = x_min.div_euclid(CELL_XZ) * CELL_XZ;
        let lx_max = x_max.div_euclid(CELL_XZ) * CELL_XZ + CELL_XZ;
        let lz_min = z_min.div_euclid(CELL_XZ) * CELL_XZ;
        let lz_max = z_max.div_euclid(CELL_XZ) * CELL_XZ + CELL_XZ;
        let nlx = ((lx_max - lx_min) / CELL_XZ + 1) as usize;
        let nlz = ((lz_max - lz_min) / CELL_XZ + 1) as usize;
        let mut raw = vec![0.0_f32; nlx * nlz * Y_LEVELS];
        let mut ctx = SamplerContext::default();
        for iz in 0..nlz {
            let cz = lz_min + iz as i32 * CELL_XZ;
            for ix in 0..nlx {
                let cx = lx_min + ix as i32 * CELL_XZ;
                let fields = self.lattice_fields(generator, cx, cz);
                let base = (iz * nlx + ix) * Y_LEVELS;
                for iy in 0..Y_LEVELS {
                    let y = MIN_Y + iy as i32 * CELL_Y;
                    raw[base + iy] = self.raw_corner(&mut ctx, cx, y, cz, &fields);
                }
            }
        }
        let mut out = vec![MIN_Y; nx * nz];
        for gz in 0..nz {
            let z = z0 + gz as i32 * step;
            let rem_z = z.rem_euclid(CELL_XZ);
            let lz0 = ((z - rem_z - lz_min) / CELL_XZ) as usize;
            let alpha_z = rem_z as f32 / CELL_XZ as f32;
            for gx in 0..nx {
                let x = x0 + gx as i32 * step;
                let rem_x = x.rem_euclid(CELL_XZ);
                let lx0 = ((x - rem_x - lx_min) / CELL_XZ) as usize;
                let alpha_x = rem_x as f32 / CELL_XZ as f32;
                let outer = self.outer_fields(generator, x, z);
                let cols = [
                    (lz0 * nlx + lx0) * Y_LEVELS,
                    (lz0 * nlx + lx0 + 1) * Y_LEVELS,
                    ((lz0 + 1) * nlx + lx0) * Y_LEVELS,
                    ((lz0 + 1) * nlx + lx0 + 1) * Y_LEVELS,
                ];
                let mut surface = MIN_Y;
                for y in (MIN_Y..=MAX_Y).rev() {
                    let rem_y = y.rem_euclid(CELL_Y);
                    let iy0 = ((y - rem_y - MIN_Y) / CELL_Y) as usize;
                    let iy1 = iy0 + 1;
                    let c = [
                        raw[cols[0] + iy0],
                        raw[cols[0] + iy1],
                        raw[cols[1] + iy0],
                        raw[cols[1] + iy1],
                        raw[cols[2] + iy0],
                        raw[cols[2] + iy1],
                        raw[cols[3] + iy0],
                        raw[cols[3] + iy1],
                    ];
                    let alpha_y = rem_y as f32 / CELL_Y as f32;
                    let value = interpolate_corners(c, alpha_x, alpha_y, alpha_z);
                    if self.final_density(value, &outer, y) > 0.0 {
                        surface = y;
                        break;
                    }
                }
                out[gz * nx + gx] = surface;
            }
        }
        out
    }

    fn lattice_fields(&self, generator: &Generator, x: i32, z: i32) -> LatticeFields {
        let continents = field_f32(generator, Field::Continents, x, z, -2.0, 2.0);
        let erosion = field_f32(generator, Field::Erosion, x, z, -2.0, 2.0);
        let ridges = field_f32(generator, Field::Ridges, x, z, -2.0, 2.0);
        let ridges_folded = field_f32(generator, Field::Pv, x, z, -2.0, 2.0);
        let jaggedness = eval_jaggedness(continents, erosion, ridges, ridges_folded);
        let jagged_noise = half_negative(self.jagged.get3(
            x as f64 * 1500.0,
            0.0,
            z as f64 * 1500.0,
        ));
        LatticeFields {
            offset: field_f32(generator, Field::Offset, x, z, -4.0, 4.0),
            factor: field_f32(generator, Field::Factor, x, z, 0.0, 16.0),
            calm: field_f32(generator, Field::Calm, x, z, 0.0, 1.0),
            jaggedness,
            jagged_noise,
        }
    }

    fn outer_fields(&self, generator: &Generator, x: i32, z: i32) -> OuterFields {
        let calm = field_f32(generator, Field::Calm, x, z, 0.0, 1.0);
        let offset = if calm < 1.0 {
            field_f32(generator, Field::Offset, x, z, -4.0, 4.0)
        } else {
            0.0
        };
        OuterFields { calm, offset }
    }

    /// Значение `sloped_cheese`, обёрнутое слайдами и `* 0.64`, но ДО
    /// интерполяции и `squeeze` (латтис `minecraft:interpolated`).
    fn raw_corner(
        &self,
        ctx: &mut SamplerContext,
        x: i32,
        y: i32,
        z: i32,
        fields: &LatticeFields,
    ) -> f32 {
        let depth = gradient_y(y, -64, 320, 1.5, -1.5) + fields.offset;
        let jagged_term = fields.jaggedness * fields.jagged_noise;
        let sloped = 4.0
            * quarter_negative((depth + jagged_term) * fields.factor)
            + fields.calm * self.blended_value(ctx, x, y, z);
        let lower = gradient_y(y, -64, -40, 0.0, 1.0);
        let upper = gradient_y(y, 240, 256, 1.0, 0.0);
        let inner = interp_alpha(upper, -0.078125, sloped);
        let outer = interp_alpha(lower, 0.1171875, inner);
        outer * 0.64
    }

    fn blended_value(&self, ctx: &mut SamplerContext, x: i32, y: i32, z: i32) -> f32 {
        self.blended
            .sample_value(ctx, [x, y, z])
            .expect("blended noise sample")
    }

    fn final_density(&self, raw_interpolated: f32, outer: &OuterFields, y: i32) -> f32 {
        let squeezed = squeeze(raw_interpolated);
        if outer.calm >= 0.0 && outer.calm < 1.0 {
            let g = outer.offset + gradient_y(y, -64, 448, 1.50390625, -2.49609375);
            if g >= -64.0 && g < 0.02734375 {
                let first = clamp_f32(4.0 * g, -1.0, 1.0);
                return interp_alpha(outer.calm, first, squeezed);
            }
        }
        squeezed
    }
}

struct LatticeFields {
    offset: f32,
    factor: f32,
    calm: f32,
    jaggedness: f32,
    jagged_noise: f32,
}

struct OuterFields {
    calm: f32,
    offset: f32,
}

fn field_f32(generator: &Generator, field: Field, x: i32, z: i32, lo: f32, hi: f32) -> f32 {
    let value = generator.field_column(field, x as f64, z as f64);
    let value = if value.is_finite() { value as f32 } else { 0.0 };
    clamp_f32(value, lo, hi)
}

fn clamp_f32(value: f32, min: f32, max: f32) -> f32 {
    if value < min { min } else { value.min(max) }
}

fn gradient_y(coordinate: i32, from: i32, to: i32, from_value: f32, to_value: f32) -> f32 {
    let period = to.wrapping_sub(from);
    let factor = (to_value - from_value) / period as f32;
    let distance = coordinate
        .clamp(from.min(to), from.max(to))
        .wrapping_sub(from);
    from_value + distance as f32 * factor
}

fn interp_alpha(alpha: f32, first: f32, second: f32) -> f32 {
    if alpha == 0.0 {
        first
    } else if alpha == 1.0 {
        second
    } else {
        first + alpha * (second - first)
    }
}

fn lerp_f32(alpha: f32, first: f32, second: f32) -> f32 {
    first + alpha * (second - first)
}

fn quarter_negative(value: f32) -> f32 {
    if value > 0.0 { value } else { value * 0.25 }
}

fn half_negative(value: f32) -> f32 {
    if value > 0.0 { value } else { value * 0.5 }
}

fn squeeze(value: f32) -> f32 {
    let v = clamp_f32(value, -1.0, 1.0);
    v / 2.0 - v * v * v / 24.0
}

fn interpolate_corners(c: [f32; 8], alpha_x: f32, alpha_y: f32, alpha_z: f32) -> f32 {
    let xy0 = lerp_f32(
        alpha_y,
        lerp_f32(alpha_x, c[0], c[2]),
        lerp_f32(alpha_x, c[1], c[3]),
    );
    let xy1 = lerp_f32(
        alpha_y,
        lerp_f32(alpha_x, c[4], c[6]),
        lerp_f32(alpha_x, c[5], c[7]),
    );
    lerp_f32(alpha_z, xy0, xy1)
}

// --- jaggedness spline из density_function/gameplay/jaggedness.json ---
// `blend_alpha = 1` (новый мир), поэтому всегда вторая ветка сплайна.

#[derive(Clone, Copy)]
enum SplineCoord {
    Continents,
    Erosion,
    Ridges,
    RidgesFolded,
}

#[derive(Clone, Copy)]
struct SplinePointDef {
    location: f32,
    derivative: f32,
    value: SplineNode,
}

#[derive(Clone, Copy)]
enum SplineNode {
    Const(f32),
    Points {
        coord: SplineCoord,
        points: &'static [SplinePointDef],
    },
}

const fn point(location: f32, value: SplineNode) -> SplinePointDef {
    SplinePointDef {
        location,
        derivative: 0.0,
        value,
    }
}

const fn const_node(value: f32) -> SplineNode {
    SplineNode::Const(value)
}

static RIDGES_63_30_POINTS: [SplinePointDef; 2] = [
    point(-0.01, const_node(0.63)),
    point(0.01, const_node(0.3)),
];
static RIDGES_63_30: SplineNode = SplineNode::Points {
    coord: SplineCoord::Ridges,
    points: &RIDGES_63_30_POINTS,
};
static RIDGES_315_15_POINTS: [SplinePointDef; 2] = [
    point(-0.01, const_node(0.315)),
    point(0.01, const_node(0.15)),
];
static RIDGES_315_15: SplineNode = SplineNode::Points {
    coord: SplineCoord::Ridges,
    points: &RIDGES_315_15_POINTS,
};

static RF_OUTER_LOW_POINTS: [SplinePointDef; 3] = [
    point(0.19999999, const_node(0.0)),
    point(0.44999996, const_node(0.0)),
    point(1.0, RIDGES_63_30),
];
static RF_OUTER_LOW: SplineNode = SplineNode::Points {
    coord: SplineCoord::RidgesFolded,
    points: &RF_OUTER_LOW_POINTS,
};
static RF_OUTER_HIGH_POINTS: [SplinePointDef; 3] = [
    point(0.19999999, const_node(0.0)),
    point(0.44999996, const_node(0.0)),
    point(1.0, RIDGES_315_15),
];
static RF_OUTER_HIGH: SplineNode = SplineNode::Points {
    coord: SplineCoord::RidgesFolded,
    points: &RF_OUTER_HIGH_POINTS,
};
static RF_TOP_A_POINTS: [SplinePointDef; 3] = [
    point(0.19999999, const_node(0.0)),
    point(0.44999996, RIDGES_63_30),
    point(1.0, RIDGES_63_30),
];
static RF_TOP_A: SplineNode = SplineNode::Points {
    coord: SplineCoord::RidgesFolded,
    points: &RF_TOP_A_POINTS,
};
static RF_TOP_B_POINTS: [SplinePointDef; 3] = [
    point(0.19999999, const_node(0.0)),
    point(0.44999996, const_node(0.0)),
    point(1.0, RIDGES_63_30),
];
static RF_TOP_B: SplineNode = SplineNode::Points {
    coord: SplineCoord::RidgesFolded,
    points: &RF_TOP_B_POINTS,
};

static EROSION_OUTER_POINTS: [SplinePointDef; 4] = [
    point(-1.0, RF_OUTER_LOW),
    point(-0.78, RF_OUTER_HIGH),
    point(-0.5775, RF_OUTER_HIGH),
    point(-0.375, const_node(0.0)),
];
static EROSION_OUTER: SplineNode = SplineNode::Points {
    coord: SplineCoord::Erosion,
    points: &EROSION_OUTER_POINTS,
};
static EROSION_TOP_POINTS: [SplinePointDef; 4] = [
    point(-1.0, RF_TOP_A),
    point(-0.78, RF_TOP_B),
    point(-0.5775, RF_TOP_B),
    point(-0.375, const_node(0.0)),
];
static EROSION_TOP: SplineNode = SplineNode::Points {
    coord: SplineCoord::Erosion,
    points: &EROSION_TOP_POINTS,
};

static JAGGEDNESS_POINTS: [SplinePointDef; 3] = [
    point(-0.11, const_node(0.0)),
    point(0.03, EROSION_OUTER),
    point(0.65, EROSION_TOP),
];
static JAGGEDNESS: SplineNode = SplineNode::Points {
    coord: SplineCoord::Continents,
    points: &JAGGEDNESS_POINTS,
};

fn eval_jaggedness(continents: f32, erosion: f32, ridges: f32, ridges_folded: f32) -> f32 {
    let inputs = [continents, erosion, ridges, ridges_folded];
    eval_spline(JAGGEDNESS, inputs)
}

fn eval_spline(node: SplineNode, inputs: [f32; 4]) -> f32 {
    match node {
        SplineNode::Const(value) => value,
        SplineNode::Points { coord, points } => {
            let input = inputs[coord as usize];
            // Vanilla binary search: first point with location strictly greater.
            let mut first = 0usize;
            let mut remaining = points.len();
            while remaining != 0 {
                let half = remaining / 2;
                let middle = first + half;
                if input < points[middle].location {
                    remaining = half;
                } else {
                    first = middle + 1;
                    remaining -= half + 1;
                }
            }
            if first == 0 || first == points.len() {
                let index = if first == 0 { 0 } else { first - 1 };
                let point = &points[index];
                let value = eval_spline(point.value, inputs);
                return if point.derivative == 0.0 {
                    value
                } else {
                    value + point.derivative * (input - point.location)
                };
            }
            let left = &points[first - 1];
            let right = &points[first];
            let width = right.location - left.location;
            let alpha = (input - left.location) / width;
            let left_value = eval_spline(left.value, inputs);
            let right_value = eval_spline(right.value, inputs);
            let left_correction = left.derivative * width - (right_value - left_value);
            let right_correction = -right.derivative * width + (right_value - left_value);
            let linear = left_value + alpha * (right_value - left_value);
            let correction = left_correction + alpha * (right_correction - left_correction);
            linear + (alpha * (1.0 - alpha)) * correction
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use litho_core::{GenVersion, Mode};

    fn generator() -> Generator {
        Generator::new(42, Mode::Gameplay, GenVersion::V1DevW).unwrap()
    }

    #[test]
    fn terrain_is_deterministic_and_batch_matches_scalar() {
        let generator = generator();
        let a = VanillaTerrain::new(42).unwrap();
        let b = VanillaTerrain::new(42).unwrap();
        let points = [(-10661, -2675), (-10706, -2724), (-10894, -2876), (-10451, -1338)];
        for &(x, z) in &points {
            assert_eq!(a.real_surface_y(&generator, x, z), b.real_surface_y(&generator, x, z));
        }
        let x0 = -10664;
        let z0 = -2680;
        let nx = 16;
        let nz = 12;
        let batch = a.surface_rect(&generator, x0, z0, nx, nz, 1);
        for gz in 0..nz {
            for gx in 0..nx {
                let x = x0 + gx as i32;
                let z = z0 + gz as i32;
                assert_eq!(
                    batch[gz * nx + gx],
                    a.real_surface_y(&generator, x, z),
                    "({x}, {z})"
                );
            }
        }
    }

    #[test]
    fn calm_zero_follows_smooth_surface() {
        let generator = generator();
        let terrain = VanillaTerrain::new(42).unwrap();
        // Найдём колонки в коридоре воды, где calm = 0: там внешняя обёртка
        // гасит 3D-шум и оставляет линейную плотность по offset.
        let mut checked = 0;
        'outer: for z in (-2900..-2840).step_by(2) {
            for x in (-10920..-10860).step_by(2) {
                if generator.field_column(Field::Calm, x as f64, z as f64) != 0.0 {
                    continue;
                }
                let Some(sample) = generator.sample(x as f64, z as f64) else {
                    continue;
                };
                let smooth = sample.world.height.surface_y;
                let real = terrain.real_surface_y(&generator, x, z);
                assert!(
                    (real as f64 - smooth).abs() <= 1.5,
                    "({x}, {z}) real {real} smooth {smooth}"
                );
                checked += 1;
                if checked >= 8 {
                    break 'outer;
                }
            }
        }
        assert!(checked > 0, "не найдено колонок с calm = 0");
    }

    /// Сверка с настоящим `.mca` (сид 42, gameplay, v1-dev-w).
    /// Запуск: `LITHO_MCA_PROFILE=путь/к/mca_profile.py cargo test -p litho-sandbox --release --features vanilla-noise mca -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn mca_matches_dry_land() {
        use std::process::Command;
        let script = std::env::var("LITHO_MCA_PROFILE")
            .expect("нужен LITHO_MCA_PROFILE=путь к mca_profile.py");
        let generator = generator();
        let terrain = VanillaTerrain::new(42).unwrap();
        let parse_ground = |args: Vec<String>| -> Vec<(i32, i32, i32, bool)> {
            let out = Command::new("python")
                .arg(&script)
                .args(args)
                .output()
                .expect("python mca_profile.py");
            assert!(out.status.success(), "mca_profile.py: {:?}", out);
            String::from_utf8_lossy(&out.stdout)
                .lines()
                .filter_map(|line| {
                    let mut p = line.split_whitespace();
                    let x = p.next()?.parse::<i32>().ok()?;
                    let z = p.next()?.parse::<i32>().ok()?;
                    let y = p.next()?.parse::<i32>().ok()?;
                    let wet = p.next()? == "1";
                    (y > -999).then_some((x, z, y, wet))
                })
                .collect()
        };
        let mut jobs: Vec<(String, Vec<(i32, i32, i32, bool)>)> = vec![
            (
                "губы z=-2675 (-10680..-10640)".into(),
                parse_ground(vec!["-10680".into(), "-10640".into(), "-2675".into(), "--ground-row".into()]),
            ),
            (
                "губы2 z=-2724 (-10725..-10685)".into(),
                parse_ground(vec!["-10725".into(), "-10685".into(), "-2724".into(), "--ground-row".into()]),
            ),
            (
                "окоп x=-10894 (-2895..-2855)".into(),
                parse_ground(vec!["-10894".into(), "-2895".into(), "-2855".into(), "--ground-col".into()]),
            ),
        ];
        // 4 квадрата 32×32 вдали от рек (шаг 4 = 8×8 точек на квадрат, или шаг 1):
        for (label, x0, z0) in [
            ("r.0.0 (144..176, 144..176)", 144, 144),
            ("r.-20.-3 (-10100..-10068, -1350..-1318)", -10100, -1350),
            ("r.-21.-6 (-10600..-10568, -2800..-2768)", -10600, -2800),
            ("r.-22.-6 (-11000..-10968, -2800..-2768)", -11000, -2800),
        ] {
            let mut pts = Vec::new();
            for dz in (0..32).step_by(4) {
                let z = z0 + dz;
                pts.extend(parse_ground(vec![
                    x0.to_string(),
                    (x0 + 32).to_string(),
                    z.to_string(),
                    "--ground-row".into(),
                ]));
            }
            jobs.push((label.into(), pts));
        }

        let mut real_ok = 0u64;
        let mut smooth_ok = 0u64;
        let mut total = 0u64;
        for (label, pts) in &jobs {
            let mut r_ok = 0u64;
            let mut s_ok = 0u64;
            let mut n = 0u64;
            let mut max_d = 0_i32;
            let mut printed = 0;
            for &(x, z, ground_y, wet) in pts {
                if wet {
                    continue;
                }
                let Some(sample) = generator.sample(x as f64, z as f64) else {
                    continue;
                };
                let smooth = sample.world.height.surface_y;
                let real = terrain.real_surface_y(&generator, x, z);
                let diff = (real - ground_y).abs();
                max_d = max_d.max(diff);
                n += 1;
                total += 1;
                if diff <= 1 {
                    r_ok += 1;
                    real_ok += 1;
                } else if printed < 5 {
                    println!(
                        "  mismatch {label} ({x}, {z}): ground {ground_y}, real {real}, smooth {smooth:.2}, calm {:.3}",
                        generator.field_column(Field::Calm, x as f64, z as f64)
                    );
                    printed += 1;
                }
                if (smooth.round() as i32 - ground_y).abs() <= 1 {
                    s_ok += 1;
                    smooth_ok += 1;
                }
            }
            if n > 0 {
                println!(
                    "{label}: n={n} real={r_ok} ({:.1}%) smooth={s_ok} ({:.1}%) max|Δ|={max_d}",
                    100.0 * r_ok as f64 / n as f64,
                    100.0 * s_ok as f64 / n as f64,
                );
            }
        }
        assert!(total > 0);
        let real_pct = 100.0 * real_ok as f64 / total as f64;
        let smooth_pct = 100.0 * smooth_ok as f64 / total as f64;
        println!(
            "ИТОГО mca: колонок {total}, |Δ|<=1 real {real_ok} ({real_pct:.1} %), smooth {smooth_ok} ({smooth_pct:.1} %)"
        );
        assert!(real_pct >= 90.0, "real {real_pct:.1} % < 90 %");
        assert!(real_pct > smooth_pct);
    }
}
