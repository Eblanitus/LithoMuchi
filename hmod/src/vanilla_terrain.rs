//! Реальный рельеф ванильного генератора 26.3 для `v1-dev-w` (`gameplay`):
//! `offset/factor/jaggedness/calm` из ядра + ванильный `old_blended_noise`,
//! `minecraft:jagged`, слайды, 4×8 интерполяция и полный ванильный 3D-шум пещер
//! (`entrances`, `spaghetti_3d`, `spaghetti_2d`, `spaghetti_roughness`,
//! `cave_layer`, `cave_cheese`, `pillars`, `noodle`) из `final_density.json`.
//! `beardifier` (площадки под структуры) игнорируется.

use crate::vanilla_noise_core::{BlendedNoise, DensitySampler, LerpSampler, SamplerContext};
use crate::vanilla_noise_core::{Noise, NoiseStack, NormalNoise};
use crate::vanilla_noise_core::{
    PositionalRandom, RandomSource, XoroshiroPositionalRandom, XoroshiroRandom,
};
use litho_core::{Field, Generator, Mode};

pub const MIN_Y: i32 = -64;
pub const MAX_Y_GAMEPLAY: i32 = 319;
pub const MAX_Y_SCIENTIFIC: i32 = 447;

// Временная диагностика (удалить после профилирования).
pub static DBG_FIELDS_NS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub static DBG_SCAN_NS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub static DBG_RAW_CALLS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub static DBG_SKIP_CELLS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
#[allow(dead_code)]
pub static DBG_LATTICE_COMPLETE_NS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);
#[allow(dead_code)]
pub static DBG_LATTICE_DRY_NS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Ячейка `minecraft:interpolated` из `final_density.json`.
const CELL_XZ: i32 = 4;
const CELL_Y: i32 = 8;
/// Уровней по Y на латтисе: gameplay от -64 до 320 (49), scientific до 448 (65).
const Y_LEVELS_GAMEPLAY: usize = 49;
const Y_LEVELS_SCIENTIFIC: usize = 65;

pub fn max_y_for_mode(mode: Mode) -> i32 {
    match mode {
        Mode::Gameplay => MAX_Y_GAMEPLAY,
        Mode::Scientific => MAX_Y_SCIENTIFIC,
    }
}

fn y_levels_for_mode(mode: Mode) -> usize {
    match mode {
        Mode::Gameplay => Y_LEVELS_GAMEPLAY,
        Mode::Scientific => Y_LEVELS_SCIENTIFIC,
    }
}

const SINGLE_OCTAVE_AMP: f64 = 0.955388882960065;

/// Произвольный источник полей `(offset, calm)` для `fill_solid_volume`:
/// например, тайлы `ab_water` (`surface_grid`/`river_block_terrain` +
/// `calm_grid`/`river_block_calm`) для `v1-dev-w2`.
#[allow(dead_code)]
pub trait VolumeFieldsSource {
    /// `(offset, calm)` в точке `(x, z)`; читается на решётке: ленивый код 4×8×4,
    /// а не каждый блок: вызывается только на уголках (плюс `calm`-обёртка).
    fn offset_calm(&self, x: i32, z: i32) -> (f32, f32);

    /// `(neg_scale, floor_y)`:
    /// - `neg_scale` в `[0.0, 1.0]`: множитель для ОТРИЦАТЕЛЬНОГО `old_blended_noise`
    ///   (1.0 = полный ванильный 3D-шум; 0.0 = 3D-шум может идти только в плюс,
    ///   не проваливая берег).
    /// - `floor_y`: если `Some(fy)`, плотность при `y <= fy` не падает ниже твёрдого
    ///   пола (защита от протечек).
    fn noise3d_floor(&self, _x: i32, _z: i32) -> (f32, Option<f32>) {
        (1.0, None)
    }

    /// Переопределение `factor` на узлах решётки 4×8×4 (`Some(f)` заменяет `Field::Factor`).
    fn factor_override(&self, _x: i32, _z: i32) -> Option<f32> {
        None
    }
}

/// Верхняя граница `|BlendedNoise::sample_value|` с двойным запасом
/// (суммарная амплитуда октав `min_limit`/`max_limit` ≈ 0.99998474).
const MAX_BLENDED: f32 = 2.0;

/// Ванильные шумы поверхности и 3D-пещер, скомпилированные из мирового сида.
#[derive(Clone, Debug)]
pub struct VanillaTerrain {
    blended: LerpSampler,
    jagged: NoiseStack,
    // 3D cave noises (vanilla 26.3 Overworld)
    cave_entrance: NoiseStack,
    cave_layer: NoiseStack,
    cave_cheese: NoiseStack,
    spaghetti_3d_1: NoiseStack,
    spaghetti_3d_2: NoiseStack,
    spaghetti_3d_rarity: NoiseStack,
    spaghetti_3d_thickness: NoiseStack,
    spaghetti_roughness: NoiseStack,
    spaghetti_roughness_modulator: NoiseStack,
    spaghetti_2d: NoiseStack,
    spaghetti_2d_elevation: NoiseStack,
    spaghetti_2d_modulator: NoiseStack,
    spaghetti_2d_thickness: NoiseStack,
    pillar: NoiseStack,
    pillar_rareness: NoiseStack,
    pillar_thickness: NoiseStack,
    noodle: NoiseStack,
    noodle_thickness: NoiseStack,
    noodle_ridge_a: NoiseStack,
    noodle_ridge_b: NoiseStack,
}

