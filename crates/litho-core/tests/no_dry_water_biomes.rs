use litho_core::generator::Generator;
use litho_core::height::SEA_LEVEL;
use litho_core::mode::Mode;
use litho_core::version::GenVersion;

fn is_water_biome(biome: &str) -> bool {
    biome == "river" || biome == "frozen_river" || biome.contains("ocean")
}

fn is_column_wet(surface_y: f64, water_y: f64, water_strength: f64) -> bool {
    (water_strength > 0.0 && surface_y < water_y) || surface_y < SEA_LEVEL
}

/// Measured maximum of vanilla `old_blended_noise` (26.4.1): 8 world seeds,
/// step 16 over the whole 8192x8192x384 cube — |value| never exceeded 1.1406,
/// so 1.15 is a vanilla-faithful worst case (the old 1.5 was conservative and
/// forced a non-vanilla ocean `factor` of 14).
const BLEND_MAX: f64 = 1.15;

/// Vanilla ocean `factor` (26.4.1 `overworld/factor.json`, C <= -0.19).
const VANILLA_OCEAN_FACTOR: f64 = 3.95;

/// Deepest guaranteed-submerged floor: `sloped_cheese(63) < 0` holds even at
/// `old_blended_noise = BLEND_MAX` only when the smooth floor is at or below
/// `SEA_LEVEL - 128 * BLEND_MAX / VANILLA_OCEAN_FACTOR` (~26). Shallower ocean
/// shelves may grow rare worst-case islets — exactly like vanilla.
const GUARANTEED_FLOOR_Y: f64 = SEA_LEVEL - 128.0 * BLEND_MAX / VANILLA_OCEAN_FACTOR;

/// Exact `sloped_cheese.json` density at height `y` under worst-case positive
/// 3D noise (`old_blended_noise = BLEND_MAX`, `jagged = +1.0`). If `< 0.0`,
/// the game engine can never generate a solid block at height `y`.
fn sloped_cheese_worst_case(
    y: f64,
    offset: f64,
    factor: f64,
    jaggedness: f64,
    calm: f64,
) -> f64 {
    let depth = (128.0 - y) / 128.0 + offset;
    let x = (depth + jaggedness) * factor;
    let q = if x < 0.0 { x * 0.25 } else { x };
    4.0 * q + calm * BLEND_MAX
}

#[test]
fn ocean_columns_match_vanilla_factor_and_stay_submerged() {
    let g = Generator::new(42, Mode::Gameplay, GenVersion::V1DevW).unwrap();
    // Exact coordinates from the user's 0_4_4TC screenshots:
    // (-70, -327) = rift shelf near spawn, (-870, -2134) = lukewarm_ocean coast.
    for &(x, z) in &[(-70.0, -327.0), (-870.0, -2134.0)] {
        let sample = g.world_sample_fast(x, z).expect("sample");
        let h = sample.height;
        let biome = sample.class.cell.biome;
        assert!(
            biome.contains("ocean"),
            "expected ocean biome at ({x}, {z}), got {biome}"
        );
        assert!(
            h.surface_y <= SEA_LEVEL - 1.5,
            "({x}, {z}) ocean floor too shallow: y={:.2}",
            h.surface_y
        );
        // ВО2 (Блок 1): 3D-шум живёт и в океане — подводность держит не
        // глушение `calm`, а ванильный `factor` 3.95 (`26.4.1/factor.json`).
        assert_eq!(h.calm, 1.0, "({x}, {z}) ocean keeps live 3D noise");
        assert!(
            (VANILLA_OCEAN_FACTOR - 1e-9..=VANILLA_OCEAN_FACTOR + 1e-9)
                .contains(&h.factor),
            "({x}, {z}) ocean factor {} != vanilla 3.95",
            h.factor
        );
        // Worst-case `sloped_cheese` гарантированно отрицателен только для
        // глубокого дна (см. GUARANTEED_FLOOR_Y); здесь проверяем точную
        // ванильную формулу при измеренном максимуме шума.
        if h.surface_y <= GUARANTEED_FLOOR_Y {
            let density_63 =
                sloped_cheese_worst_case(63.0, h.offset, h.factor, h.jaggedness, h.calm);
            assert!(
                density_63 < 0.0,
                "({x}, {z}) deep ocean can emerge above water: sloped_cheese(63)={density_63:.4}"
            );
        }
    }
}

#[test]
fn dry_lake_shore_points_are_no_longer_river_biome() {
    let g = Generator::new(42, Mode::Gameplay, GenVersion::V1DevW).unwrap();
    for &(x, z) in &[(-10811.0, -4109.0), (-10811.0, -4049.0), (-10711.0, -4109.0)] {
        let sample = g.world_sample_fast(x, z).expect("sample");
        let h = sample.height;
        let wet = is_column_wet(h.surface_y, h.water_y, h.water_strength);
        let biome = sample.class.cell.biome;
        if !wet {
            assert!(
                !is_water_biome(biome),
                "({x}, {z}) dry (y={:.2}, water_y={:.2}, strength={:.2}) got water biome {biome}",
                h.surface_y,
                h.water_y,
                h.water_strength
            );
            assert!(
                sample.vanilla.c >= g.params().climate.ocean_c_threshold,
                "({x}, {z}) dry got ocean C={:.4}",
                sample.vanilla.c
            );
        }
    }
}

