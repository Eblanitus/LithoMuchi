//! `bank-relief`: измеритель дефектов берегов рек («губы», «окопы», утечки)
//! на **реальном** рельефе игры (гладкий `offset` + ванильный 3D-шум `calm *
//! old_blended_noise` + `jagged` + слайды + 4×8 интерполяция).
//!
//! Доступен только с cargo feature `vanilla-noise` (использует `horizon-core`
//! из локального SDK Horizon). Генерацию не меняет.

use litho_core::hydrology::SurfaceKind;
use litho_core::{Field, GenVersion, Generator, Mode};

use crate::vanilla_noise::VanillaTerrain;

/// Точки из игровых скриншотов автора (сид 42, `gameplay`, `v1-dev-w`).
const AUTHOR_POINTS: [(&str, i32, i32); 4] = [
    ("губа 1", -10661, -2675),
    ("губа 2", -10706, -2724),
    ("окоп", -10894, -2876),
    ("родник", -10451, -1338),
];

#[derive(Clone, Debug)]
struct Defect {
    x: i32,
    z: i32,
    real_y: i32,
    smooth_y: f64,
    level: i32,
    outer_y: i32,
    calm: f64,
    amount: i32,
    /// Направление от ближайшей воды наружу (единичный целочисленный шаг).
    nx: i32,
    nz: i32,
    /// Ссылка на ближайшую мокрую колонку реки.
    wx: i32,
    wz: i32,
}

#[derive(Clone, Copy, Debug)]
struct WetCell {
    x: i32,
    z: i32,
    level: i32,
}