fn build_noise(
    factory: &XoroshiroPositionalRandom,
    name: &str,
    base_octave: i32,
    octave_count: i32,
    base_amplitude: f64,
    modifiers: &[f64],
) -> Result<NoiseStack, String> {
    let mut b = NormalNoise::builder();
    b.set_base_amplitude(base_amplitude)
        .set_base_octave(base_octave)
        .set_octave_count(octave_count)
        .map_err(|e| format!("{name}: {e}"))?;
    for (idx, &val) in modifiers.iter().enumerate() {
        b.set_amplitude_modifier(idx as i32, val)
            .map_err(|e| format!("{name}[{idx}]: {e}"))?;
    }
    b.build()
        .map_err(|e| format!("{name}: {e}"))?
        .create(&mut factory.from_hash_of(name))
        .map_err(|e| format!("{name}: {e}"))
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

        let jagged = build_noise(
            &factory,
            "minecraft:jagged",
            -16,
            16,
            1.0383104856073737,
            &[],
        )?;

        let cave_entrance = build_noise(
            &factory,
            "minecraft:cave_entrance",
            -7,
            3,
            0.8500634887071167,
            &[0.4, 0.5, 1.0],
        )?;
        let cave_layer = build_noise(
            &factory,
            "minecraft:cave_layer",
            -8,
            1,
            SINGLE_OCTAVE_AMP,
            &[],
        )?;
        let cave_cheese = build_noise(
            &factory,
            "minecraft:cave_cheese",
            -8,
            9,
            0.8361300524356068,
            &[0.5, 1.0, 2.0, 1.0, 2.0, 1.0, 0.0, 2.0, 0.0],
        )?;
        let spaghetti_3d_1 = build_noise(
            &factory,
            "minecraft:spaghetti_3d_1",
            -7,
            1,
            SINGLE_OCTAVE_AMP,
            &[],
        )?;
        let spaghetti_3d_2 = build_noise(
            &factory,
            "minecraft:spaghetti_3d_2",
            -7,
            1,
            SINGLE_OCTAVE_AMP,
            &[],
        )?;
        let spaghetti_3d_rarity = build_noise(
            &factory,
            "minecraft:spaghetti_3d_rarity",
            -11,
            1,
            SINGLE_OCTAVE_AMP,
            &[],
        )?;
        let spaghetti_3d_thickness = build_noise(
            &factory,
            "minecraft:spaghetti_3d_thickness",
            -8,
            1,
            SINGLE_OCTAVE_AMP,
            &[],
        )?;
        let spaghetti_roughness = build_noise(
            &factory,
            "minecraft:spaghetti_roughness",
            -5,
            1,
            SINGLE_OCTAVE_AMP,
            &[],
        )?;
        let spaghetti_roughness_modulator = build_noise(
            &factory,
            "minecraft:spaghetti_roughness_modulator",
            -8,
            1,
            SINGLE_OCTAVE_AMP,
            &[],
        )?;
        let spaghetti_2d = build_noise(
            &factory,
            "minecraft:spaghetti_2d",
            -7,
            1,
            SINGLE_OCTAVE_AMP,
            &[],
        )?;
        let spaghetti_2d_elevation = build_noise(
            &factory,
            "minecraft:spaghetti_2d_elevation",
            -8,
            1,
            SINGLE_OCTAVE_AMP,
            &[],
        )?;
        let spaghetti_2d_modulator = build_noise(
            &factory,
            "minecraft:spaghetti_2d_modulator",
            -11,
            1,
            SINGLE_OCTAVE_AMP,
            &[],
        )?;
        let spaghetti_2d_thickness = build_noise(
            &factory,
            "minecraft:spaghetti_2d_thickness",
            -11,
            1,
            SINGLE_OCTAVE_AMP,
            &[],
        )?;
        let pillar = build_noise(&factory, "minecraft:pillar", -7, 2, 0.9494731054427981, &[])?;
        let pillar_rareness = build_noise(
            &factory,
            "minecraft:pillar_rareness",
            -8,
            1,
            SINGLE_OCTAVE_AMP,
            &[],
        )?;
        let pillar_thickness = build_noise(
            &factory,
            "minecraft:pillar_thickness",
            -8,
            1,
            SINGLE_OCTAVE_AMP,
            &[],
        )?;
        let noodle = build_noise(&factory, "minecraft:noodle", -8, 1, SINGLE_OCTAVE_AMP, &[])?;
        let noodle_thickness = build_noise(
            &factory,
            "minecraft:noodle_thickness",
            -8,
            1,
            SINGLE_OCTAVE_AMP,
            &[],
        )?;
        let noodle_ridge_a = build_noise(
            &factory,
            "minecraft:noodle_ridge_a",
            -7,
            1,
            SINGLE_OCTAVE_AMP,
            &[],
        )?;
        let noodle_ridge_b = build_noise(
            &factory,
            "minecraft:noodle_ridge_b",
            -7,
            1,
            SINGLE_OCTAVE_AMP,
            &[],
        )?;

        Ok(Self {
            blended,
            jagged,
            cave_entrance,
            cave_layer,
            cave_cheese,
            spaghetti_3d_1,
            spaghetti_3d_2,
            spaghetti_3d_rarity,
            spaghetti_3d_thickness,
            spaghetti_roughness,
            spaghetti_roughness_modulator,
            spaghetti_2d,
            spaghetti_2d_elevation,
            spaghetti_2d_modulator,
            spaghetti_2d_thickness,
            pillar,
            pillar_rareness,
            pillar_thickness,
            noodle,
            noodle_thickness,
            noodle_ridge_a,
            noodle_ridge_b,
        })
    }

    /// Верхний твёрдый блок колонки (`плотность > 0`), от 319 вниз до -64.
    #[allow(dead_code)]
    pub fn real_surface_y(&self, generator: &Generator, mode: Mode, x: i32, z: i32) -> i32 {
        let max_y = max_y_for_mode(mode);
        let y_levels = y_levels_for_mode(mode);
        let x0 = x.div_euclid(CELL_XZ) * CELL_XZ;
        let z0 = z.div_euclid(CELL_XZ) * CELL_XZ;
        let corners = [
            (x0, z0),
            (x0 + CELL_XZ, z0),
            (x0, z0 + CELL_XZ),
            (x0 + CELL_XZ, z0 + CELL_XZ),
        ];
        let mut raw = [[0.0_f32; Y_LEVELS_SCIENTIFIC]; 4];
        let mut ctx = SamplerContext;
        for (index, &(cx, cz)) in corners.iter().enumerate() {
            let fields = self.lattice_fields(generator, cx, cz);
            for (iy, slot) in raw[index].iter_mut().enumerate().take(y_levels) {
                let y = MIN_Y + iy as i32 * CELL_Y;
                *slot = self.raw_corner(&mut ctx, mode, cx, y, cz, &fields);
            }
        }
        let outer = self.outer_fields(generator, x, z);
        let rem_x = x.rem_euclid(CELL_XZ);
        let rem_z = z.rem_euclid(CELL_XZ);
        let alpha_x = rem_x as f32 / CELL_XZ as f32;
        let alpha_z = rem_z as f32 / CELL_XZ as f32;
        for y in (MIN_Y..=max_y).rev() {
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
            if self.final_density(value, &outer, x, y, z) > 0.0 {
                return y;
            }
        }
        MIN_Y
    }

    /// Пакетный проход по прямоугольной сетке: `nx × nz` колонок с шагом
    /// `step`, начиная с `(x0, z0)`, строками по Z. Углы 4×8 ячеек
    /// переиспользуются между колонками.
    #[allow(clippy::too_many_arguments)]
    pub fn surface_rect(
        &self,
        generator: &Generator,
        mode: Mode,
        x0: i32,
        z0: i32,
        nx: usize,
        nz: usize,
        step: i32,
    ) -> Vec<i32> {
        self.surface_rect_inner(generator, mode, x0, z0, nx, nz, step, false)
    }

    /// То же самое, что `surface_rect`, но по сухой поверхности до выреза
    /// старых рек и озёр (`dry_surface_at`, без сглаживания 3D-шума `calm`).
    #[allow(clippy::too_many_arguments)]
    pub fn surface_rect_dry(
        &self,
        generator: &Generator,
        mode: Mode,
        x0: i32,
        z0: i32,
        nx: usize,
        nz: usize,
        step: i32,
    ) -> Vec<i32> {
        self.surface_rect_inner(generator, mode, x0, z0, nx, nz, step, true)
    }

    #[allow(clippy::too_many_arguments)]
    fn surface_rect_inner(
        &self,
        generator: &Generator,
        mode: Mode,
        x0: i32,
        z0: i32,
        nx: usize,
        nz: usize,
        step: i32,
        dry: bool,
    ) -> Vec<i32> {
        if nx == 0 || nz == 0 {
            return Vec::new();
        }
        let max_y = max_y_for_mode(mode);
        let y_levels = y_levels_for_mode(mode);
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
        let t_fields = std::time::Instant::now();
        let mut fields_grid: Vec<LatticeFields> = Vec::with_capacity(nlx * nlz);
        for iz in 0..nlz {
            let cz = lz_min + iz as i32 * CELL_XZ;
            for ix in 0..nlx {
                let cx = lx_min + ix as i32 * CELL_XZ;
                fields_grid.push(if dry {
                    self.lattice_fields_dry(generator, cx, cz)
                } else {
                    self.lattice_fields(generator, cx, cz)
                });
            }
        }
        DBG_FIELDS_NS.fetch_add(
            t_fields.elapsed().as_nanos() as u64,
            std::sync::atomic::Ordering::Relaxed,
        );
        let t_scan = std::time::Instant::now();
        // Ленивый кеш `raw_corner`: NAN — ещё не считан. Верхние ячейки
        // неба отсекаются аналитически (см. `corner_analytic_negative`),
        // а всё ниже найденной поверхности не вычисляется вовсе.
        let mut raw = vec![f32::NAN; nlx * nlz * y_levels];
        let mut ctx = SamplerContext;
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
                let outer = if dry {
                    OuterFields {
                        calm: 1.0,
                        offset: 0.0,
                    }
                } else {
                    self.outer_fields(generator, x, z)
                };
                let corners_fi = [
                    lz0 * nlx + lx0,
                    lz0 * nlx + lx0 + 1,
                    (lz0 + 1) * nlx + lx0,
                    (lz0 + 1) * nlx + lx0 + 1,
                ];
                let corners_xz = [
                    (lx_min + lx0 as i32 * CELL_XZ, lz_min + lz0 as i32 * CELL_XZ),
                    (
                        lx_min + (lx0 as i32 + 1) * CELL_XZ,
                        lz_min + lz0 as i32 * CELL_XZ,
                    ),
                    (
                        lx_min + lx0 as i32 * CELL_XZ,
                        lz_min + (lz0 as i32 + 1) * CELL_XZ,
                    ),
                    (
                        lx_min + (lx0 as i32 + 1) * CELL_XZ,
                        lz_min + (lz0 as i32 + 1) * CELL_XZ,
                    ),
                ];
                let mut surface = MIN_Y;
                'scan: for iy0 in (0..(y_levels - 1)).rev() {
                    let iy1 = iy0 + 1;
                    let y_lo = MIN_Y + iy0 as i32 * CELL_Y;
                    // Аналитическая отсечка неба: если все 8 углов ячейки
                    // гарантированно < 0 при `outer.calm >= 1`, ячейка (и весь
                    // проход ниже неё до поверхности) пропускается без шумов.
                    if outer.calm >= 1.0 && y_lo >= -40 {
                        let mut all_negative = true;
                        for k in 0..4 {
                            let fields = &fields_grid[corners_fi[k]];
                            let (cx, cz) = corners_xz[k];
                            if !self.corner_analytic_negative(mode, cx, y_lo, cz, fields)
                                || !self.corner_analytic_negative(
                                    mode,
                                    cx,
                                    y_lo + CELL_Y,
                                    cz,
                                    fields,
                                )
                            {
                                all_negative = false;
                                break;
                            }
                        }
                        if all_negative {
                            DBG_SKIP_CELLS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            continue;
                        }
                    }
                    let mut corner_value = |k: usize, iy: usize, y: i32| -> f32 {
                        let idx = corners_fi[k] * y_levels + iy;
                        let cached = raw[idx];
                        if cached.is_nan() {
                            let (cx, cz) = corners_xz[k];
                            DBG_RAW_CALLS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            let value = self.raw_corner(
                                &mut ctx,
                                mode,
                                cx,
                                y,
                                cz,
                                &fields_grid[corners_fi[k]],
                            );
                            raw[idx] = value;
                            value
                        } else {
                            cached
                        }
                    };
                    let c = [
                        corner_value(0, iy0, y_lo),
                        corner_value(0, iy1, y_lo + CELL_Y),
                        corner_value(1, iy0, y_lo),
                        corner_value(1, iy1, y_lo + CELL_Y),
                        corner_value(2, iy0, y_lo),
                        corner_value(2, iy1, y_lo + CELL_Y),
                        corner_value(3, iy0, y_lo),
                        corner_value(3, iy1, y_lo + CELL_Y),
                    ];
                    // Если все 8 углов ячейки <= 0 и нет внешней сглаживающей обёртки,
                    // внутри ячейки плотность гарантированно <= 0.
                    if outer.calm >= 1.0 && c.iter().all(|&v| v <= 0.0) {
                        continue;
                    }
                    let y_hi = (y_lo + CELL_Y - 1).min(max_y);
                    for y in (y_lo..=y_hi).rev() {
                        let rem_y = y - y_lo;
                        let alpha_y = rem_y as f32 / CELL_Y as f32;
                        let value = interpolate_corners(c, alpha_x, alpha_y, alpha_z);
                        if self.final_density(value, &outer, x, y, z) > 0.0 {
                            surface = y;
                            break 'scan;
                        }
                    }
                }
                out[gz * nx + gx] = surface;
            }
        }
        DBG_SCAN_NS.fetch_add(
            t_scan.elapsed().as_nanos() as u64,
            std::sync::atomic::Ordering::Relaxed,
        );
        out
    }

    /// Твёрдый 3D-объём `nx × nz` колонок (шаг 1) в диапазоне высот
    /// `y_min..=y_max`: 1 = твёрдый блок, 0 = воздух, индексация
    /// `((z * nx + x) * ny + (y - y_min))`, где `ny = y_max - y_min + 1`.
    ///
    /// Та же 4×8×4-решётка с аналитическим отсечением неба, что и в
    /// `surface_rect`. Источники полей:
    /// - `fields_override == None && !dry` — стандартные поля `Generator`
    ///   (`v1-dev-w`);
    /// - `fields_override == Some(..)` — `factor/continents/erosion/ridges/pv`
    ///   из `Generator`, а `offset/calm` из источника (`v1-dev-w2`, `ab_water`);
    /// - `dry` — `lattice_fields_dry` (`calm = 1.0`, реки вырезаны).
    ///
    /// `with_caves == false` пропускает 19 пещерных шумов (быстрая, но точная
    /// по поверхности 3D-геометрия: навесы, губы, окопы, летающие острова).
    #[allow(dead_code, clippy::too_many_arguments)]
    pub fn fill_solid_volume(
        &self,
        generator: &Generator,
        mode: Mode,
        x0: i32,
        z0: i32,
        nx: usize,
        nz: usize,
        y_min: i32,
        y_max: i32,
        fields_override: Option<&dyn VolumeFieldsSource>,
        dry: bool,
        with_caves: bool,
    ) -> Vec<u8> {
        if nx == 0 || nz == 0 {
            return Vec::new();
        }
        let max_y_all = max_y_for_mode(mode);
        let y_levels = y_levels_for_mode(mode);
        let y_min = y_min.max(MIN_Y);
        let y_max = y_max.min(max_y_all);
        if y_max < y_min {
            return Vec::new();
        }
        let ny = (y_max - y_min + 1) as usize;
        let mut out = vec![0_u8; nx * nz * ny];
        let x_max = x0 + nx as i32 - 1;
        let z_max = z0 + nz as i32 - 1;
        let lx_min = x0.div_euclid(CELL_XZ) * CELL_XZ;
        let lx_max = x_max.div_euclid(CELL_XZ) * CELL_XZ + CELL_XZ;
        let lz_min = z0.div_euclid(CELL_XZ) * CELL_XZ;
        let lz_max = z_max.div_euclid(CELL_XZ) * CELL_XZ + CELL_XZ;
        let nlx = ((lx_max - lx_min) / CELL_XZ + 1) as usize;
        let nlz = ((lz_max - lz_min) / CELL_XZ + 1) as usize;
        let mut fields_grid: Vec<LatticeFields> = Vec::with_capacity(nlx * nlz);
        for iz in 0..nlz {
            let cz = lz_min + iz as i32 * CELL_XZ;
            for ix in 0..nlx {
                let cx = lx_min + ix as i32 * CELL_XZ;
                let fields = if dry {
                    self.lattice_fields_dry(generator, cx, cz)
                } else if let Some(src) = fields_override {
                    let (offset, calm) = src.offset_calm(cx, cz);
                    let mut fields = self.lattice_fields(generator, cx, cz);
                    fields.offset = clamp_f32(offset, -4.0, 4.0);
                    fields.calm = clamp_f32(calm, 0.0, 1.0);
                    fields.neg_scale = src.noise3d_floor(cx, cz).0.clamp(0.0, 1.0);
                    if let Some(f) = src.factor_override(cx, cz) {
                        fields.factor = clamp_f32(f, 0.5, 16.0);
                    }
                    fields
                } else {
                    self.lattice_fields(generator, cx, cz)
                };
                fields_grid.push(fields);
            }
        }
        // Ленивый кеш `raw_corner` (NAN — ещё не считан).
        let mut raw = vec![f32::NAN; nlx * nlz * y_levels];
        let mut ctx = SamplerContext;
        let iy_lo = (((y_min - MIN_Y) / CELL_Y).max(0) as usize).min(y_levels - 2);
        let iy_hi = (((y_max - MIN_Y) / CELL_Y) as usize).min(y_levels - 2);
        for gz in 0..nz {
            let z = z0 + gz as i32;
            let rem_z = z.rem_euclid(CELL_XZ);
            let lz0 = ((z - rem_z - lz_min) / CELL_XZ) as usize;
            let alpha_z = rem_z as f32 / CELL_XZ as f32;
            for gx in 0..nx {
                let x = x0 + gx as i32;
                let rem_x = x.rem_euclid(CELL_XZ);
                let lx0 = ((x - rem_x - lx_min) / CELL_XZ) as usize;
                let alpha_x = rem_x as f32 / CELL_XZ as f32;
                let outer = if dry {
                    OuterFields {
                        calm: 1.0,
                        offset: 0.0,
                    }
                } else if let Some(src) = fields_override {
                    let (offset, calm) = src.offset_calm(x, z);
                    OuterFields {
                        calm: clamp_f32(calm, 0.0, 1.0),
                        offset: clamp_f32(offset, -4.0, 4.0),
                    }
                } else {
                    self.outer_fields(generator, x, z)
                };
                let floor_y = fields_override.and_then(|src| src.noise3d_floor(x, z).1);
                let corners_fi = [
                    lz0 * nlx + lx0,
                    lz0 * nlx + lx0 + 1,
                    (lz0 + 1) * nlx + lx0,
                    (lz0 + 1) * nlx + lx0 + 1,
                ];
                let corners_xz = [
                    (lx_min + lx0 as i32 * CELL_XZ, lz_min + lz0 as i32 * CELL_XZ),
                    (
                        lx_min + (lx0 as i32 + 1) * CELL_XZ,
                        lz_min + lz0 as i32 * CELL_XZ,
                    ),
                    (
                        lx_min + lx0 as i32 * CELL_XZ,
                        lz_min + (lz0 as i32 + 1) * CELL_XZ,
                    ),
                    (
                        lx_min + (lx0 as i32 + 1) * CELL_XZ,
                        lz_min + (lz0 as i32 + 1) * CELL_XZ,
                    ),
                ];
                let base_out = (gz * nx + gx) * ny;
                for iy0 in iy_lo..=iy_hi {
                    let iy1 = iy0 + 1;
                    let y_lo = MIN_Y + iy0 as i32 * CELL_Y;
                    // Аналитическая отсечка неба (как в `surface_rect_inner`).
                    if outer.calm >= 1.0 && y_lo >= -40 {
                        let mut all_negative = true;
                        for k in 0..4 {
                            let fields = &fields_grid[corners_fi[k]];
                            let (cx, cz) = corners_xz[k];
                            if !self.corner_analytic_negative(mode, cx, y_lo, cz, fields)
                                || !self.corner_analytic_negative(
                                    mode,
                                    cx,
                                    y_lo + CELL_Y,
                                    cz,
                                    fields,
                                )
                            {
                                all_negative = false;
                                break;
                            }
                        }
                        if all_negative {
                            continue;
                        }
                    }
                    let mut corner_value = |k: usize, iy: usize, y: i32| -> f32 {
                        let idx = corners_fi[k] * y_levels + iy;
                        let cached = raw[idx];
                        if cached.is_nan() {
                            let (cx, cz) = corners_xz[k];
                            let value = self.raw_corner_gated(
                                &mut ctx,
                                mode,
                                cx,
                                y,
                                cz,
                                &fields_grid[corners_fi[k]],
                                with_caves,
                            );
                            raw[idx] = value;
                            value
                        } else {
                            cached
                        }
                    };
                    let c = [
                        corner_value(0, iy0, y_lo),
                        corner_value(0, iy1, y_lo + CELL_Y),
                        corner_value(1, iy0, y_lo),
                        corner_value(1, iy1, y_lo + CELL_Y),
                        corner_value(2, iy0, y_lo),
                        corner_value(2, iy1, y_lo + CELL_Y),
                        corner_value(3, iy0, y_lo),
                        corner_value(3, iy1, y_lo + CELL_Y),
                    ];
                    // Все 8 углов <= 0 и нет calm-обёртки — ячейка гарантированно воздух.
                    if outer.calm >= 1.0 && c.iter().all(|&v| v <= 0.0) {
                        continue;
                    }
                    let y_from = y_lo.max(y_min);
                    let y_to = (y_lo + CELL_Y - 1).min(y_max);
                    for y in y_from..=y_to {
                        let yf = y as f32;
                        if let Some(fy) = floor_y
                            && yf <= fy
                            && yf >= fy - 4.0
                        {
                            out[base_out + (y - y_min) as usize] = 1;
                            continue;
                        }
                        let alpha_y = (y - y_lo) as f32 / CELL_Y as f32;
                        let value = interpolate_corners(c, alpha_x, alpha_y, alpha_z);
                        if self.final_density_gated(value, &outer, x, y, z, with_caves) > 0.0 {
                            out[base_out + (y - y_min) as usize] = 1;
                        }
                    }
                }
            }
        }
        out
    }

    /// Достаточное условие `raw_corner < 0.0` без вызова 3D-шумов:
    /// `|blended_value| <= MAX_BLENDED`, поэтому при `y >= -40`
    /// (`lower == 1.0`, `upper in [0, 1]`) и `sloped < -0.2` плотность
    /// гарантированно отрицательна.
    fn corner_analytic_negative(
        &self,
        mode: Mode,
        _cx: i32,
        y: i32,
        _cz: i32,
        fields: &LatticeFields,
    ) -> bool {
        if y < -40 {
            return false;
        }
        let depth = match mode {
            Mode::Gameplay => gradient_y(y, -64, 320, 1.5, -1.5),
            Mode::Scientific => gradient_y(y, -64, 448, 1.5, -2.5),
        } + fields.offset;
        let jagged_term = fields.jaggedness * fields.jagged_noise;
        let base_sloped = 4.0 * quarter_negative((depth + jagged_term) * fields.factor);
        base_sloped < -(fields.calm * MAX_BLENDED + 0.2)
    }

    fn lattice_fields(&self, generator: &Generator, x: i32, z: i32) -> LatticeFields {
        let continents = field_f32(generator, Field::Continents, x, z, -2.0, 2.0);
        let erosion = field_f32(generator, Field::Erosion, x, z, -2.0, 2.0);
        let ridges = field_f32(generator, Field::Ridges, x, z, -2.0, 2.0);
        let ridges_folded = field_f32(generator, Field::Pv, x, z, -2.0, 2.0);
        let jaggedness = eval_jaggedness(continents, erosion, ridges, ridges_folded);
        let jagged_noise =
            half_negative(self.jagged.get3(x as f64 * 1500.0, 0.0, z as f64 * 1500.0));
        let spaghetti_2d_elev = 8.0 * self.spaghetti_2d_elevation.get3(x as f64, 0.0, z as f64);
        LatticeFields {
            offset: field_f32(generator, Field::Offset, x, z, -4.0, 4.0),
            factor: field_f32(generator, Field::Factor, x, z, 0.0, 16.0),
            calm: field_f32(generator, Field::Calm, x, z, 0.0, 1.0),
            neg_scale: 1.0,
            jaggedness,
            jagged_noise,
            spaghetti_2d_elev,
        }
    }

    fn lattice_fields_dry(&self, generator: &Generator, x: i32, z: i32) -> LatticeFields {
        let (continents, erosion, ridges, ridges_folded, factor, dry_y) =
            match generator.dry_vanilla_lattice(x as f64, z as f64) {
                Ok(Some(values)) => values,
                _ => (0.0, 0.0, 0.0, 0.0, 0.0, 63.0),
            };
        let field_clamped = |value: f64, lo: f32, hi: f32| -> f32 {
            let value = if value.is_finite() { value as f32 } else { 0.0 };
            clamp_f32(value, lo, hi)
        };
        let continents = field_clamped(continents, -2.0, 2.0);
        let erosion = field_clamped(erosion, -2.0, 2.0);
        let ridges = field_clamped(ridges, -2.0, 2.0);
        let ridges_folded = field_clamped(ridges_folded, -2.0, 2.0);
        let factor = field_clamped(factor, 0.0, 16.0);
        let jaggedness = eval_jaggedness(continents, erosion, ridges, ridges_folded);
        let jagged_noise =
            half_negative(self.jagged.get3(x as f64 * 1500.0, 0.0, z as f64 * 1500.0));
        let offset = clamp_f32(((dry_y - 128.0) / 128.0) as f32, -4.0, 4.0);
        let spaghetti_2d_elev = 8.0 * self.spaghetti_2d_elevation.get3(x as f64, 0.0, z as f64);
        LatticeFields {
            offset,
            factor,
            calm: 1.0,
            neg_scale: 1.0,
            jaggedness,
            jagged_noise,
            spaghetti_2d_elev,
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

    fn spaghetti_roughness_fn(&self, x: f64, y: f64, z: f64) -> f32 {
        let m = self.spaghetti_roughness_modulator.get3(x, y, z);
        let mapped_mod = -0.05 * m - 0.05;
        let r = self.spaghetti_roughness.get3(x, y, z).abs() - 0.4;
        mapped_mod * r
    }

    fn cave_entrances(&self, x: i32, y: i32, z: i32, roughness: f32) -> f32 {
        let xf = x as f64;
        let yf = y as f64;
        let zf = z as f64;
        let ent = self.cave_entrance.get3(xf * 0.75, yf * 0.5, zf * 0.75)
            + 0.37
            + gradient_y(y, -10, 30, 0.3, 0.0);

        let rarity = self.spaghetti_3d_rarity.get3(xf * 2.0, yf, zf * 2.0);
        let (scale, mult) = if rarity < -0.5 {
            (4.0 / 3.0, 0.75_f32)
        } else if rarity < 0.0 {
            (1.0, 1.0_f32)
        } else if rarity < 0.5 {
            (2.0 / 3.0, 1.5_f32)
        } else {
            (0.5, 2.0_f32)
        };
        let s1 = (self.spaghetti_3d_1.get3(xf * scale, yf * scale, zf * scale) * mult).abs();
        let s2 = (self.spaghetti_3d_2.get3(xf * scale, yf * scale, zf * scale) * mult).abs();
        let thick = self.spaghetti_3d_thickness.get3(xf, yf, zf) * -0.011500001 - 0.0765;
        let s3d = clamp_f32(s1.max(s2) + thick, -1.0, 1.0);
        ent.min(roughness + s3d)
    }

    fn spaghetti_2d_fn(&self, x: i32, y: i32, z: i32, elev_noise: f32) -> f32 {
        let xf = x as f64;
        let yf = y as f64;
        let zf = z as f64;
        let mod2d = self.spaghetti_2d_modulator.get3(xf * 2.0, yf, zf * 2.0);
        let ws = if mod2d < -0.75 {
            0.5_f64
        } else if mod2d < -0.5 {
            0.75_f64
        } else if mod2d < 0.5 {
            1.0_f64
        } else if mod2d < 0.75 {
            2.0_f64
        } else {
            3.0_f64
        };
        let inv_ws = 1.0 / ws;
        let weird = (ws as f32)
            * self
                .spaghetti_2d
                .get3(xf * inv_ws, yf * inv_ws, zf * inv_ws)
                .abs();
        let tmod = 0.35 * self.spaghetti_2d_thickness.get3(xf * 2.0, yf, zf * 2.0) - 0.95;
        let left = weird + 0.083 * tmod;
        let elev = elev_noise + gradient_y(y, -64, 320, 8.0, -40.0);
        let v = elev.abs() + tmod;
        let right = v * v * v;
        clamp_f32(left.max(right), -1.0, 1.0)
    }

    fn cave_pillars(&self, x: f64, y: f64, z: f64) -> f32 {
        let p = self.pillar.get3(x * 25.0, y * 0.3, z * 25.0);
        let rare = -1.0 - self.pillar_rareness.get3(x, y, z);
        let thick = clamp_f32(0.55 * (self.pillar_thickness.get3(x, y, z) + 1.0), 0.0, 1.0);
        let val = (p * 2.0 + rare) * (thick * thick * thick);
        if val < 0.03 { -1_000_000.0 } else { val }
    }

    fn cave_noodle(&self, x: i32, y: i32, z: i32) -> f32 {
        if !(-60..=320).contains(&y) {
            return 64.0;
        }
        let xf = x as f64;
        let yf = y as f64;
        let zf = z as f64;
        if self.noodle.get3(xf, yf, zf) < 0.0 {
            return 64.0;
        }
        let thick = -0.075 - 0.025 * self.noodle_thickness.get3(xf, yf, zf);
        const S: f64 = 2.6666666666666665;
        let ra = self.noodle_ridge_a.get3(xf * S, yf * S, zf * S).abs();
        let rb = self.noodle_ridge_b.get3(xf * S, yf * S, zf * S).abs();
        1.5 * ra.max(rb) + thick
    }

    /// Значение `sloped_cheese` с 3D-пещерами, обёрнутое слайдами и `* 0.64`,
    /// но ДО интерполяции и `squeeze` (латтис `minecraft:interpolated`).
    fn raw_corner(
        &self,
        ctx: &mut SamplerContext,
        mode: Mode,
        x: i32,
        y: i32,
        z: i32,
        fields: &LatticeFields,
    ) -> f32 {
        self.raw_corner_gated(ctx, mode, x, y, z, fields, true)
    }

    /// `raw_corner` с флагом `with_caves`: при `false` 19 пещерных шумов
    /// пропускаются (остаются `sloped_cheese`, слайды и `calm`-skin), что даёт
    /// точную 3D-поверхность (навесы, губы, окопы) в ~5–8 раз быстрее.
    #[allow(clippy::too_many_arguments)]
    fn raw_corner_gated(
        &self,
        ctx: &mut SamplerContext,
        mode: Mode,
        x: i32,
        y: i32,
        z: i32,
        fields: &LatticeFields,
        with_caves: bool,
    ) -> f32 {
        let depth = match mode {
            Mode::Gameplay => gradient_y(y, -64, 320, 1.5, -1.5),
            Mode::Scientific => gradient_y(y, -64, 448, 1.5, -2.5),
        } + fields.offset;
        let jagged_term = fields.jaggedness * fields.jagged_noise;
        let mut b = self.blended_value(ctx, x, y, z);
        if b < 0.0 {
            b *= fields.neg_scale;
        }
        let sloped =
            4.0 * quarter_negative((depth + jagged_term) * fields.factor) + fields.calm * b;

        let with_caves = if !with_caves {
            sloped
        } else if sloped < 1.5625 {
            // Высоко в небе (sloped < -8.0) входы пещер не могут сделать плотность ещё меньше.
            if sloped < -8.0 {
                sloped
            } else {
                let rough = self.spaghetti_roughness_fn(x as f64, y as f64, z as f64);
                let ent = self.cave_entrances(x, y, z, rough);
                sloped.min(5.0 * ent)
            }
        } else {
            let xf = x as f64;
            let yf = y as f64;
            let zf = z as f64;
            let layer = self.cave_layer.get3(xf, yf * 8.0, zf);
            let cheese = clamp_f32(
                self.cave_cheese.get3(xf, yf * (2.0 / 3.0), zf) + 0.27,
                -1.0,
                1.0,
            );
            let cheese_depth = clamp_f32(-0.64 * sloped + 1.5, 0.0, 0.5);
            let cheese_cave = 4.0 * layer * layer + cheese + cheese_depth;

            let rough = self.spaghetti_roughness_fn(xf, yf, zf);
            let ent = self.cave_entrances(x, y, z, rough);
            let s2d = self.spaghetti_2d_fn(x, y, z, fields.spaghetti_2d_elev);
            let carved = cheese_cave.min(ent).min(s2d + rough);
            let pillars = self.cave_pillars(xf, yf, zf);
            carved.max(pillars)
        };

        let lower = gradient_y(y, -64, -40, 0.0, 1.0);
        let upper = match mode {
            Mode::Gameplay => gradient_y(y, 240, 256, 1.0, 0.0),
            Mode::Scientific => gradient_y(y, 432, 448, 1.0, 0.0),
        };
        let inner = interp_alpha(upper, -0.078125, with_caves);
        let outer = interp_alpha(lower, 0.1171875, inner);
        outer * 0.64
    }

    fn blended_value(&self, ctx: &mut SamplerContext, x: i32, y: i32, z: i32) -> f32 {
        self.blended
            .sample_value(ctx, [x, y, z])
            .expect("blended noise sample")
    }

    fn final_density(
        &self,
        raw_interpolated: f32,
        outer: &OuterFields,
        x: i32,
        y: i32,
        z: i32,
    ) -> f32 {
        self.final_density_gated(raw_interpolated, outer, x, y, z, true)
    }

    /// `final_density` без `cave_noodle` при `with_caves == false`
    /// (но со сглаживающей `calm`-обёрткой рек).
    fn final_density_gated(
        &self,
        raw_interpolated: f32,
        outer: &OuterFields,
        x: i32,
        y: i32,
        z: i32,
        with_caves: bool,
    ) -> f32 {
        let squeezed = squeeze(raw_interpolated);
        let base = if with_caves && squeezed > 0.0 {
            squeezed.min(self.cave_noodle(x, y, z))
        } else {
            squeezed
        };
        if outer.calm >= 0.0 && outer.calm < 1.0 {
            #[allow(clippy::excessive_precision)]
            let g = outer.offset + gradient_y(y, -64, 448, 1.50390625, -2.49609375);
            if (-64.0..0.02734375).contains(&g) {
                let first = clamp_f32(4.0 * g, -1.0, 1.0);
                return interp_alpha(outer.calm, first, base);
            }
        }
        base
    }
}

#[derive(Clone, Copy)]
struct LatticeFields {
    offset: f32,
    factor: f32,
    calm: f32,
    neg_scale: f32,
    jaggedness: f32,
    jagged_noise: f32,
    spaghetti_2d_elev: f32,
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

static RIDGES_63_30_POINTS: [SplinePointDef; 2] =
    [point(-0.01, const_node(0.63)), point(0.01, const_node(0.3))];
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

    impl VanillaTerrain {
        /// Старый жадный расчёт `surface_rect` (эталон битовой точности).
        #[allow(clippy::too_many_arguments)]
        fn surface_rect_reference(
            &self,
            generator: &Generator,
            mode: Mode,
            x0: i32,
            z0: i32,
            nx: usize,
            nz: usize,
            step: i32,
            dry: bool,
        ) -> Vec<i32> {
            let max_y = max_y_for_mode(mode);
            let y_levels = y_levels_for_mode(mode);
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
            let mut raw = vec![0.0_f32; nlx * nlz * y_levels];
            let mut ctx = SamplerContext;
            for iz in 0..nlz {
                let cz = lz_min + iz as i32 * CELL_XZ;
                for ix in 0..nlx {
                    let cx = lx_min + ix as i32 * CELL_XZ;
                    let fields = if dry {
                        self.lattice_fields_dry(generator, cx, cz)
                    } else {
                        self.lattice_fields(generator, cx, cz)
                    };
                    let base = (iz * nlx + ix) * y_levels;
                    for iy in 0..y_levels {
                        let y = MIN_Y + iy as i32 * CELL_Y;
                        raw[base + iy] = self.raw_corner(&mut ctx, mode, cx, y, cz, &fields);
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
                    let outer = if dry {
                        OuterFields {
                            calm: 1.0,
                            offset: 0.0,
                        }
                    } else {
                        self.outer_fields(generator, x, z)
                    };
                    let cols = [
                        (lz0 * nlx + lx0) * y_levels,
                        (lz0 * nlx + lx0 + 1) * y_levels,
                        ((lz0 + 1) * nlx + lx0) * y_levels,
                        ((lz0 + 1) * nlx + lx0 + 1) * y_levels,
                    ];
                    let mut surface = MIN_Y;
                    'scan: for iy0 in (0..(y_levels - 1)).rev() {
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
                        if outer.calm >= 1.0 && c.iter().all(|&v| v <= 0.0) {
                            continue;
                        }
                        let y_lo = MIN_Y + iy0 as i32 * CELL_Y;
                        let y_hi = (y_lo + CELL_Y - 1).min(max_y);
                        for y in (y_lo..=y_hi).rev() {
                            let rem_y = y - y_lo;
                            let alpha_y = rem_y as f32 / CELL_Y as f32;
                            let value = interpolate_corners(c, alpha_x, alpha_y, alpha_z);
                            if self.final_density(value, &outer, x, y, z) > 0.0 {
                                surface = y;
                                break 'scan;
                            }
                        }
                    }
                    out[gz * nx + gx] = surface;
                }
            }
            out
        }
    }

    #[test]
    fn lazy_surface_rect_matches_greedy_bit_exact() {
        let generator = generator();
        let terrain = VanillaTerrain::new(42).unwrap();
        let rects = [
            ("spawn_plain", 40, -140),
            ("mountains", -10664, -2680),
            ("ocean_or_far_a", 3480, 3480),
            ("far_tile", 3480, 3500),
        ];
        for mode in [Mode::Gameplay, Mode::Scientific] {
            for &(label, x0, z0) in &rects {
                let got = terrain.surface_rect_dry(&generator, mode, x0, z0, 16, 16, 1);
                let reference =
                    terrain.surface_rect_reference(&generator, mode, x0, z0, 16, 16, 1, true);
                assert_eq!(got, reference, "dry {label} {mode:?}");
                let got = terrain.surface_rect(&generator, mode, x0, z0, 16, 16, 1);
                let reference =
                    terrain.surface_rect_reference(&generator, mode, x0, z0, 16, 16, 1, false);
                assert_eq!(got, reference, "wet {label} {mode:?}");
            }
        }
    }

    #[test]
    fn terrain_is_deterministic_and_batch_matches_scalar() {
        let generator = generator();
        let a = VanillaTerrain::new(42).unwrap();
        let b = VanillaTerrain::new(42).unwrap();
        let points = [
            (-10661, -2675),
            (-10706, -2724),
            (-10894, -2876),
            (-10451, -1338),
        ];
        for &(x, z) in &points {
            assert_eq!(
                a.real_surface_y(&generator, Mode::Gameplay, x, z),
                b.real_surface_y(&generator, Mode::Gameplay, x, z)
            );
        }
        let x0 = -10664;
        let z0 = -2680;
        let nx = 16;
        let nz = 12;
        let batch = a.surface_rect(&generator, Mode::Gameplay, x0, z0, nx, nz, 1);
        for gz in 0..nz {
            for gx in 0..nx {
                let x = x0 + gx as i32;
                let z = z0 + gz as i32;
                assert_eq!(
                    batch[gz * nx + gx],
                    a.real_surface_y(&generator, Mode::Gameplay, x, z),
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
                let real = terrain.real_surface_y(&generator, Mode::Gameplay, x, z);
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
        #[allow(clippy::type_complexity)]
        let mut jobs: Vec<(String, Vec<(i32, i32, i32, bool)>)> = vec![
            (
                "губы z=-2675 (-10680..-10640)".into(),
                parse_ground(vec![
                    "-10680".into(),
                    "-10640".into(),
                    "-2675".into(),
                    "--ground-row".into(),
                ]),
            ),
            (
                "губы2 z=-2724 (-10725..-10685)".into(),
                parse_ground(vec![
                    "-10725".into(),
                    "-10685".into(),
                    "-2724".into(),
                    "--ground-row".into(),
                ]),
            ),
            (
                "окоп x=-10894 (-2895..-2855)".into(),
                parse_ground(vec![
                    "-10894".into(),
                    "-2895".into(),
                    "-2855".into(),
                    "--ground-col".into(),
                ]),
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
                let real = terrain.real_surface_y(&generator, Mode::Gameplay, x, z);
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