#[test]
fn grid_has_no_dry_water_biomes_across_seeds() {
    for &seed in &[42_i64, 1, 2, 4, 5, 7] {
        let g = Generator::new(seed, Mode::Gameplay, GenVersion::V1DevW).unwrap();
        let mut dry_water = Vec::new();
        let mut dry_ocean_c = Vec::new();
        let mut wet_water_biomes = 0usize;
        for gx in -6..=6 {
            for gz in -6..=6 {
                let x = gx as f64 * 600.0 + 37.0;
                let z = gz as f64 * 600.0 - 19.0;
                let Some(sample) = g.world_sample_fast(x, z) else {
                    continue;
                };
                let h = sample.height;
                let wet = is_column_wet(h.surface_y, h.water_y, h.water_strength);
                let biome = sample.class.cell.biome;
                if is_water_biome(biome) {
                    if wet {
                        wet_water_biomes += 1;
                    } else {
                        dry_water.push((x, z, biome, h.surface_y, h.water_y, h.water_strength));
                    }
                }
                if !wet && sample.vanilla.c < g.params().climate.ocean_c_threshold {
                    dry_ocean_c.push((x, z, sample.vanilla.c, h.surface_y));
                }
                // Гарантия непрорастания — только для глубокого океана
                // (GUARANTEED_FLOOR_Y): как в ванили 26.4.1, на полке
                // в худшем случае возможны редкие островки.
                if biome.contains("ocean") || sample.vanilla.c < g.params().climate.ocean_c_threshold
                {
                    if h.surface_y <= GUARANTEED_FLOOR_Y {
                        let d63 =
                            sloped_cheese_worst_case(63.0, h.offset, h.factor, h.jaggedness, h.calm);
                        if d63 >= 0.0 {
                            dry_ocean_c.push((x, z, d63, h.surface_y));
                        }
                    }
                }
            }
        }
        assert!(
            dry_water.is_empty(),
            "seed {seed}: found dry water biomes: {:?}",
            &dry_water[..dry_water.len().min(5)]
        );
        assert!(
            dry_ocean_c.is_empty(),
            "seed {seed}: found dry ocean C: {:?}",
            &dry_ocean_c[..dry_ocean_c.len().min(5)]
        );
        assert!(wet_water_biomes > 0, "seed {seed}: no wet water biomes sampled");
    }
}

/// ВО2 (Блок 1): у берега не должно оставаться «срезанных ножом» вертикальных
/// стен и отдельно стоящих шпилей/перегородок — они росли из жёстких булевых
/// порогов `c = threshold` и `e = shore_cliff_e` в `sample_micro`.
#[test]
fn shore_has_no_vertical_cliff_jumps_or_blades() {
    let g = Generator::new(42, Mode::Gameplay, GenVersion::V1DevW).unwrap();
    let profile = |x0: i64, x1: i64, z: i64| -> Vec<f64> {
        (x0..=x1)
            .step_by(2)
            .map(|x| {
                g.world_sample_fast(x as f64, z as f64)
                    .expect("sample")
                    .height
                    .surface_y
            })
            .collect()
    };
    let worst_step = |ys: &[f64]| -> f64 {
        ys.windows(2)
            .map(|w| (w[1] - w[0]).abs())
            .fold(0.0_f64, f64::max)
    };

    // Бывший забор из шпилей у (-2771, -127): раньше шаг был +41 / −42.
    let spikes = profile(-2740, -2680, -96);
    let spikes_step = worst_step(&spikes);
    assert!(
        spikes_step <= 10.0,
        "(-2740..-2680, -96): скачок {spikes_step:.1} блоков (> 10)"
    );

    // Бывшая каменная перегородка у (-1646, 1836): раньше скачок +17 до 83.5.
    let wall = profile(-1680, -1635, 1872);
    let wall_step = worst_step(&wall);
    assert!(
        wall_step <= 8.0,
        "(-1680..-1635, 1872): скачок {wall_step:.1} блоков (> 8)"
    );
    let bump = profile(-1660, -1640, 1872);
    let peak = bump.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    assert!(
        peak <= 76.0,
        "(-1660..-1640, 1872): отдельный горб {peak:.1} > 76.0"
    );
}

/// ВО2 (Блок 2): наружная полка поймы у (2394, -1417) держала 7-блочный
/// обрыв-«губу» (122.8 → 115.8): `protect_floor` тянул защиту на 12 блоков
/// и растягивал её со `decay = 0.5`. Радиус урезан до 3 блоков, затухание
/// ускорено до 1.5 — спуск должен идти плавно, а не обрывом.
#[test]
fn floodplain_shelf_has_no_sharp_lip() {
    let g = Generator::new(42, Mode::Gameplay, GenVersion::V1DevW).unwrap();
    let ys: Vec<f64> = (2380..=2405)
        .map(|x| {
            g.world_sample_fast(x as f64, -1417.0)
                .expect("sample")
                .height
                .surface_y
        })
        .collect();
    let worst1 = ys
        .windows(2)
        .map(|w| (w[1] - w[0]).abs())
        .fold(0.0_f64, f64::max);
    let worst2 = ys
        .windows(3)
        .map(|w| (w[2] - w[0]).abs())
        .fold(0.0_f64, f64::max);
    let profile = ys
        .iter()
        .enumerate()
        .map(|(i, y)| format!("{}:{y:.1}", 2380 + i))
        .collect::<Vec<_>>()
        .join(" ");
    assert!(
        worst1 <= 5.0,
        "(2380..2405, -1417): шаг в одну колонку {worst1:.1} блоков (> 5) — обрыв; {profile}"
    );
    assert!(
        worst2 <= 7.0,
        "(2380..2405, -1417): шаг в две колонки {worst2:.1} блоков (> 7) — губа; {profile}"
    );
}