/// Запуск команды `litho-sandbox bank-relief`.
pub fn run(
    seed: i64,
    mode: Mode,
    version: GenVersion,
    center: (f64, f64),
    size: usize,
    step: usize,
) -> Result<(), String> {
    let generator = Generator::new(seed, mode, version).map_err(|e| e.to_string())?;
    let terrain = VanillaTerrain::new(seed)?;
    let step_i = step.max(1) as i32;
    let half = (size / 2) as i32;
    let cx = center.0.round() as i32;
    let cz = center.1.round() as i32;
    let x0 = cx - half;
    let z0 = cz - half;
    let nx = (size / step.max(1)).max(1);
    let nz = nx;

    println!(
        "bank-relief: seed={seed} mode={mode:?} version={version:?} center=({cx},{cz}) size={size} step={step_i} grid={nx}x{nz}"
    );

    // 1. Быстрый проход по сетке: отмечаем мокрые колонки рек (и их уровень),
    // а `real_surface_y` считаем только там, где есть река или её окрестность.
    let mut is_river = vec![false; nx * nz];
    let mut river_level = vec![i32::MIN; nx * nz];
    let mut wet_count = 0u64;
    for gz in 0..nz {
        let z = z0 + gz as i32 * step_i;
        for gx in 0..nx {
            let x = x0 + gx as i32 * step_i;
            let col = generator.water_column(x as f64, z as f64);
            if col.kind == SurfaceKind::River && col.bed < col.level {
                let idx = gz * nx + gx;
                is_river[idx] = true;
                river_level[idx] = col.level;
                wet_count += 1;
            }
        }
    }

    // 2. Помечаем все ячейки вблизи мокрого русла и считаем реальную высоту
    // только в полосе вокруг рек (экономит >90 % времени на окнах 1024–2048).
    let pad = ((6 + step_i - 1) / step_i).max(1);
    let mut near_river = vec![false; nx * nz];
    for gz in 0..nz {
        for gx in 0..nx {
            if !is_river[gz * nx + gx] {
                continue;
            }
            let z_lo = (gz as i32 - pad).max(0) as usize;
            let z_hi = (gz as i32 + pad).min(nz as i32 - 1) as usize;
            let x_lo = (gx as i32 - pad).max(0) as usize;
            let x_hi = (gx as i32 + pad).min(nx as i32 - 1) as usize;
            for zz in z_lo..=z_hi {
                let row = zz * nx;
                for xx in x_lo..=x_hi {
                    near_river[row + xx] = true;
                }
            }
        }
    }

    // Для точного расчёта 1-блочного края при `step == 1` берём единый `surface_rect`
    // по всему окну только если окно разумное, иначе считаем точечно по полосе.
    let mut real_grid = vec![i32::MIN; nx * nz];
    let mut bank_candidates = 0u64;
    let mut lip_total = 0u64;
    let mut trench_total = 0u64;
    let mut leak_total = 0u64;
    let mut edge_level_total = 0u64;
    let mut edge_total = 0u64;
    let mut lips: Vec<Defect> = Vec::new();
    let mut trenches: Vec<Defect> = Vec::new();
    let mut leaks: Vec<Defect> = Vec::new();

    if step_i == 1 && nx * nz <= 2_100_000 {
        // Пакетный расчёт на латтисе 4×8 (быстрый даже на 1024×1024).
        let rect = terrain.surface_rect(&generator, x0, z0, nx, nz, 1);
        for i in 0..nx * nz {
            if near_river[i] {
                real_grid[i] = rect[i];
            }
        }
    } else {
        for gz in 0..nz {
            let z = z0 + gz as i32 * step_i;
            for gx in 0..nx {
                let idx = gz * nx + gx;
                if near_river[idx] {
                    let x = x0 + gx as i32 * step_i;
                    real_grid[idx] = terrain.real_surface_y(&generator, x, z);
                }
            }
        }
    }

    // Для `step == 1` анализируем напрямую по сетке; для `step > 1` делаем
    // точечную 1-блочную проверку вокруг найденных мокрых ячеек (без ложных скачков от шага).
    if step_i == 1 {
        for gz in 0..nz {
            let z = z0 + gz as i32;
            for gx in 0..nx {
                let idx = gz * nx + gx;
                if is_river[idx] {
                    continue;
                }
                if !near_river[idx] {
                    continue;
                }
                let x = x0 + gx as i32;
                let Some((wet, dist_sq)) =
                    nearest_river_in_grid(&is_river, &river_level, nx, nz, gx, gz, x0, z0, 3)
                else {
                    continue;
                };
                let real_y = real_grid[idx];
                let sample_smooth = generator
                    .sample(x as f64, z as f64)
                    .map(|s| s.world.height.surface_y)
                    .unwrap_or(real_y as f64);
                let calm = generator.field_column(Field::Calm, x as f64, z as f64);

                bank_candidates += 1;

                // Вектор от воды наружу (нормаль к берегу).
                let dx = x - wet.x;
                let dz = z - wet.z;
                let (dir_x, dir_z) = unit_step(dx, dz);

                // Утечка: соседняя (в 1 блоке) сухая колонка ниже зеркала воды.
                if dist_sq == 1 {
                    edge_total += 1;
                    if real_y < wet.level - 1 {
                        leak_total += 1;
                        leaks.push(Defect {
                            x,
                            z,
                            real_y,
                            smooth_y: sample_smooth,
                            level: wet.level,
                            outer_y: real_y,
                            calm,
                            amount: wet.level - real_y,
                            nx: dir_x,
                            nz: dir_z,
                            wx: wet.x,
                            wz: wet.z,
                        });
                    } else if real_y == wet.level - 1 {
                        edge_level_total += 1;
                    }
                } else if dist_sq <= 4 {
                    edge_total += 1;
                }

                // Окоп: в 1–2 блоках по горизонтали от уреза реальная поверхность выше уреза ≥ 4.
                if dist_sq <= 4 && real_y - wet.level >= 4 {
                    trench_total += 1;
                    trenches.push(Defect {
                        x,
                        z,
                        real_y,
                        smooth_y: sample_smooth,
                        level: wet.level,
                        outer_y: real_y,
                        calm,
                        amount: real_y - wet.level,
                        nx: dir_x,
                        nz: dir_z,
                        wx: wet.x,
                        wz: wet.z,
                    });
                }

                // Губа: сухая колонка в пределах 3 блоков от мокрого русла выше
                // ближайшей сухой земли в 2–4 блоках наружу по нормали на ≥ 2 блока,
                // и сама выше уреза воды.
                if real_y > wet.level && (dir_x != 0 || dir_z != 0) {
                    let mut min_outer = i32::MAX;
                    for k in 2..=4 {
                        let ox = x + dir_x * k;
                        let oz = z + dir_z * k;
                        let ogx = ox - x0;
                        let ogz = oz - z0;
                        if ogx < 0 || ogz < 0 || ogx >= nx as i32 || ogz >= nz as i32 {
                            continue;
                        }
                        let oidx = ogz as usize * nx + ogx as usize;
                        if is_river[oidx] {
                            continue;
                        }
                        let oy = if real_grid[oidx] != i32::MIN {
                            real_grid[oidx]
                        } else {
                            terrain.real_surface_y(&generator, ox, oz)
                        };
                        min_outer = min_outer.min(oy);
                    }
                    if min_outer < i32::MAX && real_y - min_outer >= 2 {
                        lip_total += 1;
                        lips.push(Defect {
                            x,
                            z,
                            real_y,
                            smooth_y: sample_smooth,
                            level: wet.level,
                            outer_y: min_outer,
                            calm,
                            amount: real_y - min_outer,
                            nx: dir_x,
                            nz: dir_z,
                            wx: wet.x,
                            wz: wet.z,
                        });
                    }
                }
            }
        }
    } else {
        // Режим `step > 1`: берём каждую найденную мокрую колонку и проверяем
        // её реальное 1-блочное окружение по 4 направлениям.
        for gz in 0..nz {
            let wz = z0 + gz as i32 * step_i;
            for gx in 0..nx {
                let idx = gz * nx + gx;
                if !is_river[idx] {
                    continue;
                }
                let wx = x0 + gx as i32 * step_i;
                let level = river_level[idx];
                for &(dir_x, dir_z) in &[(1, 0), (-1, 0), (0, 1), (0, -1)] {
                    // Проверим полосу 1..=3 блока от мокрой ячейки в сторону берега.
                    let mut found_dry = false;
                    for d in 1..=3_i32 {
                        let x = wx + dir_x * d;
                        let z = wz + dir_z * d;
                        let col = generator.water_column(x as f64, z as f64);
                        if col.kind == SurfaceKind::River && col.bed < col.level {
                            continue;
                        }
                        let real_y = terrain.real_surface_y(&generator, x, z);
                        let smooth_y = generator
                            .sample(x as f64, z as f64)
                            .map(|s| s.world.height.surface_y)
                            .unwrap_or(real_y as f64);
                        let calm = generator.field_column(Field::Calm, x as f64, z as f64);
                        bank_candidates += 1;
                        if d <= 2 {
                            edge_total += 1;
                        }
                        if d == 1 && !found_dry && real_y < level - 1 {
                            leak_total += 1;
                            leaks.push(Defect {
                                x,
                                z,
                                real_y,
                                smooth_y,
                                level,
                                outer_y: real_y,
                                calm,
                                amount: level - real_y,
                                nx: dir_x,
                                nz: dir_z,
                                wx,
                                wz,
                            });
                        } else if d == 1 && !found_dry && real_y == level - 1 {
                            edge_level_total += 1;
                        }
                        if d <= 2 && real_y - level >= 4 {
                            trench_total += 1;
                            trenches.push(Defect {
                                x,
                                z,
                                real_y,
                                smooth_y,
                                level,
                                outer_y: real_y,
                                calm,
                                amount: real_y - level,
                                nx: dir_x,
                                nz: dir_z,
                                wx,
                                wz,
                            });
                        }
                        if real_y > level {
                            let mut min_outer = i32::MAX;
                            for k in 2..=4_i32 {
                                let ox = x + dir_x * k;
                                let oz = z + dir_z * k;
                                let ocol = generator.water_column(ox as f64, oz as f64);
                                if ocol.kind == SurfaceKind::River && ocol.bed < ocol.level {
                                    continue;
                                }
                                min_outer = min_outer.min(terrain.real_surface_y(&generator, ox, oz));
                            }
                            if min_outer < i32::MAX && real_y - min_outer >= 2 {
                                lip_total += 1;
                                lips.push(Defect {
                                    x,
                                    z,
                                    real_y,
                                    smooth_y,
                                    level,
                                    outer_y: min_outer,
                                    calm,
                                    amount: real_y - min_outer,
                                    nx: dir_x,
                                    nz: dir_z,
                                    wx,
                                    wz,
                                });
                            }
                        }
                        found_dry = true;
                    }
                }
            }
        }
    }

    let pct = |num: u64, den: u64| {
        if den == 0 {
            0.0
        } else {
            100.0 * num as f64 / den as f64
        }
    };
    println!(
        "колонок={total} речных={wet_count} береговых={bank_candidates} (кромка 1-2 бл.: {edge_total})",
        total = nx * nz
    );
    println!(
        "губы (≥2 бл. выше земли за берегом): {lip_total} ({:.2} % от береговых)",
        pct(lip_total, bank_candidates)
    );
    println!(
        "окопы (≥4 бл. выше воды в 1-2 бл.):   {trench_total} ({:.2} % от кромки)",
        pct(trench_total, edge_total)
    );
    println!(
        "утечки настоящие (real < level - 1): {leak_total} ({:.2} % от кромки)",
        pct(leak_total, edge_total)
    );
    println!(
        "кромка вровень (real == level - 1):  {edge_level_total} ({:.2} % от кромки, справочно)",
        pct(edge_level_total, edge_total)
    );

    lips.sort_by(|a, b| b.amount.cmp(&a.amount).then_with(|| (a.x, a.z).cmp(&(b.x, b.z))));
    trenches.sort_by(|a, b| b.amount.cmp(&a.amount).then_with(|| (a.x, a.z).cmp(&(b.x, b.z))));
    leaks.sort_by(|a, b| b.amount.cmp(&a.amount).then_with(|| (a.x, a.z).cmp(&(b.x, b.z))));

    print_top("ГУБЫ", &lips, 20);
    print_top("ОКОПЫ", &trenches, 20);
    print_top("УТЕЧКИ", &leaks, 20);

    // ASCII-профили для 3 худших (по приоритету: губа, окоп, утечка — или топ-3 губ/окопов).
    let mut profile_targets: Vec<(&str, &Defect)> = Vec::new();
    for d in lips.iter().take(2) {
        profile_targets.push(("губа", d));
    }
    for d in trenches.iter().take(2) {
        if profile_targets.len() >= 3 {
            break;
        }
        profile_targets.push(("окоп", d));
    }
    if profile_targets.len() < 3 {
        for d in leaks.iter().take(3 - profile_targets.len()) {
            profile_targets.push(("утечка", d));
        }
    }
    for (kind, d) in profile_targets {
        print_ascii_profile(&generator, &terrain, kind, d);
    }

    println!("\n=== Разбор 4 точек автора ===");
    for &(label, x, z) in &AUTHOR_POINTS {
        inspect_author_point(&generator, &terrain, label, x, z);
    }

    Ok(())
}

fn nearest_river_in_grid(
    is_river: &[bool],
    river_level: &[i32],
    nx: usize,
    nz: usize,
    gx: usize,
    gz: usize,
    x0: i32,
    z0: i32,
    radius: i32,
) -> Option<(WetCell, i32)> {
    let mut best: Option<(WetCell, i32)> = None;
    let r2 = radius * radius;
    for dz in -radius..=radius {
        let zz = gz as i32 + dz;
        if zz < 0 || zz >= nz as i32 {
            continue;
        }
        for dx in -radius..=radius {
            let d2 = dx * dx + dz * dz;
            if d2 == 0 || d2 > r2 {
                continue;
            }
            let xx = gx as i32 + dx;
            if xx < 0 || xx >= nx as i32 {
                continue;
            }
            let idx = zz as usize * nx + xx as usize;
            if !is_river[idx] {
                continue;
            }
            let cell = WetCell {
                x: x0 + xx,
                z: z0 + zz,
                level: river_level[idx],
            };
            match best {
                None => best = Some((cell, d2)),
                Some((_, bd)) if d2 < bd => best = Some((cell, d2)),
                _ => {}
            }
        }
    }
    best
}

fn unit_step(dx: i32, dz: i32) -> (i32, i32) {
    if dx.abs() >= dz.abs() {
        (dx.signum(), 0)
    } else {
        (0, dz.signum())
    }
}

fn print_top(title: &str, items: &[Defect], limit: usize) {
    println!("\n--- Топ-{limit} {title} (всего {}) ---", items.len());
    // Дедуплицируем близкие точки (шаг ≥ 8 бл.), чтобы топ показывал разные места.
    let mut shown: Vec<&Defect> = Vec::new();
    for item in items {
        let too_close = shown
            .iter()
            .any(|prev| (prev.x - item.x).abs() < 8 && (prev.z - item.z).abs() < 8);
        if too_close {
            continue;
        }
        shown.push(item);
        if shown.len() >= limit {
            break;
        }
    }
    for (i, d) in shown.iter().enumerate() {
        println!(
            "  {:2}. ({:7},{:7}) Δ={:+3} real={:3} smooth={:6.2} level={:3} outer={:3} calm={:.3} (вода {},{})",
            i + 1,
            d.x,
            d.z,
            d.amount,
            d.real_y,
            d.smooth_y,
            d.level,
            d.outer_y,
            d.calm,
            d.wx,
            d.wz
        );
    }
}

fn print_ascii_profile(generator: &Generator, terrain: &VanillaTerrain, kind: &str, d: &Defect) {
    let (dx, dz) = if d.nx != 0 || d.nz != 0 {
        (d.nx, d.nz)
    } else {
        (1, 0)
    };
    println!(
        "\n--- Профиль [{kind}] у ({},{}) Δ={} (вода {},{} урез={}) ---",
        d.x, d.z, d.amount, d.wx, d.wz, d.level
    );
    let mut rows = Vec::new();
    for k in -6..=8_i32 {
        let x = d.wx + dx * k;
        let z = d.wz + dz * k;
        let real_y = terrain.real_surface_y(generator, x, z);
        let col = generator.water_column(x as f64, z as f64);
        let wet = col.kind == SurfaceKind::River && col.bed < col.level;
        let smooth_y = generator
            .sample(x as f64, z as f64)
            .map(|s| s.world.height.surface_y)
            .unwrap_or(real_y as f64);
        rows.push((k, x, z, real_y, smooth_y, wet, col.level));
    }
    let y_min = rows
        .iter()
        .map(|r| r.3.min(d.level) - 2)
        .min()
        .unwrap_or(d.level - 4);
    let y_max = rows
        .iter()
        .map(|r| r.3.max(d.level) + 1)
        .max()
        .unwrap_or(d.level + 4)
        .min(y_min + 22);
    for y in (y_min..=y_max).rev() {
        let mut line = format!("{y:4} |");
        for &(_, _, _, real_y, _, wet, wlvl) in &rows {
            let ch = if wet && y <= wlvl && y > real_y {
                '~'
            } else if y <= real_y {
                '#'
            } else {
                ' '
            };
            line.push(ch);
            line.push(' ');
        }
        println!("{line}");
    }
    let mut axis = "      ".to_string();
    for &(k, _, _, _, _, _, _) in &rows {
        if k == 0 {
            axis.push_str("W ");
        } else if k.abs() <= 9 {
            axis.push_str(&format!("{:+}", k));
        } else {
            axis.push_str(". ");
        }
    }
    println!("{axis}");
    for &(k, x, z, real_y, smooth_y, wet, wlvl) in &rows {
        let mark = if wet { format!("W{wlvl}") } else { "  .".into() };
        println!("  k={k:+2} ({x:7},{z:7}) real={real_y:3} smooth={smooth_y:6.2} {mark}");
    }
}

fn inspect_author_point(generator: &Generator, terrain: &VanillaTerrain, label: &str, x: i32, z: i32) {
    let real_y = terrain.real_surface_y(generator, x, z);
    let sample = generator.sample(x as f64, z as f64);
    let smooth_y = sample.as_ref().map(|s| s.world.height.surface_y).unwrap_or(f64::NAN);
    let calm = generator.field_column(Field::Calm, x as f64, z as f64);
    let col = generator.water_column(x as f64, z as f64);
    // Ищем ближайшую мокрую речную колонку в радиусе 10 блоков.
    let mut nearest: Option<(i32, i32, i32, i32)> = None;
    for dz in -10..=10_i32 {
        for dx in -10..=10_i32 {
            let d2 = dx * dx + dz * dz;
            if d2 == 0 || d2 > 100 {
                continue;
            }
            let wx = x + dx;
            let wz = z + dz;
            let wc = generator.water_column(wx as f64, wz as f64);
            if wc.kind == SurfaceKind::River && wc.bed < wc.level {
                match nearest {
                    None => nearest = Some((wx, wz, wc.level, d2)),
                    Some((_, _, _, bd)) if d2 < bd => nearest = Some((wx, wz, wc.level, d2)),
                    _ => {}
                }
            }
        }
    }
    println!(
        "\n[{label}] ({x}, {z}): real={real_y} smooth={smooth_y:.2} calm={calm:.3} kind={:?} level={} bed={}",
        col.kind, col.level, col.bed
    );
    if let Some((wx, wz, level, d2)) = nearest {
        let dist = (d2 as f64).sqrt();
        let (dir_x, dir_z) = unit_step(x - wx, z - wz);
        let mut min_outer = i32::MAX;
        if dir_x != 0 || dir_z != 0 {
            for k in 2..=4_i32 {
                let ox = x + dir_x * k;
                let oz = z + dir_z * k;
                min_outer = min_outer.min(terrain.real_surface_y(generator, ox, oz));
            }
        }
        let lip = if min_outer < i32::MAX {
            real_y - min_outer
        } else {
            0
        };
        let trench = real_y - level;
        println!(
            "  ближайшая вода: ({wx},{wz}) dist={dist:.2} level={level} | над_водой={trench:+} губа={lip:+} (outer={min_outer})"
        );
        let d = Defect {
            x,
            z,
            real_y,
            smooth_y,
            level,
            outer_y: min_outer,
            calm,
            amount: trench.max(lip),
            nx: dir_x,
            nz: dir_z,
            wx,
            wz,
        };
        print_ascii_profile(generator, terrain, label, &d);
    } else {
        println!("  в радиусе 10 блоков мокрой реки нет");
    }
}
