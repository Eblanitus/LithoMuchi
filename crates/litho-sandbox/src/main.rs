//! Песочница Litospherity: карты, метрики, атлас и пробы (план 12.2).

mod acceptance;
mod belts;
mod biome_lines;
mod height;
mod height_stats;
mod json;
mod palette;
mod plan_metrics;
mod png;
mod point_lake_cost;
mod render;
mod s0_node_cost;
mod shores;
mod tune;
#[cfg(feature = "vanilla-noise")]
mod bank_relief;
#[cfg(feature = "vanilla-noise")]
mod vanilla_noise;
mod vanilla_biomes;
mod walls;
mod water;
mod water_stats;

use std::path::Path;
use std::time::Instant;

use height::{HeightModel, HeightSource};
use litho_core::channel::{ReachEnd, ReachKind};
use litho_core::drainage::{DepressionKind, DrainageOutlet};
use litho_core::lake::LakeKind;
use litho_core::water_profile::WaterBody;
use litho_core::{Field, GenVersion, Generator, Mode, Params};
use render::{LAYERS, RenderOptions};

/// 16 сидов для `sweep` (12.5, Э1h): и отрицательные, и большие значения.
const SWEEP_SEEDS: [i64; 16] = [
    0,
    1,
    2,
    7,
    42,
    123,
    777,
    1234,
    2024,
    12_345,
    54_321,
    99_999,
    -1,
    -42,
    -123_456_789,
    987_654_321,
];

fn value(args: &[String], flag: &str) -> Option<String> {
    args.iter()
        .position(|arg| arg == flag)
        .and_then(|index| args.get(index + 1).cloned())
}

fn parse_pair(text: &str) -> Result<(f64, f64), String> {
    let mut parts = text.split(',');
    let a = parts.next().unwrap_or("").trim();
    let b = parts
        .next()
        .ok_or("нужны две координаты через запятую")?
        .trim();
    let x = a
        .parse::<f64>()
        .map_err(|e| format!("координата '{a}': {e}"))?;
    let z = b
        .parse::<f64>()
        .map_err(|e| format!("координата '{b}': {e}"))?;
    if !x.is_finite() || !z.is_finite() || parts.next().is_some() {
        return Err("нужны две конечные координаты через запятую".into());
    }
    Ok((x, z))
}

fn options_from(args: &[String]) -> Result<RenderOptions, String> {
    let seed = match value(args, "--seed") {
        Some(text) => text.parse::<i64>().map_err(|e| format!("--seed: {e}"))?,
        None => 42,
    };
    let mode = match value(args, "--mode") {
        Some(text) => Mode::parse(&text).ok_or_else(|| format!("неизвестный режим '{text}'"))?,
        None => Mode::Gameplay,
    };
    let version = match value(args, "--version") {
        Some(text) => {
            GenVersion::parse(&text).ok_or_else(|| format!("неизвестная версия '{text}'"))?
        }
        None => GenVersion::V0,
    };
    let (center_x, center_z) = match value(args, "--center") {
        Some(text) => parse_pair(&text)?,
        None => (0.0, 0.0),
    };
    let size = match value(args, "--size") {
        Some(text) => text.parse::<usize>().map_err(|e| format!("--size: {e}"))?,
        None => 512,
    };
    let bpp = match value(args, "--bpp") {
        Some(text) => text.parse::<f64>().map_err(|e| format!("--bpp: {e}"))?,
        None => match mode {
            Mode::Scientific => 64.0,
            Mode::Gameplay => 16.0,
        },
    };
    let path_fast = match value(args, "--path") {
        Some(text) if text == "reference" => false,
        Some(text) if text == "fast" => true,
        Some(text) => {
            return Err(format!(
                "--path: ожидалось reference|fast, получено '{text}'"
            ));
        }
        None => false,
    };
    if size == 0 || !bpp.is_finite() || bpp <= 0.0 {
        return Err("--size должен быть > 0, --bpp строго > 0".to_string());
    }
    Ok(RenderOptions {
        seed,
        mode,
        version,
        center_x,
        center_z,
        size,
        bpp,
        path_fast,
        pv: args.iter().any(|arg| arg == "--pv"),
    })
}

fn generator(opts: &RenderOptions) -> Result<Generator, String> {
    tune::generator(opts.seed, opts.mode, opts.version)
}

fn height_source(args: &[String]) -> Result<Option<HeightSource>, String> {
    let data = value(args, "--game-data");
    let synthetic = args.iter().any(|arg| arg == "--synthetic-height");
    match (data, synthetic) {
        (Some(_), true) => Err("--game-data и --synthetic-height взаимоисключающи".into()),
        (Some(path), false) => Ok(Some(HeightSource::GameData(path.into()))),
        (None, true) => Ok(Some(HeightSource::Synthetic)),
        (None, false) => Ok(None),
    }
}

/// T144: v1-dev по умолчанию показывает собственную высоту ядра; явные
/// --game-data/--synthetic-height остаются явным переопределением предпросмотра.
fn height_model_for(args: &[String], opts: &RenderOptions) -> Result<Option<HeightModel>, String> {
    if let Some(source) = height_source(args)? {
        return Ok(Some(HeightModel::load(source)?));
    }
    if opts.version.is_water_relief_dev() {
        return Ok(Some(HeightModel::load(HeightSource::Owned)?));
    }
    Ok(None)
}

fn cmd_render(args: &[String]) -> Result<(), String> {
    let opts = options_from(args)?;
    let layers = match value(args, "--layers") {
        Some(text) if text == "all" => LAYERS
            .iter()
            .filter(|layer| {
                !matches!(**layer, "channels" | "lakes" | "hydrology" | "relief")
                    || opts.version.is_water_relief_dev()
            })
            .map(|layer| (*layer).to_string())
            .collect(),
        Some(text) => text.split(',').map(|s| s.trim().to_string()).collect(),
        None => vec!["plates".to_string()],
    };
    let out = value(args, "--out").unwrap_or_else(|| "out".to_string());
    let dir = Path::new(&out);
    std::fs::create_dir_all(dir).map_err(|e| format!("не могу создать '{out}': {e}"))?;
    let params_hash = Params::defaults(opts.version, opts.mode).params_hash();
    let height = height_model_for(args, &opts)?;
    if layers.iter().any(|layer| layer == "vanilla-height") && height.is_none() {
        return Err(
            "слой vanilla-height для v0 требует --game-data ПУТЬ или явный --synthetic-height; v1-dev использует собственную высоту автоматически".into(),
        );
    }
    for layer in layers {
        let image = render::render_layer_with_height(&opts, &layer, height.as_ref())?;
        let png_path = dir.join(format!("{layer}.png"));
        png::write_png(&png_path, &image).map_err(|e| {
            let path = png_path.display();
            format!("запись '{path}': {e}")
        })?;
        let json_path = dir.join(format!("{layer}.json"));
        let meta_opts = render::options_for_layer(&opts, &layer);
        std::fs::write(
            &json_path,
            render::metadata_with_height(&meta_opts, &layer, params_hash, height.as_ref()),
        )
        .map_err(|e| {
            let path = json_path.display();
            format!("запись '{path}': {e}")
        })?;
        println!("{layer}: {}", png_path.display());
    }
    Ok(())
}

fn cmd_probe(args: &[String]) -> Result<(), String> {
    let opts = options_from(args)?;
    let at = value(args, "--at").ok_or("нужно --at x,z")?;
    let (x, z) = parse_pair(&at)?;
    println!("{}", render::probe_text(&opts, x, z)?);
    Ok(())
}

/// 10 точек вокруг точки появления для сверки с игрой (14.5, п. 2).
fn cmd_checkpoints(args: &[String]) -> Result<(), String> {
    let opts = options_from(args)?;
    let generator = generator(&opts)?;
    let shift = generator.spawn_shift();
    let l = opts.mode.l_blocks();
    println!(
        "p* = ({px}, {pz}) L = ({bx}, {bz}) блоков, params={hash:016x}",
        px = shift.x,
        pz = shift.z,
        bx = shift.x * l,
        bz = shift.z * l,
        hash = generator.params().params_hash(),
    );
    // Направления фиксированы таблицей: системная тригонометрия не нужна.
    let dirs = [
        (1.0_f64, 0.0_f64),
        (0.809, 0.588),
        (0.309, 0.951),
        (-0.309, 0.951),
        (-0.809, 0.588),
        (-1.0, 0.0),
        (-0.809, -0.588),
        (-0.309, -0.951),
        (0.309, -0.951),
        (0.809, -0.588),
    ];
    for (k, (dx, dz)) in dirs.iter().enumerate() {
        let radius = 200.0 + 150.0 * k as f64;
        let x = shift.x * l + dx * radius;
        let z = shift.z * l + dz * radius;
        println!("--- точка {k}: ({x:.0}, {z:.0}) ---");
        println!("{}", render::probe_text(&opts, x, z)?);
    }
    Ok(())
}

/// Скачки C/E/W между соседними блоками: команда `seams` (12.3, 12.5 В1).
/// Порог 14.2: соседние блоки не должны расходиться больше чем на 0.02.
/// Не ослабляется: это тот же порог, что и в `adjacent_blocks_are_continuous`.
const SEAM_LIMIT: f64 = 0.02;

/// Отношение «быстрый путь / эталон» на main 8d44a17: 989.3 / 917.1 = 1.079.
/// Допуск 2 % на шум разделяемого раннера; абсолютный бюджет 14.4 (150 мкс)
/// пока не выполнен и честно печатается отдельно (Д-019, пункт 5 в работе).
const BENCH_MAX_FAST_OVER_REF: f64 = 1.10;
/// К4 / шаг 6: замер на чанк 16×16 колонок. Цель по умолчанию — один кадр
/// 60 FPS; она предварительная и не согласована автором (tools/bench-targets.json).
const DEFAULT_CHUNK_TARGET_MS: f64 = 16.0;
const CHUNK_SIDE: usize = 16;
const CHUNK_REPEATS: usize = 3;

/// Разложение полей в худшей точке: видно, какой именно физический вклад
/// сделал скачок. Печатается всегда, в том числе когда `seams` пусто.
fn seam_components(generator: &Generator, x: f64, z: f64, label: &str) {
    let Some(crust) = generator.crust_sample(x, z) else {
        return;
    };
    let (d_ab, d_ac, w_b, w_c, nx, nz) = match generator.plate_sample(x, z) {
        Some(p) => (p.d_ab_l, p.d_ac_l, p.w_b, p.w_c, p.n_ab.x, p.n_ab.z),
        None => (f64::NAN, f64::NAN, 0.0, 0.0, f64::NAN, f64::NAN),
    };
    let c = litho_core::vanilla::continentalness(crust.e_km, crust.iota_l, generator.params());
    let k = crust.boundary_weights;
    println!(
        "  {label} ({x:.0},{z:.0}): C={c:.5} e={e:.5} κ={kap:.4} χ={chi:.3} ι={iota:.4} M={mnt:.3} Pl={pl:.3}",
        e = crust.e_km,
        kap = crust.kappa_l,
        chi = crust.chi,
        iota = crust.iota_l,
        mnt = crust.mountain,
        pl = crust.plateau,
    );
    println!(
        "    e = base {b:+.5} + границы {u:+.5} + точки {h:+.5} + деталь {d:+.5} км; \
         d_ab={dab:.4} d_ac={dac:.4} w_b={wb:.3} w_c={wc:.3} n=({nx:+.2},{nz:+.2})",
        b = crust.e_base_km,
        u = crust.boundary_u_km,
        h = crust.hotspot_km,
        d = crust.detail_km,
        dab = d_ab,
        dac = d_ac,
        wb = w_b,
        wc = w_c,
        nx = nx,
        nz = nz,
    );
    println!(
        "    плиты A/B/C = {p0}/{p1}/{p2}; χ_plate = [{c0:.2}, {c1:.2}, {c2:.2}]; \
         upper_is_a={up} sigma_b={sig:+.4}",
        p0 = crust.plate_ids[0],
        p1 = crust.plate_ids[1],
        p2 = crust.plate_ids[2],
        c0 = crust.chi_plates[0],
        c1 = crust.chi_plates[1],
        c2 = crust.chi_plates[2],
        up = crust.upper_is_a,
        sig = crust.sigma_b_l,
    );
    println!(
        "    k1..k7 = [{:.3}, {:.3}, {:.3}, {:.3}, {:.3}, {:.3}, {:.3}]",
        k[0], k[1], k[2], k[3], k[4], k[5], k[6]
    );
}

/// Полный скан карты, а не 100 точек юнит-теста: 64×64 узла с шагом 16
/// блоков, соседи по обеим осям для всех трёх полей. Возвращает ошибку при
/// любом превышении порога — это и есть обязательный гейт из Д-022.
/// Диагностика Д-059: `--ray-lattice ШАГ_L` подменяет шаг решётки луча
/// влаги быстрого пути (0 — луч из каждой колонки, как в эталоне).
fn with_ray_lattice(generator: Generator, args: &[String]) -> Result<Generator, String> {
    let Some(text) = value(args, "--ray-lattice") else {
        return Ok(generator);
    };
    let step = text
        .parse::<f64>()
        .map_err(|e| format!("--ray-lattice: {e}"))?;
    if !(0.0..=1.0).contains(&step) {
        return Err("--ray-lattice: шаг должен лежать в 0…1 L".to_string());
    }
    Ok(generator.with_ray_lattice(step))
}

/// Д-059: сверка быстрого пути с эталоном на сетке точек. Быстрый путь
/// v1-dev берёт луч влаги с решётки; здесь видно, сколько это стоит в μ,
/// осадках, полях T/H, высоте и классе зоны. `--min-zone-share X` делает
/// команду гейтом.
fn cmd_paths(args: &[String]) -> Result<(), String> {
    let opts = options_from(args)?;
    let generator = with_ray_lattice(generator(&opts)?, args)?;
    let n = match value(args, "--n") {
        Some(text) => text.parse::<usize>().map_err(|e| format!("--n: {e}"))?,
        None => 48,
    };
    let span_l = match value(args, "--span-l") {
        Some(text) => text.parse::<f64>().map_err(|e| format!("--span-l: {e}"))?,
        None => 40.0,
    };
    let min_share = value(args, "--min-zone-share")
        .map(|text| {
            text.parse::<f64>()
                .map_err(|e| format!("--min-zone-share: {e}"))
        })
        .transpose()?;
    if n == 0 || !span_l.is_finite() || span_l <= 0.0 {
        return Err("--n должен быть > 0, --span-l строго > 0".to_string());
    }
    let step = span_l * opts.mode.l_blocks() / n as f64;
    let names = ["μ", "P, мм", "T", "H", "C", "E", "W", "высота, блоков"];
    let mut errors: Vec<Vec<f64>> = vec![Vec::with_capacity(n * n); names.len()];
    let mut worst = [(0.0_f64, 0.0_f64, 0.0_f64); 8];
    let (mut total, mut same, mut land, mut land_same) = (0_usize, 0_usize, 0_usize, 0_usize);
    for j in 0..n {
        for i in 0..n {
            // Полблока сдвига: точки не попадают в узлы решётки луча.
            let x = (opts.center_x + (i as f64 - n as f64 * 0.5) * step).floor() + 0.5;
            let z = (opts.center_z + (j as f64 - n as f64 * 0.5) * step).floor() + 0.5;
            let (Some(reference), Some(fast)) = (
                generator
                    .try_sample_reference(x, z)
                    .map_err(|e| e.to_string())?,
                generator.try_sample(x, z).map_err(|e| e.to_string())?,
            ) else {
                continue;
            };
            total += 1;
            let zone_same = reference.zone == fast.zone;
            same += usize::from(zone_same);
            if !reference.world.is_ocean {
                land += 1;
                land_same += usize::from(zone_same);
            }
            let deltas = [
                reference.climate.precip.mu - fast.climate.precip.mu,
                reference.climate.precip.p_mm - fast.climate.precip.p_mm,
                reference.vanilla.t - fast.vanilla.t,
                reference.vanilla.h - fast.vanilla.h,
                reference.vanilla.c - fast.vanilla.c,
                reference.vanilla.e - fast.vanilla.e,
                reference.vanilla.w - fast.vanilla.w,
                reference.world.height.surface_y - fast.world.height.surface_y,
            ];
            for (k, delta) in deltas.iter().enumerate() {
                let delta = delta.abs();
                errors[k].push(delta);
                if delta > worst[k].0 {
                    worst[k] = (delta, x, z);
                }
            }
        }
    }
    if total == 0 {
        return Err("paths: в окне нет ни одной точки с плитой".to_string());
    }
    let share = same as f64 / total as f64;
    let land_share = if land == 0 {
        1.0
    } else {
        land_same as f64 / land as f64
    };
    println!(
        "paths ({version}, {mode}, сид {seed}): {total} точек, окно {span_l} L, шаг {step:.0} блоков",
        version = opts.version.as_str(),
        mode = opts.mode.as_str(),
        seed = opts.seed,
    );
    println!(
        "paths: зона совпала в {share:.4} точек; на суше {land_share:.4} ({land_same}/{land})"
    );
    let nodes = generator.ray_nodes();
    println!(
        "paths: узлов луча влаги {nodes} — {per:.4} на колонку (эталон: 1 луч на колонку)",
        per = nodes as f64 / total as f64
    );
    for (k, name) in names.iter().enumerate() {
        let list = &mut errors[k];
        list.sort_by(f64::total_cmp);
        let mean = list.iter().sum::<f64>() / list.len() as f64;
        let p95 = list[(list.len() - 1) * 95 / 100];
        let (max, x, z) = worst[k];
        println!("paths: |Δ {name}| среднее {mean:.5}, p95 {p95:.5}, max {max:.5} в ({x}, {z})");
    }
    match min_share {
        Some(min) if share < min => Err(format!(
            "paths: совпадение зон {share:.4} ниже требуемого {min}"
        )),
        _ => Ok(()),
    }
}

/// T77: подсчёт лавы аквиферов по выборке ячеек 64×40×64. Доля лавовых
/// ячеек у стыков плит (λ ≥ 0.5) против ячеек вдали (λ равна фону).
/// К11 / Д-119 (Ш1): счётчик «биом против пояса» по средней температуре.
fn cmd_belts(args: &[String]) -> Result<(), String> {
    let gate = args.iter().any(|a| a == "--gate");
    let all = args.iter().any(|a| a == "--all");
    let rest: Vec<String> = args
        .iter()
        .filter(|a| *a != "--gate" && *a != "--all")
        .cloned()
        .collect();
    let opts = options_from(&rest)?;
    if all {
        // Ш8: 16 приёмочных сидов × оба режима.
        let seeds = SWEEP_SEEDS;
        let modes = [Mode::Gameplay, Mode::Scientific];
        return belts::run_sweep(&seeds, &modes, opts.version);
    }
    let generator = generator(&opts)?;
    belts::run(&generator, gate)
}

fn cmd_biomes(args: &[String]) -> Result<(), String> {
    let opts = options_from(args)?;
    let generator = generator(&opts)?;
    biome_lines::run(&generator, (opts.center_x, opts.center_z))
}

/// Д-118: биом игры по копии ванильной таблицы против нашего; с
/// `--report ПУТЬ` — сверка копии с отчётом datagen 26.3.
fn cmd_vanilla_biomes(args: &[String]) -> Result<(), String> {
    if let Some(report) = value(args, "--report") {
        let samples = match value(args, "--samples") {
            Some(text) => text
                .parse::<usize>()
                .map_err(|e| format!("--samples: {e}"))?,
            None => 200_000,
        };
        return vanilla_biomes::check_report(&report, samples);
    }
    let opts = options_from(args)?;
    let generator = generator(&opts)?;
    vanilla_biomes::run(&generator, (opts.center_x, opts.center_z))
}

/// К4: доля берегов океана с сушей выше моря на 10+ в 4 блоках от воды.
fn cmd_shores(args: &[String]) -> Result<(), String> {
    let opts = options_from(args)?;
    let generator = generator(&opts)?;
    shores::run(&generator, (opts.center_x, opts.center_z))
}

/// К3/К4а: крутые ступени на суше по линиям, с разбивкой по причинам.
/// R2 (Ф6-В1, PLAN-WATER-FABRIC §5): инвариант «вода не уходит за берега».
/// Три центра из `water-points`; каждый считается широким окном (`--size`,
/// `--step`) и плотным (`--dense`, шаг 1) — узкое русло 4–6 блоков широкая
/// сетка проскакивает. Ненулевое число нарушений — ошибка команды.
fn cmd_water_leaks(args: &[String]) -> Result<(), String> {
    let opts = options_from(args)?;
    let generator = generator(&opts)?;
    // `--explain x,z` — разбор одной колонки, работает и без поиска центров.
    if let Some(text) = value(args, "--explain") {
        let (x, z) = parse_pair(&text)?;
        explain_column(&generator, x, z)?;
        return Ok(());
    }
    if !opts.version.is_water_relief_r2() {
        return Err(format!(
            "water-leaks считает только v1-dev-r2 и v1-dev-w (сейчас {}): в v1-dev воды выше моря нет",
            opts.version.as_str()
        ));
    }
    let size = match value(args, "--size") {
        Some(text) => text.parse::<i64>().map_err(|e| format!("--size: {e}"))?,
        None => 2048,
    };
    let step = match value(args, "--step") {
        Some(text) => text.parse::<i64>().map_err(|e| format!("--step: {e}"))?,
        None => 4,
    };
    // §4, п. 6: окна берутся там, где вода есть. В научном режиме у (0,0) её
    // нет, и прежние фиксированные центры давали пустой гейт.
    let radius_l = match value(args, "--radius-l") {
        Some(text) => text
            .parse::<f64>()
            .map_err(|e| format!("--radius-l: {e}"))?,
        None => 32.0,
    };
    let centers: Vec<(f64, f64)> = if value(args, "--center").is_some() {
        vec![(opts.center_x, opts.center_z)]
    } else {
        let mut seen = std::collections::BTreeSet::new();
        water::points(&generator, (opts.center_x, opts.center_z), radius_l)
            .into_iter()
            .filter(|point| seen.insert((point.x.div_euclid(512), point.z.div_euclid(512))))
            .take(3)
            .map(|point| (point.x as f64, point.z as f64))
            .collect()
    };
    if centers.is_empty() {
        return Err(format!(
            "нет мест с водой выше моря в радиусе {radius_l} L: увеличьте --radius-l"
        ));
    }
    // §4, п. 6: широкая сетка шагом 8 проскакивает русло шириной 4–6 блоков
    // (в окне 1024 получалось 6 колонок с водой вместо сотен). Поэтому каждый
    // центр дополнительно считается плотным окном с шагом 1 — по нему и
    // набирается минимум колонок с водой, а нарушения считаются суммарно.
    let dense = match value(args, "--dense") {
        Some(text) => text.parse::<i64>().map_err(|e| format!("--dense: {e}"))?,
        None => 96,
    };
    // П. 5 §4 сравнивает рельеф с v1-dev: там вода выше моря не ставится вовсе.
    let dev = if opts.version.is_water_update() {
        None
    } else {
        Some(Generator::new(opts.seed, opts.mode, GenVersion::V1Dev).map_err(|e| e.to_string())?)
    };
    // W compares to its own pre-water shape, not a different version's valley.
    let reference = dev.as_ref().unwrap_or(&generator);
    let mut total = water::Leaks::default();
    for (x, z) in centers {
        let coarse = water::leaks_against(&generator, Some(reference), (x, z), size, step);
        // Плотное окно — только про воду (п. 6): сравнение с эталоном на
        // каждом блоке стоило бы десятки минут на приёмочном прогоне.
        let dense_leaks = if dense > 0 {
            water::leaks_against(&generator, None, (x, z), dense, 1)
        } else {
            water::Leaks::default()
        };
        println!(
            "  центр ({x}, {z}): широкое окно {size} шагом {step} — колонок {}, с водой {}; плотное {dense} шагом 1 — с водой {}; нарушений {} (дно {}, сосед {}, рельеф {}), водопадов {}",
            coarse.columns,
            coarse.water,
            dense_leaks.water,
            coarse.violations() + dense_leaks.violations(),
            coarse.deep_bed + dense_leaks.deep_bed,
            coarse.spill + dense_leaks.spill,
            coarse.raised + dense_leaks.raised,
            coarse.waterfalls + dense_leaks.waterfalls
        );
        println!(
            "    кромка водопадов: {} сухих колонок ниже зеркала (§4, п. 3), ступени вода-вода: {}",
            coarse.falls + dense_leaks.falls,
            coarse.waterfalls + dense_leaks.waterfalls
        );
        for example in coarse.examples.iter().chain(dense_leaks.examples.iter()) {
            println!("    {example}");
        }
        total.merge(&coarse);
        total.merge(&dense_leaks);
    }
    println!(
        "water-leaks: всего колонок {}, с водой выше моря {}, нарушений {} (п.1 {}, п.2 {}, п.5 {}), водопадов {} (кромка {} + ступени {})",
        total.columns,
        total.water,
        total.violations(),
        total.deep_bed,
        total.spill,
        total.raised,
        total.waterfalls + total.falls,
        total.falls,
        total.waterfalls
    );
    println!(
        "water-leaks: оси русла на суше {}, сухих {} ({:.2} %, порог {} %)",
        total.river_axis,
        total.river_dry,
        total.river_dry_pct(),
        water::RIVER_DRY_MAX_PCT
    );
    // Д-139: `--report-only` печатает те же числа, но не роняет прогон. Нужен для
    // `v1-dev-w` до ВО3: там сеть рек ещё старая (`e_km`), а уровни уже от `S0`,
    // поэтому сухих осей ~80 %, и жёсткий гейт держал бы `main` красным всегда.
    // В CI такой прогон идёт аннотацией, а гейт §4 остаётся на `v1-dev-r2`.
    if args.iter().any(|arg| arg == "--report-only") {
        println!("water-leaks: --report-only, нарушения §4 не роняют прогон (Д-139)");
        return Ok(());
    }
    if total.water < water::MIN_WATER_COLUMNS {
        return Err(format!(
            "гейт пустой: колонок с водой {} меньше {} (§4, п. 6)",
            total.water,
            water::MIN_WATER_COLUMNS
        ));
    }
    if total.river_dry_pct() > water::RIVER_DRY_MAX_PCT {
        return Err(format!(
            "сухих осей русла {:.2} % больше {} %: реки в игре будут лужами",
            total.river_dry_pct(),
            water::RIVER_DRY_MAX_PCT
        ));
    }
    if total.violations() > 0 {
        // Читать нарушения по адресу: первые три колонки разбираются целиком
        // (`--explain`), чтобы правка уровня не ждала нового прогона.
        for (x, z) in total.coords.iter().take(3) {
            explain_column(&generator, *x as f64, *z as f64)?;
        }
        return Err(format!("нарушений инварианта §4: {}", total.violations()));
    }
    Ok(())
}

/// R2 (Ф6-В5): до 20 мест для CI и автора — высокие озёра, ступени рек,
/// устья рек в озёра. `--radius-l` ограничивает обход плит вокруг центра.
/// Разбор одной колонки: уровень, сухая поверхность, ближайшее русло и озеро.
/// Нужен, чтобы читать нарушения §4 по адресу.
fn explain_column(generator: &Generator, x: f64, z: f64) -> Result<(), String> {
    let column = generator.water_column(x, z);
    let dry = generator
        .dry_surface_at(x, z)
        .map_err(|error| error.to_string())?;
    println!(
        "колонка ({x}, {z}): вода level={} bed={} surface={} вид={} сухая S={dry:?}",
        column.level,
        column.bed,
        column.surface,
        column.kind.as_str()
    );
    let water = generator
        .hydrology_levels_at(x, z)
        .map_err(|error| error.to_string())?;
    if let Some(hit) = water.channels.nearest {
        println!(
            "  русло: расстояние {:.3} L, core {:.3} L, глубина {:.2}, зеркало T145 {:.1}, уровень R2 {:?}, along {:.3}, класс={:?}, поток={:?}, gp={:.2}, near_step={}",
            hit.distance_l, hit.core_l, hit.depth_blocks, hit.mirror_y, hit.level_blocks, hit.along,
            hit.valley_class, hit.flow_class, hit.gp, hit.near_step
        );
    }
    if let Some(hit) = water.lakes.water_hit {
        println!(
            "  озеро: внутри {}, расстояние {:.3} L, level_km {:?}, уровень R2 {:?}, вид {:?}",
            hit.inside, hit.distance_l, hit.level_km, hit.level_blocks, hit.kind
        );
    }
    Ok(())
}

const POINT_LAKE_BODIES: [WaterBody; 6] = [
    WaterBody::Tarn,
    WaterBody::GlacialPond,
    WaterBody::Thermokarst,
    WaterBody::SagPond,
    WaterBody::Crater,
    WaterBody::Oxbow,
];

fn point_search_radius(args: &[String]) -> Result<f64, String> {
    let radius_l = match value(args, "--radius-l") {
        Some(text) => text
            .parse::<f64>()
            .map_err(|e| format!("--radius-l: {e}"))?,
        None => 32.0,
    };
    if !radius_l.is_finite() || radius_l <= 0. {
        return Err("--radius-l должен быть положительным конечным числом".into());
    }
    Ok(radius_l)
}

/// One bounded witness per family per seed. Reuse the generator so each type
/// sees the same world without rebuilding shared plates from cold. A missing
/// body is valid data (null), not a command failure or proof of unsuitable land.
fn cmd_point_lake_survey(args: &[String]) -> Result<(), String> {
    let opts = options_from(args)?;
    if !opts.version.is_water_update() {
        return Err("point-lake-survey требует v1-dev-w".into());
    }
    let radius_l = point_search_radius(args)?;
    let g = generator(&opts)?;
    let center = litho_core::Vec2::new(opts.center_x, opts.center_z);
    if !center.x.is_finite() || !center.z.is_finite() {
        return Err("центр должен быть конечной точкой".into());
    }
    let mut entries = Vec::new();
    for body in POINT_LAKE_BODIES {
        let examples = g
            .point_lake_examples(body, center, radius_l * g.params().block.l_blocks, 1)
            .map_err(|e| format!("{}: {e}", body.name()))?;
        let witness = examples
            .first()
            .map(|(x, z, c)| {
                format!(
                    "{{\"x\":{x},\"z\":{z},\"level\":{},\"bed\":{}}}",
                    c.level, c.bed
                )
            })
            .unwrap_or_else(|| "null".into());
        entries.push(format!("\"{}\":{witness}", body.name()));
    }
    println!(
        "{{\"seed\":{},\"mode\":\"{}\",\"version\":\"{}\",\"center\":[{},{}],\"radius_l\":{},\"examples\":{{{}}}}}",
        opts.seed,
        opts.mode.as_str(),
        opts.version.as_str(),
        center.x,
        center.z,
        radius_l,
        entries.join(",")
    );
    Ok(())
}

/// Count all profile events in the disk, not just reachable `water-points`
/// examples (which are clustered and capped). Length denominators are blocks
/// of axis, never segment counts, wet areas or number of samples.
fn cmd_river_profile_stats(args: &[String]) -> Result<(), String> {
    let opts = options_from(args)?;
    if !opts.version.is_water_update() {
        return Err("river-profile-stats требует v1-dev-w".into());
    }
    let radius = point_search_radius(args)?;
    let g = generator(&opts)?;
    let l = g.params().block.l_blocks;
    let c = litho_core::Vec2::new(opts.center_x, opts.center_z);
    let q = g.macro_point(c.x, c.z);
    let mut len = [0.; 4];
    let mut valley = [0usize; litho_core::water_profile::ValleyClass::COUNT];
    let mut braided_len = 0.0;
    let mut fan_segments = 0usize;
    let mut delta_fans = 0usize;
    let mut wadi_reaches = 0usize;
    let mut salt_lakes = 0usize;
    let mut dry_basins = 0usize;
    let mut heights = std::collections::BTreeMap::new();
    let mut hanging = 0;
    let mut witness = None;
    for plate in litho_core::plates::plates_near(
        q,
        radius + litho_core::channel::max_query_radius_l(g.params()),
        g.seed(),
        g.params(),
    ) {
        let survey = match g.river_profile_survey(&plate, c, radius * l) {
            Ok(v) => v,
            Err(litho_core::drainage::RiverNetError::NoOwnedNode { .. }) => continue,
            Err(e) => return Err(e.to_string()),
        };
        for (total, d) in len.iter_mut().zip(survey.slope_length) {
            *total += d;
        }
        braided_len += survey.braided_length;
        fan_segments += survey.fan_segments;
        delta_fans += survey.delta_fans;
        wadi_reaches += survey.wadi_reaches;
        salt_lakes += survey.salt_lakes;
        dry_basins += survey.dry_basins;
        for lip in survey.lips {
            if witness.is_none() {
                witness = water::wet_fall_face(&g, &lip, c, radius * l);
            }
            valley[lip.valley.table_index()] += 1;
            *heights.entry(lip.height).or_insert(0usize) += 1;
            hanging += usize::from(lip.hanging);
        }
    }
    let total: f64 = len.iter().sum();
    let pct = len.map(|x| if total > 0. { 100. * x / total } else { 0. });
    let witness = witness.map_or_else(|| "null".to_string(), |p| format!("[{},{}]", p.x, p.z));
    let hist = heights
        .into_iter()
        .map(|(h, n)| format!("\"{h}\":{n}"))
        .collect::<Vec<_>>()
        .join(",");
    println!(
        "{{\"seed\":{},\"mode\":\"{}\",\"center\":[{},{}],\"radius_l\":{},\"length_blocks\":{total:.3},\"slope_length_pct\":{{\"calm\":{:.3},\"riffle\":{:.3},\"rapid\":{:.3},\"cascade\":{:.3}}},\"fall_height_counts\":{{{hist}}},\"fall_valley_counts\":{{\"plain\":{},\"upland\":{},\"mountain_v\":{},\"glacial_u\":{},\"canyon\":{},\"braided\":{}}},\"hanging_lips\":{hanging},\"braided_length_blocks\":{braided_len:.3},\"fan_segments\":{fan_segments},\"delta_fans\":{delta_fans},\"wadi_reaches\":{wadi_reaches},\"salt_lakes\":{salt_lakes},\"dry_basins\":{dry_basins},\"wet_example\":{witness}}}",
        opts.seed,
        opts.mode.as_str(),
        c.x,
        c.z,
        radius,
        pct[0],
        pct[1],
        pct[2],
        pct[3],
        valley[0],
        valley[1],
        valley[2],
        valley[3],
        valley[4],
        valley[5]
    );
    Ok(())
}

fn cmd_water_points(args: &[String]) -> Result<(), String> {
    let opts = options_from(args)?;
    let generator = generator(&opts)?;
    if !opts.version.is_water_relief_r2() {
        return Err(format!(
            "water-points считает только v1-dev-r2 и v1-dev-w (сейчас {}): в v1-dev воды выше моря нет",
            opts.version.as_str()
        ));
    }
    let radius_l = point_search_radius(args)?;
    let wanted = value(args, "--type");
    let point_type = POINT_LAKE_BODIES
        .into_iter()
        .find(|b| Some(b.name()) == wanted.as_deref());
    if let Some(kind) = wanted.as_deref() {
        if !opts.version.is_water_update()
            || point_type.is_none()
                && !matches!(
                    kind,
                    "lake"
                        | "ordinary"
                        | "inland_sea"
                        | "swamp"
                        | "rift"
                        | "strike_slip"
                        | "highland"
                        | "waterfall"
                        | "hanging_fall"
                        | "glacial"
                )
        {
            return Err("--type для W: lake, ordinary, inland_sea, swamp, rift, strike_slip, highland, glacial, tarn, glacial_pond, thermokarst, sag_pond, crater, oxbow, waterfall, hanging_fall".into());
        }
    }
    let points = if matches!(wanted.as_deref(), Some("waterfall" | "hanging_fall")) {
        water::waterfall_points(
            &generator,
            (opts.center_x, opts.center_z),
            radius_l,
            wanted.as_deref() == Some("hanging_fall"),
        )?
    } else if let Some(body) = point_type {
        generator
            .point_lake_examples(
                body,
                litho_core::Vec2::new(opts.center_x, opts.center_z),
                radius_l * generator.params().block.l_blocks,
                10,
            )
            .map_err(|e| format!("сеть точечных озёр: {e:?}"))?
            .into_iter()
            .map(|(x, z, column)| water::WaterPoint {
                x,
                z,
                level: column.level,
                kind: body.name(),
                note: "point_lake",
            })
            .collect()
    } else {
        water::points_filtered(
            &generator,
            (opts.center_x, opts.center_z),
            radius_l,
            wanted.as_deref(),
        )
    };
    println!(
        "water-points: {} мест (сид {}, режим {}, радиус {radius_l} L)",
        points.len(),
        opts.seed,
        opts.mode.as_str()
    );
    for point in &points {
        println!(
            "  x={} z={} level={} вид={} ({})",
            point.x, point.z, point.level, point.kind, point.note
        );
    }
    if points.is_empty() {
        return Err("мест с водой выше моря не нашлось: увеличьте --radius-l".into());
    }
    Ok(())
}

/// ВО0-5 (PLAN-WATER-UPDATE §6.2): разведка цены `S0` в узлах стока.
fn cmd_s0_node_cost(args: &[String]) -> Result<(), String> {
    let mut opts = options_from(args)?;
    // По умолчанию меряем ту версию, у которой есть `S0`.
    if value(args, "--version").is_none() {
        opts.version = GenVersion::V1DevW;
    }
    // Позиционная форма `s0-node-cost SEED MODE` — как у `water-stats`.
    if let Some(text) = args.first() {
        if let Ok(seed) = text.parse::<i64>() {
            opts.seed = seed;
        }
    }
    if let Some(text) = args.get(1) {
        if let Some(mode) = Mode::parse(text) {
            opts.mode = mode;
        }
    }
    let generator = generator(&opts)?;
    if !opts.version.is_water_update() {
        return Err(format!(
            "s0-node-cost меряет `S0`, а он есть только у версии с водным обновлением (v1-dev-w), сейчас {}",
            opts.version.as_str()
        ));
    }
    let plates_wanted = match value(args, "--plates") {
        Some(text) => text
            .parse::<usize>()
            .map_err(|error| format!("--plates: {error}"))?,
        None => 6,
    };
    if plates_wanted == 0 {
        return Err("--plates должен быть > 0".into());
    }
    let spacings: Vec<f64> = match value(args, "--spacing") {
        Some(text) => {
            let mut out = Vec::new();
            for part in text.split(',') {
                let spacing = part
                    .trim()
                    .parse::<f64>()
                    .map_err(|error| format!("--spacing: {error}"))?;
                if !spacing.is_finite() || spacing <= 0.0 {
                    return Err("--spacing требует конечных шагов > 0 (в L)".into());
                }
                out.push(spacing);
            }
            out
        }
        None if args.iter().any(|arg| arg == "--analytic-only") => Vec::new(),
        None => vec![0.25, 0.5],
    };
    let started = Instant::now();
    let with_levels = args.iter().any(|arg| arg == "--with-levels");
    litho_core::reset_drainage_stats();
    let survey = s0_node_cost::survey(
        &generator,
        (opts.center_x, opts.center_z),
        plates_wanted,
        &spacings,
        with_levels,
    )?;
    let seconds = started.elapsed().as_secs_f64();
    let stats = litho_core::drainage_stats();
    let analytic_us = 1000.0 * survey.analytic_ms / survey.nodes as f64;
    let analytic_p95 = s0_node_cost::percentile(&survey.analytic_errors, 95.0);
    let analytic_p999 = s0_node_cost::percentile(&survey.analytic_errors, 99.9);
    let route_p95 = s0_node_cost::percentile(&survey.route_errors, 95.);
    let route_p999 = s0_node_cost::percentile(&survey.route_errors, 99.9);
    let decision = s0_node_cost::decision(&survey);
    if args.iter().any(|arg| arg == "--json") {
        let lattices: Vec<String> = survey
            .lattices
            .iter()
            .map(|lattice| {
                format!(
                    "{{\"path\":\"{}\",\"spacing_l\":{},\"samples\":{},\"samples_per_node\":{:.3},\"build_ms\":{:.1},\"error_p95\":{:.2},\"error_p99_9\":{:.2},\"error_max\":{:.2},\"meets\":{}}}",
                    s0_node_cost::path_name(lattice.spacing_l),
                    lattice.spacing_l,
                    lattice.samples,
                    lattice.samples_per_node(survey.nodes),
                    lattice.build_ms,
                    lattice.p95(),
                    lattice.p999(),
                    lattice.max(),
                    lattice.meets()
                )
            })
            .collect();
        let mut fields: Vec<String> = Vec::new();
        fields.push(format!("\"seed\":{}", opts.seed));
        fields.push(format!("\"mode\":\"{}\"", opts.mode.as_str()));
        fields.push(format!("\"version\":\"{}\"", opts.version.as_str()));
        fields.push(format!("\"seconds\":{seconds:.2}"));
        fields.push(format!("\"plates\":{}", survey.plates));
        fields.push(format!("\"nodes\":{}", survey.nodes));
        fields.push(format!("\"with_levels\":{with_levels}"));
        let stages = survey
            .stages
            .iter()
            .map(|(id, network, levels)| {
                format!(
                    "{{\"plate\":\"{id}\",\"drainage_ms\":{network:.2},\"levels_ms\":{}}}",
                    levels
                        .map(|ms| format!("{ms:.2}"))
                        .unwrap_or_else(|| "null".to_string())
                )
            })
            .collect::<Vec<_>>();
        fields.push(format!("\"plate_stages\":[{}]", stages.join(",")));
        fields.push(format!("\"net_ms_p50\":{:.1}", survey.net_pct(50.0)));
        fields.push(format!("\"net_ms_p95\":{:.1}", survey.net_p95()));
        fields.push(format!("\"net_ms_max\":{:.1}", survey.net_max()));
        fields.push(format!(
            "\"exact_us_per_node\":{:.2}",
            survey.exact_us_per_node()
        ));
        fields.push(format!("\"analytic_us_per_node\":{analytic_us:.2}"));
        fields.push(format!("\"analytic_error_p95\":{analytic_p95:.3}"));
        fields.push(format!("\"stored_route_error_p95\":{route_p95:.3}"));
        fields.push(format!("\"stored_route_error_p999\":{route_p999:.3}"));
        fields.push(format!("\"analytic_error_p999\":{analytic_p999:.3}"));
        fields.push(format!(
            "\"net_budget_ms\":{:.1}",
            s0_node_cost::NET_BUDGET_MS
        ));
        fields.push(format!(
            "\"work\":{{\"routings\":{},\"floods\":{},\"route_nodes\":{},\"runoffs\":{},\"climate_grids\":{},\"climate_keys\":{},\"handoffs\":{},\"masks\":{}}}",
            stats.routings,
            stats.floods,
            stats.route_nodes,
            stats.runoffs,
            stats.climate_grids,
            stats.climate_keys,
            stats.handoffs,
            stats.masks
        ));
        fields.push(format!("\"lattices\":[{}]", lattices.join(",")));
        fields.push(format!("\"decision\":\"{decision}\""));
        println!("{{{}}}", fields.join(","));
        return Ok(());
    }
    println!(
        "s0-node-cost: сид {} режим {} версия {} · плит {}, узлов {} · {seconds:.1} с",
        opts.seed,
        opts.mode.as_str(),
        opts.version.as_str(),
        survey.plates,
        survey.nodes
    );
    println!("  работа: {}", stats.summary());
    println!(
        "  сеть плиты: p50 {:.1}, p95 {:.1}, max {:.1} мс (бюджет {} мс)",
        survey.net_pct(50.0),
        survey.net_p95(),
        survey.net_max(),
        s0_node_cost::NET_BUDGET_MS
    );
    println!(
        "  точный S0: {:.2} мкс на узел, всего {:.1} мс",
        survey.exact_us_per_node(),
        survey.exact_ms
    );
    println!(
        "  аналитический S0: {analytic_us:.2} мкс/узел, ошибка p95 {analytic_p95:.3}, p99.9 {analytic_p999:.3} блока"
    );
    println!("  сохранённый маршрут против S0+τ: p95 {route_p95:.3}, p99.9 {route_p999:.3} блока");
    for lattice in &survey.lattices {
        println!(
            "  {} ({:.2} L): выборок {} ({:.3} на узел), сборка {:.1} мс, ошибка p95 {:.2}, p99.9 {:.2}, max {:.2} блока{}",
            s0_node_cost::path_name(lattice.spacing_l),
            lattice.spacing_l,
            lattice.samples,
            lattice.samples_per_node(survey.nodes),
            lattice.build_ms,
            lattice.p95(),
            lattice.p999(),
            lattice.max(),
            if lattice.meets() {
                " — проходит"
            } else {
                ""
            }
        );
    }
    println!("  решение: {decision}");
    Ok(())
}

fn cmd_water_stats(args: &[String]) -> Result<(), String> {
    let mut opts = options_from(args)?;
    // §10.1: допускается и позиционная форма `water-stats SEED MODE`.
    if let Some(text) = args.first() {
        if let Ok(seed) = text.parse::<i64>() {
            opts.seed = seed;
        }
    }
    if let Some(text) = args.get(1) {
        if let Some(mode) = Mode::parse(text) {
            opts.mode = mode;
        }
    }
    let generator = generator(&opts)?;
    if !opts.version.is_water_relief_r2() {
        return Err(format!(
            "water-stats нужен версии с водой выше моря (v1-dev-r2, v1-dev-w), сейчас {}",
            opts.version.as_str()
        ));
    }
    let window = match value(args, "--window") {
        Some(text) => text.parse::<i64>().map_err(|e| format!("--window: {e}"))?,
        // Полный плановый объём (±8000 / ±24000) — отдельной задачей: он в
        // разы дороже дымового окна, а метрика та же.
        None => match opts.mode {
            Mode::Gameplay => 2048,
            Mode::Scientific => 4096,
        },
    };
    let step = match value(args, "--step") {
        Some(text) => text.parse::<i64>().map_err(|e| format!("--step: {e}"))?,
        None => match opts.mode {
            Mode::Gameplay => 8,
            Mode::Scientific => 16,
        },
    };
    if window <= 0 || step <= 0 {
        return Err("--window и --step должны быть > 0".into());
    }
    let started = Instant::now();
    let grid = water_stats::Window::new(&generator, (opts.center_x, opts.center_z), window, step)?;
    let stats = grid.stats(opts.mode == Mode::Scientific);
    let axis = if opts.version.is_water_update() {
        Some(water_stats::river_axis(
            &generator,
            (opts.center_x, opts.center_z),
            window,
        )?)
    } else {
        None
    };
    let seconds = started.elapsed().as_secs_f64();
    let json = args.iter().any(|arg| arg == "--json");
    let above_sea = if stats.river_columns == 0 {
        0.0
    } else {
        100.0 * stats.river_above_sea as f64 / stats.river_columns as f64
    };
    if json {
        let zones: Vec<String> = stats
            .zone_names()
            .iter()
            .enumerate()
            .map(|(index, name)| {
                format!(
                    "{{\"name\":\"{name}\",\"lakes\":{},\"land\":{},\"lakes_per_100l2\":{:.3},\"lake_area_pct\":{:.3}}}",
                    stats.zone_lakes[index], stats.zone_land[index], stats.zone_density[index], stats.zone_area_pct[index]
                )
            })
            .collect();
        let mut fields: Vec<String> = Vec::new();
        fields.push(format!("\"seed\":{}", opts.seed));
        fields.push(format!("\"mode\":\"{}\"", opts.mode.as_str()));
        fields.push(format!("\"version\":\"{}\"", opts.version.as_str()));
        fields.push(format!("\"window\":{window}"));
        fields.push(format!("\"step\":{step}"));
        fields.push(format!("\"seconds\":{seconds:.2}"));
        fields.push(format!("\"land\":{}", stats.land));
        if let Some(a) = &axis {
            fields.push(format!("\"axis_points\":{},\"axis_above_sea\":{},\"axis_wet\":{},\"axis_gorge\":[{:.2},{:.2},{:.2}]",
                a.points, a.above_sea, a.wet, a.gorge[0], a.gorge[1], a.gorge[2]));
        }
        fields.push(format!("\"river_columns\":{}", stats.river_columns));
        fields.push(format!("\"river_above_sea_pct\":{above_sea:.2}"));
        fields.push(format!("\"gorge_p50\":{:.2}", stats.gorge_p50));
        fields.push(format!("\"gorge_p90\":{:.2}", stats.gorge_p90));
        fields.push(format!("\"gorge_p99\":{:.2}", stats.gorge_p99));
        fields.push(format!("\"lakes\":{}", stats.lakes));
        fields.push(format!("\"lakes_per_100l2\":{:.3}", stats.lakes_per_100l2));
        let types = stats
            .lake_types
            .iter()
            .map(|(k, n)| format!("\"{k}\":{n}"))
            .collect::<Vec<_>>()
            .join(",");
        fields.push(format!("\"lake_types\":{{{types}}}"));
        fields.push(format!("\"lake_area_pct\":{:.3}", stats.lake_area_pct));
        fields.push(format!("\"lake_fit_pct\":{:.2}", stats.lake_fit_pct));
        fields.push(format!("\"basin_lake_fit_pct\":{:.2}", stats.basin_lake_fit_pct));
        fields.push(format!("\"lakes_ge_80\":{}", stats.lakes_ge_80));
        fields.push(format!("\"walls_pct\":{:.2}", stats.walls_pct));
        fields.push(format!(
            "\"flooded_land_pct\":{:.3}",
            stats.flooded_land_pct
        ));
        fields.push(format!("\"zones\":[{}]", zones.join(",")));
        println!("{{{}}}", fields.join(","));
        return Ok(());
    }
    println!(
        "water-stats: сид {} режим {} версия {} · окно ±{} шаг {} · суши {} колонок · {seconds:.1} с",
        opts.seed,
        opts.mode.as_str(),
        opts.version.as_str(),
        window / 2,
        step,
        stats.land
    );
    println!(
        "  реки: вода выше моря {above_sea:.2} % колонок русла; врез p50 {:.2}, p90 {:.2}, p99 {:.2} блока",
        stats.gorge_p50, stats.gorge_p90, stats.gorge_p99
    );
    println!(
        "  озёра: {} водоёмов, {:.2} % площади суши, в котловине {:.2} % (сетевых {:.2} %), ≥ 80 блоков — {}",
        stats.lakes, stats.lake_area_pct, stats.lake_fit_pct, stats.basin_lake_fit_pct, stats.lakes_ge_80
    );
    println!(
        "  на 100 L² суши: {:.2} озера; стены у воды: {:.2} % колонок берега",
        stats.lakes_per_100l2, stats.walls_pct
    );
    println!("  затоплено суши: {:.3} %", stats.flooded_land_pct);
    if let Some(a) = &axis {
        println!(
            "  ось на суше: {} проб, выше моря {}, мокрых {}, врез p50/p90/p99 {:.2}/{:.2}/{:.2}",
            a.points, a.above_sea, a.wet, a.gorge[0], a.gorge[1], a.gorge[2]
        );
    }
    let mut parts = Vec::new();
    for (index, name) in stats.zone_names().iter().enumerate() {
        if stats.zone_land[index] > 0 {
            parts.push(format!(
                "{name}: {} ({:.2}/100 L², {:.2}% площади)",
                stats.zone_lakes[index], stats.zone_density[index], stats.zone_area_pct[index]
            ));
        }
    }
    if !parts.is_empty() {
        println!("  по зонам: {}", parts.join(", "));
    }
    Ok(())
}

fn cmd_walls(args: &[String]) -> Result<(), String> {
    let opts = options_from(args)?;
    let generator = generator(&opts)?;
    let result = walls::run(&generator, (opts.center_x, opts.center_z));
    if let Some(text) = value(args, "--slope-at") {
        let (x, z) = parse_pair(&text)?;
        let slope = walls::slope_around(&generator, (x, z), 16.0);
        println!("  уклон вокруг ({x}, {z}) радиусом 16: {slope:.2} блока на блок (цель ≤ 1,5)");
    }
    result
}

fn cmd_lava(args: &[String]) -> Result<(), String> {
    let opts = options_from(args)?;
    let generator = generator(&opts)?;
    let background = generator.params().lava.background;
    let half = 256_i64;
    // Слои ячеек по Y: −2 это y −80…−41, −1 это y −40…−1.
    let layers = [-2_i64, -1];
    let mut near = (0_u64, 0_u64);
    let mut far = (0_u64, 0_u64);
    let mut all = (0_u64, 0_u64);
    for cx in -half..half {
        for cz in -half..half {
            let x = (cx * 64 + 32) as f64;
            let z = (cz * 64 + 32) as f64;
            let lambda = generator.lava_sample(x, z);
            for cy in layers {
                let on = u64::from(generator.lava_aquifer(cx, cy, cz).abs() > 0.3);
                all = (all.0 + on, all.1 + 1);
                if lambda >= 0.5 {
                    near = (near.0 + on, near.1 + 1);
                } else if lambda <= background {
                    far = (far.0 + on, far.1 + 1);
                }
            }
        }
    }
    let pct = |(on, total): (u64, u64)| {
        if total == 0 {
            0.0
        } else {
            100.0 * on as f64 / total as f64
        }
    };
    println!(
        "lava: {n}×{n} ячеек 64×40×64 (область {span} блоков), слои y −80…−1; фон λ = {background}",
        n = 2 * half,
        span = 2 * half * 64,
    );
    println!(
        "  у стыков (λ ≥ 0.5): {:.1} % лавовых из {} ячеек",
        pct(near),
        near.1
    );
    println!(
        "  вдали (λ = фон):    {:.1} % лавовых из {} ячеек",
        pct(far),
        far.1
    );
    println!(
        "  всего:              {:.1} % лавовых из {} ячеек; у стыков {:.1} % площади",
        pct(all),
        all.1,
        100.0 * near.1 as f64 / all.1 as f64
    );
    if near.1 == 0 || far.1 == 0 {
        return Err("в области нет ячеек у стыка или вдали от него".into());
    }
    let ratio = pct(near) / pct(far).max(1e-9);
    println!("  у стыков лавы больше в {ratio:.1} раза");
    if ratio < 3.0 {
        return Err("у стыков лавы меньше чем втрое против фона".into());
    }
    Ok(())
}

fn cmd_seams(args: &[String]) -> Result<(), String> {
    let opts = options_from(args)?;
    let generator = generator(&opts)?;
    let n = 64_usize;
    let step = 16.0;
    let mut worst_c = (0.0_f64, 0.0_f64, 0.0_f64, 0.0_f64, 0.0_f64);
    let mut worst_e = worst_c;
    let mut worst_w = worst_c;
    for i in 0..n {
        for j in 0..n {
            let x = (i as f64 - n as f64 * 0.5) * step;
            let z = (j as f64 - n as f64 * 0.5) * step;
            let base = [
                generator.field(Field::Continents, x, 64.0, z),
                generator.field(Field::Erosion, x, 64.0, z),
                generator.field(Field::Ridges, x, 64.0, z),
            ];
            for (dx, dz) in [(1.0, 0.0), (0.0, 1.0)] {
                let next = [
                    generator.field(Field::Continents, x + dx, 64.0, z + dz),
                    generator.field(Field::Erosion, x + dx, 64.0, z + dz),
                    generator.field(Field::Ridges, x + dx, 64.0, z + dz),
                ];
                for (worst, k) in [(&mut worst_c, 0), (&mut worst_e, 1), (&mut worst_w, 2)] {
                    let delta = (next[k] - base[k]).abs();
                    if delta > worst.0 {
                        *worst = (delta, x, z, base[k], next[k]);
                    }
                }
            }
        }
    }
    let (max_c, cx, cz, ch, cn) = worst_c;
    let (max_e, ex, ez, eh, en) = worst_e;
    let (max_w, wx, wz, wh, wn) = worst_w;
    println!(
        "seams: скан {scan}×{scan} узлов, шаг {step:.0} блоков, обе оси; \
         max |ΔC|={max_c:.5} |ΔE|={max_e:.5} |ΔW|={max_w:.5}, порог {lim}",
        scan = n,
        lim = SEAM_LIMIT,
    );
    println!("  C: ({cx:.0},{cz:.0}) {ch:.5} → {cn:.5}");
    println!("  E: ({ex:.0},{ez:.0}) {eh:.5} → {en:.5}");
    println!("  W: ({wx:.0},{wz:.0}) {wh:.5} → {wn:.5}");
    seam_components(&generator, cx, cz, "C");
    seam_components(&generator, cx + 1.0, cz, "C+1x");
    seam_components(&generator, cx, cz + 1.0, "C+1z");
    seam_components(&generator, ex, ez, "E");
    seam_components(&generator, wx, wz, "W");
    if max_c <= SEAM_LIMIT && max_e <= SEAM_LIMIT && max_w <= SEAM_LIMIT {
        println!("seams: пусто");
        return Ok(());
    }
    println!("seams: ЕСТЬ РАЗРЫВЫ");
    Err(format!(
        "seams: |ΔC|={max_c:.5}, |ΔE|={max_e:.5}, |ΔW|={max_w:.5} \
         при пороге {SEAM_LIMIT}; мерж запрещён"
    ))
}

/// Метрики 12.4 по области 200×200 L (T63).
/// Метрики 12.4 плюс диагностика климата на суше (Д-023).
#[derive(Clone, Copy)]
struct StatsRow {
    seed: i64,
    mode: Mode,
    land: f64,
    mountains: f64,
    deserts: f64,
    forests: f64,
    polar: f64,
    p_mm: f64,
    pet_mm: f64,
    ratio: f64,
    mu: f64,
    cont: f64,
    t_bio: f64,
}

fn stats_row(seed: i64, mode: Mode) -> Result<StatsRow, String> {
    let generator = Generator::new(seed, mode, GenVersion::V0).map_err(|e| e.to_string())?;
    let params = generator.params();
    let n = 64_usize;
    let step = 200.0 * params.block.l_blocks / n as f64;
    let mut land = 0_usize;
    let mut mountains = 0_usize;
    let mut deserts = 0_usize;
    let mut forests = 0_usize;
    let mut polar = 0_usize;
    let (mut p_sum, mut pet_sum, mut ratio_sum) = (0.0_f64, 0.0_f64, 0.0_f64);
    let (mut mu_sum, mut cont_sum, mut t_sum) = (0.0_f64, 0.0_f64, 0.0_f64);
    for i in 0..n {
        for j in 0..n {
            let x = (i as f64 - n as f64 * 0.5) * step;
            let z = (j as f64 - n as f64 * 0.5) * step;
            let Some(world) = generator.world_sample(x, z) else {
                continue;
            };
            if !world.is_ocean {
                land += 1;
                if world.climate.surface.mountain > 0.5 {
                    mountains += 1;
                }
                let zone = world.class.zone;
                if zone.province <= 2 {
                    deserts += 1;
                }
                if zone.province >= 5 && (2..=6).contains(&zone.belt) {
                    forests += 1;
                }
                if zone.belt <= 1 {
                    polar += 1;
                }
                let pr = world.climate.precip;
                p_sum += pr.p_mm;
                pet_sum += pr.pet_mm;
                ratio_sum += pr.ratio;
                mu_sum += pr.mu;
                cont_sum += pr.cont;
                t_sum += world.climate.temperature.t_bio;
            }
        }
    }
    let total = (n * n).max(1) as f64;
    let land_n = land.max(1) as f64;
    Ok(StatsRow {
        seed,
        mode,
        land: 100.0 * land as f64 / total,
        mountains: 100.0 * mountains as f64 / land_n,
        deserts: 100.0 * deserts as f64 / land_n,
        forests: 100.0 * forests as f64 / land_n,
        polar: 100.0 * polar as f64 / land_n,
        p_mm: p_sum / land_n,
        pet_mm: pet_sum / land_n,
        ratio: ratio_sum / land_n,
        mu: mu_sum / land_n,
        cont: cont_sum / land_n,
        t_bio: t_sum / land_n,
    })
}

fn cmd_stats(args: &[String]) -> Result<(), String> {
    let opts = options_from(args)?;
    if let Some(model) = height_model_for(args, &opts)? {
        let stats_opts = height_stats::StatsOptions::parse(args, &opts)?;
        let stats = height_stats::HeightStats::collect(&opts, &stats_opts, &model)?;
        if args.iter().any(|arg| arg == "--json") {
            print!("{}", stats.json(&opts, &stats_opts, &model));
        } else {
            print!("{}", stats.text(&opts, &stats_opts, &model));
        }
        return Ok(());
    }
    let row = stats_row(opts.seed, opts.mode)?;
    println!(
        "сид={seed} режим={mode} область=200×200 L точек=4096\n\
         доля суши              {land:6.1} %  (цель 25–40)\n\
         горы на суше           {mnt:6.1} %  (цель 5–20)\n\
         пустыни на суше        {dst:6.1} %  (цель 15–30)\n\
         леса на суше           {frs:6.1} %  (цель 30–50)\n\
         полярные пояса на суше {pol:6.1} %  (цель 10–25)",
        seed = row.seed,
        mode = row.mode.as_str(),
        land = row.land,
        mnt = row.mountains,
        dst = row.deserts,
        frs = row.forests,
        pol = row.polar,
    );
    // Д-023: честная диагностика, почему пустынь много, а лесов мало.
    println!(
        "климат на суше (среднее): осадки P={p:7.1} мм, испаряемость PET={pet:7.1} мм, PET/P={r:5.2}, влага μ={mu:5.3}, континентальность c={cont:5.3}, t_bio={t:5.1} °C",
        p = row.p_mm,
        pet = row.pet_mm,
        r = row.ratio,
        mu = row.mu,
        cont = row.cont,
        t = row.t_bio,
    );
    Ok(())
}

/// Оценка 12.5 / Э1h: те же метрики на 16 сидах × 2 режима, без картинок.
fn cmd_stats_all(args: &[String]) -> Result<(), String> {
    if let Some(model) = height_model_for(args, &options_from(args)?)? {
        let base = options_from(args)?;
        let opts = height_stats::StatsOptions::parse(args, &base)?;
        let json_output = args.iter().any(|arg| arg == "--json");
        let mut rows = Vec::new();
        if !json_output {
            println!("T100: 16 сидов × 2 режима; {}", model.source.label());
            if model.is_synthetic() {
                println!("WARNING: синтетический сплайн, НЕ ваниль; приёмка требует --game-data.");
            }
            println!("{}", height_stats::COMPACT_HEADER);
        }
        for seed in SWEEP_SEEDS {
            for mode in Mode::ALL {
                let mut run = base.clone();
                run.seed = seed;
                run.mode = mode;
                let stats = height_stats::HeightStats::collect(&run, &opts, &model)?;
                if json_output {
                    rows.push(stats.json(&run, &opts, &model));
                } else {
                    println!("{}", stats.compact());
                }
            }
        }
        if json_output {
            println!(
                "[{}]",
                rows.iter()
                    .map(|row| row.trim())
                    .collect::<Vec<_>>()
                    .join(",")
            );
        }
        return Ok(());
    }
    println!(
        "сид        режим      суша  горы пустыни  леса поляр |     P    PET PET/P     μ     c  t_bio"
    );
    let mut n = 0_usize;
    let mut sum = StatsRow {
        seed: 0,
        mode: Mode::Gameplay,
        land: 0.0,
        mountains: 0.0,
        deserts: 0.0,
        forests: 0.0,
        polar: 0.0,
        p_mm: 0.0,
        pet_mm: 0.0,
        ratio: 0.0,
        mu: 0.0,
        cont: 0.0,
        t_bio: 0.0,
    };
    for seed in SWEEP_SEEDS {
        for mode in Mode::ALL {
            let r = stats_row(seed, mode)?;
            println!(
                "{seed:>10} {mode:<10} {land:5.1} {mnt:5.1} {dst:8.1} {frs:5.1} {pol:5.1} | {p:7.1} {pet:7.1} {r:5.2} {mu:5.3} {cont:5.3} {t:6.1}",
                seed = r.seed,
                mode = r.mode.as_str(),
                land = r.land,
                mnt = r.mountains,
                dst = r.deserts,
                frs = r.forests,
                pol = r.polar,
                p = r.p_mm,
                pet = r.pet_mm,
                r = r.ratio,
                mu = r.mu,
                cont = r.cont,
                t = r.t_bio,
            );
            n += 1;
            sum.land += r.land;
            sum.mountains += r.mountains;
            sum.deserts += r.deserts;
            sum.forests += r.forests;
            sum.polar += r.polar;
            sum.p_mm += r.p_mm;
            sum.pet_mm += r.pet_mm;
            sum.ratio += r.ratio;
            sum.mu += r.mu;
            sum.cont += r.cont;
            sum.t_bio += r.t_bio;
        }
    }
    let d = n as f64;
    println!(
        "СРЕДНЕЕ ({n} прогонов): суша {land:5.1} горы {mnt:5.1} пустыни {dst:5.1} леса {frs:5.1} поляр {pol:5.1} | P {p:7.1} PET {pet:7.1} PET/P {r:5.2} μ {mu:5.3} c {cont:5.3} t_bio {t:5.1}",
        land = sum.land / d,
        mnt = sum.mountains / d,
        dst = sum.deserts / d,
        frs = sum.forests / d,
        pol = sum.polar / d,
        p = sum.p_mm / d,
        pet = sum.pet_mm / d,
        r = sum.ratio / d,
        mu = sum.mu / d,
        cont = sum.cont / d,
        t = sum.t_bio / d,
    );
    Ok(())
}

/// T110–T115: диагностика сети стока, русел, озёр и дельт плюс эффективная
/// поверхность R1. Собственного PV и воды выше моря пока нет.
fn cmd_drainage(args: &[String]) -> Result<(), String> {
    let opts = options_from(args)?;
    let (x, z) = parse_pair(&value(args, "--at").unwrap_or_else(|| "0,0".to_string()))?;
    if !x.is_finite() || !z.is_finite() {
        return Err("--at требует конечных координат".into());
    }
    let generator = generator(&opts)?;
    let plate = generator
        .plate_sample(x, z)
        .ok_or("в этой точке не найдена плита")?
        .a;
    let start = Instant::now();
    let net = generator
        .drainage_network(&plate)
        .map_err(|error| error.to_string())?;
    let cold_ms = start.elapsed().as_secs_f64() * 1000.0;
    let start = Instant::now();
    let _warm = generator
        .drainage_network(&plate)
        .map_err(|error| error.to_string())?;
    let warm_ms = start.elapsed().as_secs_f64() * 1000.0;
    net.check_invariants(generator.params().drainage.fill_epsilon_km)
        .map_err(|error| error.to_string())?;
    let nodes = net.nodes();
    let plate_nodes = net.plate_node_count();
    let sea = nodes
        .iter()
        .filter(|n| n.outlet == DrainageOutlet::Sea)
        .count();
    let rift = nodes
        .iter()
        .filter(|n| n.outlet == DrainageOutlet::Rift)
        .count();
    let transform = nodes
        .iter()
        .filter(|n| n.outlet == DrainageOutlet::Transform)
        .count();
    let filled = net
        .depressions()
        .iter()
        .filter(|d| matches!(d.kind, DepressionKind::Filled { .. }))
        .count();
    let closed = net.depressions().len() - filled;
    let max_depth = net
        .depressions()
        .iter()
        .map(|d| d.max_depth_km)
        .fold(0.0, f64::max);
    let runoff = net.runoff();
    let climate_nodes = runoff.climate_nodes();
    let endorheic = runoff.endorheic_count();
    let export = runoff.export_mm_l2();
    let evaporation = runoff.evaporation_mm_l2();
    let storage = runoff.storage_mm_l2();
    let max_q = runoff
        .nodes()
        .iter()
        .map(|node| node.discharge_mm_l2)
        .fold(0.0, f64::max);
    let channels = net.channels();
    let reaches = channels.reaches().len();
    let channel_segments = channels.segments().len();
    let baskets = channels.basket_count();
    let channel_length = channels.total_length_l();
    let unresolved = channels.unresolved_count();
    let channel_boundary = channels.end_count(ReachEnd::Boundary);
    let channel_below_threshold = channels.end_count(ReachEnd::BelowThreshold);
    let channel_closed_surplus = channels.end_count(ReachEnd::ClosedSurplus);
    let delta_count = channels.delta_count();
    let delta_arms = channels.delta_arm_count();
    let lakes = net.lakes();
    let lake_count = lakes.lakes().len();
    let lake_water = lakes.kind_count(LakeKind::Lake);
    let lake_inland_sea = lakes.kind_count(LakeKind::InlandSea);
    let lake_swamp = lakes.kind_count(LakeKind::Swamp);
    let lake_dry = lakes.kind_count(LakeKind::DryBasin);
    let lake_closed = lakes.kind_count(LakeKind::ClosedSurplus);
    let lake_sea_connected = lakes.kind_count(LakeKind::SeaConnected);
    let lake_frozen = lakes.lakes().iter().filter(|lake| lake.frozen).count();
    let lake_rift = lakes.lakes().iter().filter(|lake| lake.rift).count();
    let lake_high = lakes.lakes().iter().filter(|lake| lake.high).count();
    let lake_water_area = lakes.water_area_l2();
    let lake_unresolved = lakes.unresolved_count();
    let mut plain_sinuosity: Vec<f64> = channels
        .reaches()
        .iter()
        .filter(|reach| reach.kind == ReachKind::Channel && reach.plain && reach.sinuosity > 0.0)
        .map(|reach| reach.sinuosity)
        .collect();
    plain_sinuosity.sort_by(f64::total_cmp);
    let median_sinuosity = if plain_sinuosity.is_empty() {
        0.0
    } else {
        let mid = plain_sinuosity.len() / 2;
        if plain_sinuosity.len() % 2 == 0 {
            0.5 * (plain_sinuosity[mid - 1] + plain_sinuosity[mid])
        } else {
            plain_sinuosity[mid]
        }
    };
    // 10.1: строки «Реки и озёра», которые считаются по сети, а не по сетке.
    let river_report = plan_metrics::report_from_net(&net);
    let plan_rows = {
        let ends = river_report.ends_with_water + river_report.ends_unresolved;
        let rows = [
            (
                "где кончается река",
                format!(
                    "{} из {} устьев с водой",
                    river_report.ends_with_water, ends
                ),
                ends > 0 && river_report.ends_unresolved == 0,
            ),
            (
                "извилистость равнин",
                format!(
                    "{:.3}",
                    river_report.plain_sinuosity_median.unwrap_or(f64::NAN)
                ),
                river_report
                    .plain_sinuosity_median
                    .is_some_and(|v| (1.2..=2.0).contains(&v)),
            ),
            (
                "ширина устья/истока",
                format!(
                    "вдвое шире у {}/{}, длиннее 5 L",
                    river_report.wider_mouth, river_report.long_reaches
                ),
                river_report.long_reaches > 0
                    && river_report.wider_mouth == river_report.long_reaches,
            ),
            (
                "длинные реки, L",
                format!("{:.2}", river_report.max_reach_l),
                river_report.max_reach_l > 15.0,
            ),
            (
                "озёра выше моря",
                format!("{}", river_report.high_lakes),
                river_report.high_lakes > 0,
            ),
        ];
        rows.iter()
            .map(|(name, value, ok)| {
                format!(
                    "10.1 {name}: {value} — {}",
                    if *ok {
                        "в цели"
                    } else {
                        "НЕ в цели"
                    }
                )
            })
            .collect::<Vec<_>>()
            .join("\n             ")
    };
    let query_start = Instant::now();
    let (channel_query, lake_query) = generator
        .drainage_surface_query(x, z)
        .map_err(|error| error.to_string())?;
    let query_ms = query_start.elapsed().as_secs_f64() * 1000.0;
    let effective = generator
        .hydrology_at(x, z)
        .map_err(|error| error.to_string())?;
    let effective_kind = effective.kind.as_str();
    let effective_river = effective.river;
    let effective_water = effective.water;
    let effective_deferred = effective.r2_deferred;
    let effective_swamp = effective.swamp;
    let effective_dry = effective.dry_basin;
    let effective_floodplain = effective.floodplain;
    let effective_gallery = effective.gallery;
    let query_radius = litho_core::channel::max_query_radius_l(generator.params());
    let query_networks = channel_query.networks_considered;
    let query_core = channel_query.core;
    let query_valley = channel_query.valley;
    let query_plate = channel_query
        .nearest
        .map_or_else(|| "null".to_string(), |hit| hit.plate_id.to_string());
    let query_distance = channel_query.nearest.map_or_else(
        || "null".to_string(),
        |hit| format!("{:.9}", hit.distance_l),
    );
    let query_delta = channel_query.delta;
    let lake_query_water = lake_query.water;
    let lake_query_shore = lake_query.shore;
    let lake_query_basin = lake_query.basin;
    let lake_query_kind = lake_query
        .nearest
        .map_or_else(|| "null".to_string(), |hit| hit.kind.as_str().to_string());
    let lake_query_level = lake_query
        .nearest
        .and_then(|hit| hit.level_km)
        .map_or_else(|| "null".to_string(), |level| format!("{level:.9}"));
    let hash = generator.params().params_hash();
    if args.iter().any(|arg| arg == "--json") {
        println!(
            "{{\"stage\":\"T110-T116\",\"acceptance\":false,\"connected_to_game_fields\":true,\"effective_kind\":\"{effective_kind}\",\"effective_river\":{effective_river:.9},\"effective_water\":{effective_water:.9},\"effective_deferred\":{effective_deferred:.9},\"effective_swamp\":{effective_swamp:.9},\"effective_dry\":{effective_dry:.9},\"effective_floodplain\":{effective_floodplain:.9},\"effective_gallery\":{effective_gallery:.9},\"seed\":{},\"mode\":\"{}\",\"version\":\"{}\",\"params_hash\":\"{hash:016x}\",\"plate_id\":{},\"at\":[{x},{z}],\"nodes_total\":{},\"nodes_plate\":{},\"nodes_ring\":{},\"outlets_sea\":{sea},\"outlets_rift\":{rift},\"outlets_transform\":{transform},\"depressions_filled\":{filled},\"depressions_closed\":{closed},\"max_depth_km\":{max_depth:.9},\"climate_nodes\":{climate_nodes},\"endorheic_basins\":{endorheic},\"max_discharge_mm_l2\":{max_q:.9},\"export_mm_l2\":{export:.9},\"evaporation_mm_l2\":{evaporation:.9},\"storage_mm_l2\":{storage:.9},\"channel_reaches\":{reaches},\"channel_segments\":{channel_segments},\"channel_baskets\":{baskets},\"channel_length_l\":{channel_length:.9},\"channel_unresolved\":{unresolved},\"channel_boundary\":{channel_boundary},\"channel_below_threshold\":{channel_below_threshold},\"channel_closed_surplus\":{channel_closed_surplus},\"plain_sinuosity_median\":{median_sinuosity:.9},\"channel_query_networks\":{query_networks},\"channel_query_radius_l\":{query_radius:.9},\"channel_query_core\":{query_core:.9},\"channel_query_valley\":{query_valley:.9},\"channel_query_plate\":{query_plate},\"channel_query_distance_l\":{query_distance},\"channel_query_delta\":{query_delta:.9},\"delta_fans\":{delta_count},\"delta_arms\":{delta_arms},\"lake_surfaces\":{lake_count},\"lake_water\":{lake_water},\"lake_inland_sea\":{lake_inland_sea},\"lake_swamp\":{lake_swamp},\"lake_dry_basin\":{lake_dry},\"lake_closed_surplus\":{lake_closed},\"lake_sea_connected\":{lake_sea_connected},\"lake_frozen\":{lake_frozen},\"lake_rift\":{lake_rift},\"lake_high_r2\":{lake_high},\"lake_water_area_l2\":{lake_water_area:.9},\"lake_unresolved\":{lake_unresolved},\"lake_query_water\":{lake_query_water:.9},\"lake_query_shore\":{lake_query_shore:.9},\"lake_query_basin\":{lake_query_basin:.9},\"lake_query_kind\":\"{lake_query_kind}\",\"lake_query_level_km\":{lake_query_level},\"channel_query_ms\":{query_ms:.6},\"cold_ms\":{cold_ms:.6},\"warm_ms\":{warm_ms:.6}}}",
            opts.seed,
            opts.mode.as_str(),
            opts.version.as_str(),
            plate.id,
            nodes.len(),
            plate_nodes,
            nodes.len() - plate_nodes,
        );
    } else {
        println!(
            "T110–T116 drainage: сеть подключена к C/E/W и биомам (R1); собственного PV/воды выше моря нет\n\
             seed={seed} mode={mode} version={version} params={hash:016x} plate={plate}\n\
             узлы: всего {total}, своей плиты {plate_nodes}, кольцо {ring}; выходы: море {sea}, рифт {rift}, трансформ {transform}\n\
             впадины: заполненные {filled}, замкнутые без выхода {closed}, бессточные {endorheic}; max глубина {max_depth:.6} км\n\
             климат: {climate_nodes} узлов; max Q {max_q:.3} мм·L²/год; экспорт {export:.3}, испарение {evaporation:.3}, замкнутый избыток {storage:.3}\n\
             передача T113: узлов-передач {handoff_nodes}, русел за границу {handoff_reaches}; принято от соседей {inflow:.3}, отдано соседям {handed:.3} мм·L²/год (входит в экспорт)\n\
             русла T112: {reaches} цепочек, {channel_segments} отрезков, {baskets} корзин, длина {channel_length:.3} L; незакрытых концов {unresolved} (граница плиты {channel_boundary}, ниже Q_min {channel_below_threshold}, замкнутый избыток {channel_closed_surplus}); медиана извилистости равнинных {median_sinuosity:.3}\n\
             дельты T114: вееров {delta_count}, рукавов {delta_arms}; озёра/котловины: поверхностей {lake_count} (озеро {lake_water}, внутр. море {lake_inland_sea}, болото {lake_swamp}, сухая {lake_dry}, замкнутый избыток {lake_closed}, морская связь {lake_sea_connected}), замёрзших {lake_frozen}, рифтовых {lake_rift}, высоких R2 {lake_high}, площадь воды {lake_water_area:.3} L², без уровня {lake_unresolved}\n\
             общий запрос T113/T114: сетей {query_networks}, радиус {query_radius:.3} L, ядро {query_core:.3}, долина {query_valley:.3}, дельта {query_delta:.3}; ближайшее русло плиты {query_plate}, расстояние {query_distance} L; озеро вода {lake_query_water:.3}, берег {lake_query_shore:.3}, котловина {lake_query_basin:.3}, тип {lake_query_kind}, уровень {lake_query_level} км; запрос {query_ms:.3} мс\n\
             T115 эффективно: тип {effective_kind}, река {effective_river:.3}, вода R1 {effective_water:.3}, отложено R2 {effective_deferred:.3}, галерейный лес {effective_gallery:.3}\n\
             {plan_rows}\n\
             время: cold {cold_ms:.3} мс, warm {warm_ms:.3} мс (один раннер, не приёмка T160)",
            seed = opts.seed,
            mode = opts.mode.as_str(),
            version = opts.version.as_str(),
            plate = plate.id,
            total = nodes.len(),
            ring = nodes.len() - plate_nodes,
            handoff_nodes = nodes
                .iter()
                .filter(|node| node.outlet == litho_core::drainage::DrainageOutlet::Handoff)
                .count(),
            handoff_reaches = net
                .channels()
                .end_count(litho_core::channel::ReachEnd::Handoff),
            inflow = net.runoff().inflow_mm_l2(),
            handed = net.runoff().handoff_mm_l2(),
            plan_rows = plan_rows,
        );
    }
    Ok(())
}

/// T79: цена редких колонок дальнего рельефа (LOD). Horizon просит тайлы
/// 16 × 16 колонок с шагом 4…128 блоков и для каждой колонки зовёт
/// `field_column`. Здесь тот же рисунок запросов: квадрат соседних тайлов у
/// центра, все холодные (решётки луча сброшены, сети рек прогреты).
fn cmd_lod(args: &[String]) -> Result<(), String> {
    let opts = options_from(args)?;
    let tiles = match value(args, "--tiles") {
        Some(text) => text.parse::<usize>().map_err(|e| format!("--tiles: {e}"))?,
        None => 3,
    };
    let strides: Vec<i64> = match value(args, "--strides") {
        Some(text) => text
            .split(',')
            .map(|part| {
                part.trim()
                    .parse::<i64>()
                    .map_err(|e| format!("--strides: {e}"))
            })
            .collect::<Result<_, _>>()?,
        None => vec![4, 8, 16, 32, 64, 128],
    };
    if tiles == 0 || strides.is_empty() || strides.iter().any(|s| *s <= 0) {
        return Err("--tiles должен быть > 0, шаги --strides — целые > 0".to_string());
    }
    let json = args.iter().any(|arg| arg == "--json");
    let fields = [
        Field::Continents,
        Field::Erosion,
        Field::Ridges,
        Field::Temperature,
        Field::Vegetation,
    ];
    const SIDE: i64 = 16;
    // Точек прогрева сетей рек на сторону тайла.
    const WARM: i64 = 9;
    let mut generator = with_ray_lattice(generator(&opts)?, args)?;
    let mut sink = 0.0_f64;
    let mut rows = Vec::new();
    for &stride in &strides {
        // Тайлы стоят на сетке своего шага вплотную друг к другу квадратом
        // `tiles × tiles`, как их просит Horizon: соседние тайлы делят узлы
        // решёток, но не колонки.
        let span = stride * SIDE;
        let (cx, cz) = (
            (opts.center_x / span as f64).floor() as i64 * span,
            (opts.center_z / span as f64).floor() as i64 * span,
        );
        let origins: Vec<(i64, i64)> = (0..tiles * tiles)
            .map(|k| {
                let (i, j) = ((k % tiles) as i64, (k / tiles) as i64);
                (cx + i * span, cz + j * span)
            })
            .collect();
        // Сети рек строятся один раз на плиту и меряются отдельно
        // (`drainage`): прогреваем их в точках вне сетки колонок.
        for &(ox, oz) in &origins {
            for wz in 0..WARM {
                for wx in 0..WARM {
                    let fx = wx as f64 / (WARM - 1) as f64;
                    let fz = wz as f64 / (WARM - 1) as f64;
                    sink += generator.field_column(
                        Field::Continents,
                        ox as f64 + fx * (span - stride) as f64 + 0.5,
                        oz as f64 + fz * (span - stride) as f64 + 0.5,
                    );
                }
            }
        }
        let lattice_l = generator.params().boundaries.ray_lattice_l;
        generator = generator.with_ray_lattice(lattice_l);
        let mut per_tile = Vec::with_capacity(origins.len());
        for &(ox, oz) in &origins {
            let start = Instant::now();
            for iz in 0..SIDE {
                for ix in 0..SIDE {
                    let x = (ox + ix * stride) as f64;
                    let z = (oz + iz * stride) as f64;
                    for field in fields {
                        sink += generator.field_column(field, x, z);
                    }
                }
            }
            per_tile.push(start.elapsed().as_secs_f64() * 1e3 / (SIDE * SIDE) as f64);
        }
        per_tile.sort_by(f64::total_cmp);
        let median = per_tile[per_tile.len() / 2];
        let worst = per_tile[per_tile.len() - 1];
        let columns = (origins.len() as i64 * SIDE * SIDE) as f64;
        let mean = per_tile.iter().sum::<f64>() / per_tile.len() as f64;
        let rays = generator.ray_nodes() as f64 / columns;
        let nodes = generator.ray_field_nodes() as f64 / columns;
        rows.push((stride, mean, median, worst, rays, nodes));
    }
    if json {
        let body = rows
            .iter()
            .map(|(stride, mean, median, worst, rays, nodes)| {
                format!(
                    "{{\"stride\":{stride},\"ms_per_column_mean\":{mean:.5},\"ms_per_column\":{median:.5},\"ms_per_column_worst\":{worst:.5},\"rays_per_column\":{rays:.4},\"field_nodes_per_column\":{nodes:.3}}}"
                )
            })
            .collect::<Vec<_>>()
            .join(",");
        println!(
            "{{\"seed\":{seed},\"mode\":\"{mode}\",\"version\":\"{version}\",\"tiles\":{tiles},\"ray_lattice_l\":{lattice:?},\"ray_field_l\":{field:?},\"strides\":[{body}]}}",
            seed = opts.seed,
            mode = opts.mode.as_str(),
            version = opts.version.as_str(),
            lattice = generator.params().boundaries.ray_lattice_l,
            field = generator.params().boundaries.ray_field_l,
        );
        return Ok(());
    }
    println!(
        "lod ({version}, {mode}, сид {seed}): квадрат {tiles} × {tiles} холодных тайлов по 16 × 16 колонок на шаг, решётка луча {lattice} L, решётка высот {field} L (sink={sink:.3})",
        version = opts.version.as_str(),
        mode = opts.mode.as_str(),
        seed = opts.seed,
        lattice = generator.params().boundaries.ray_lattice_l,
        field = generator.params().boundaries.ray_field_l,
    );
    println!(
        "  шаг, блоков | мс/колонку: среднее | медиана тайлов | худший тайл | лучей/колонку | узлов высот/колонку"
    );
    for (stride, mean, median, worst, rays, nodes) in rows {
        println!(
            "  {stride:>11} | {mean:>19.4} | {median:>14.4} | {worst:>11.4} | {rays:>13.3} | {nodes:>19.2}"
        );
    }
    Ok(())
}

fn cmd_bench(args: &[String]) -> Result<(), String> {
    let opts = options_from(args)?;
    let chunk_target_ms = match value(args, "--chunk-target-ms") {
        Some(text) => text
            .parse::<f64>()
            .map_err(|e| format!("--chunk-target-ms: {e}"))?,
        None => DEFAULT_CHUNK_TARGET_MS,
    };
    if !chunk_target_ms.is_finite() || chunk_target_ms <= 0.0 {
        return Err("--chunk-target-ms должен быть конечным и > 0".into());
    }
    let enforce_chunk_target = args.iter().any(|arg| arg == "--enforce-chunk-target");
    let generator = with_ray_lattice(generator(&opts)?, args)?;
    let n = 1000;
    let mut sink = 0.0_f64;
    let mut refs = [0.0_f64; 3];
    let mut fasts = [0.0_f64; 3];
    for (r, f) in refs.iter_mut().zip(fasts.iter_mut()) {
        // Медиана трёх сглаживает шум разделяемого раннера, чтобы гейт не
        // срабатывал от чужой нагрузки на CPU. Отношение двух путей считается
        // в одном процессе и потому не зависит от абсолютной скорости машины.
        let start = Instant::now();
        for k in 0..n {
            let x = k as f64 * 0.75;
            if let Some(full) = generator.sample_reference(x, -x * 0.5) {
                sink += full.vanilla.c;
            }
        }
        *r = start.elapsed().as_secs_f64() / n as f64 * 1e6;
        let start = Instant::now();
        for k in 0..n {
            sink += generator.field(Field::Continents, k as f64 * 0.75, 64.0, -k as f64 * 0.375);
        }
        *f = start.elapsed().as_secs_f64() / n as f64 * 1e6;
    }
    refs.sort_by(f64::total_cmp);
    fasts.sort_by(f64::total_cmp);
    let reference = refs[1];
    let fast = fasts[1];
    let ratio = reference / fast.max(1e-9);
    println!(
        "bench: медиана 3 прогонов — эталон {reference:.1} мкс/точку, быстрый путь {fast:.1} мкс/поле, ускорение {ratio:.3}× (sink={sink:.3})"
    );
    println!(
        "bench: бюджет 14.4 = 150 мкс/поле — {budget}; гейт регрессии: быстрый/эталон ≤ {limit:.2} (прошлое 1.079, допуск 2 %)",
        budget = if fast <= 150.0 {
            "выполнен"
        } else {
            "НЕ выполнен (Д-019, пункт 5 в работе)"
        },
        limit = BENCH_MAX_FAST_OVER_REF,
    );
    // T160: кэш колонки — несколько полей в одной (x,z). Это диагностика,
    // не новый гейт: cold считает первое поле колонки, warm — попадание кэша.
    let column_fields = [
        Field::Continents,
        Field::Erosion,
        Field::Ridges,
        Field::Temperature,
        Field::Vegetation,
    ];
    let cn = 256_usize;
    let mut column_pass = || {
        let start = Instant::now();
        for k in 0..cn {
            let x = k as f64 * 0.75;
            for field in column_fields {
                sink += generator.field(field, x, 64.0, -x * 0.375);
            }
        }
        start.elapsed().as_secs_f64() / (cn * column_fields.len()) as f64 * 1e6
    };
    let column_cold = column_pass();
    let column_warm = column_pass();
    println!(
        "bench T160: колонка 5 полей — cold {column_cold:.1} мкс/поле, warm {column_warm:.1} мкс/поле, кэш {ratio:.2}× (sink={sink:.3})",
        ratio = column_cold / column_warm.max(1e-9)
    );
    // К4 / шаг 6: отдельный замер на чанк и на колонку для v1-dev. Повторы
    // показывают и холодный проход, и попадание в кэш колонки T160.
    let chunk_columns = CHUNK_SIDE * CHUNK_SIDE;
    // Д-057: сети рек соседних плит строятся один раз на плиту (сотни мс) и
    // меряются отдельно (`drainage`, cold). Здесь нужна цена колонок, поэтому
    // углы и центр области трогаем заранее, в точках вне сетки чанка: иначе
    // одна постройка сети, случайно попавшая в чанк, утраивает «мс/чанк».
    let chunk_span = ((CHUNK_SIDE - 1) * 4) as f64;
    let (chunk_x, chunk_z) = (opts.center_x.floor(), opts.center_z.floor());
    for (fx, fz) in [(0.0, 0.0), (1.0, 0.0), (0.0, 1.0), (1.0, 1.0), (0.5, 0.5)] {
        sink += generator.field(
            Field::Continents,
            chunk_x + fx * chunk_span + 0.5,
            64.0,
            chunk_z + fz * chunk_span + 0.5,
        );
    }
    // Д-059: прогрев и замеры выше уже посчитали узлы решётки луча влаги
    // вокруг чанка. Сбрасываем решётку и кэш колонок (сети рек остаются):
    // холодный чанк обязан заплатить за свои лучи сам.
    let lattice_l = generator.params().boundaries.ray_lattice_l;
    let generator = generator.with_ray_lattice(lattice_l);
    // Д-057: холодный проход — ровно один. Раньше время трёх повторов (один
    // холодный и два из кэша) делилось на три, и «cold» выходил втрое меньше.
    let mut chunk_pass = |repeats: usize| {
        let start = Instant::now();
        for _ in 0..repeats {
            for iz in 0..CHUNK_SIDE {
                for ix in 0..CHUNK_SIDE {
                    let x = chunk_x + (ix * 4) as f64;
                    let z = chunk_z + (iz * 4) as f64;
                    for field in column_fields {
                        sink += generator.field(field, x, 64.0, z);
                    }
                }
            }
        }
        start.elapsed().as_secs_f64() / repeats as f64 * 1e3
    };
    let chunk_cold = chunk_pass(1);
    let chunk_warm = chunk_pass(CHUNK_REPEATS);
    let per_column_ms = chunk_cold / chunk_columns as f64;
    if generator.params().version.is_water_relief_dev() {
        println!(
            "bench K4: лучей влаги на холодный чанк — {rays} на {chunk_columns} колонок \
             (эталон: луч на колонку); шаг решётки {lattice_l} L",
            rays = generator.ray_nodes(),
        );
    }
    let target_status = if chunk_cold <= chunk_target_ms {
        "в цели"
    } else {
        "ВЫШЕ цели"
    };
    println!(
        "bench K4 ({version}): чанк {side}×{side}×{fields} — cold {cold:.2} мс/чанк, \
         warm {warm:.2} мс/чанк, {column:.3} мс/колонка, цель {target:.2} мс/чанк — \
         {status} ({gate}; sink={sink:.3})",
        version = opts.version.as_str(),
        side = CHUNK_SIDE,
        fields = column_fields.len(),
        cold = chunk_cold,
        warm = chunk_warm,
        column = per_column_ms,
        target = chunk_target_ms,
        status = target_status,
        gate = if enforce_chunk_target {
            "гейт включён"
        } else {
            "диагностика, гейт выключен"
        },
        sink = sink
    );
    if enforce_chunk_target && chunk_cold > chunk_target_ms {
        return Err(format!(
            "bench: cold чанк {chunk_cold:.2} мс > цели {chunk_target_ms:.2} мс"
        ));
    }
    if fast > reference * BENCH_MAX_FAST_OVER_REF {
        return Err(format!(
            "bench: регрессия — быстрый путь {fast:.1} мкс против эталона {reference:.1} мкс \
             (в {slow:.3} раза), прошлое было 1.079; мерж запрещён",
            slow = fast / reference.max(1e-9),
        ));
    }
    Ok(())
}

fn atlas_html() -> String {
    let mut cards = String::new();
    for seed in SWEEP_SEEDS {
        for mode in Mode::ALL {
            let name = format!("s{seed}-{mode}", mode = mode.as_str());
            cards.push_str(&format!(
                "  <div class=\"card\"><a href=\"sweep/{name}.png\"><img src=\"sweep/{name}.png\" alt=\"{name}\"></a>\n    <p>Сид {seed} · {label}</p></div>\n",
                label = if mode == Mode::Scientific { "научный режим" } else { "геймплейный режим" },
            ));
        }
    }
    format!(
        r#"<!doctype html>
<html lang="ru"><head><meta charset="utf-8"><title>Litospherity — атлас 16 сидов</title>
<style>
 body {{ background:#101820; color:#e8eef4; font:16px/1.5 system-ui,sans-serif; margin:0; padding:28px; }}
 h1 {{ font-size:26px; }} p.lead {{ color:#a9bac9; max-width:900px; }}
 .grid {{ display:grid; grid-template-columns:repeat(auto-fill,minmax(230px,1fr)); gap:16px; }}
 .card {{ background:#1b2733; border:1px solid #2c3e50; border-radius:10px; padding:10px; }}
 .card img {{ width:100%; display:block; border-radius:6px; }}
 .card p {{ margin:8px 2px 2px; font-size:14px; }}
 h2 {{ margin-top:34px; font-size:20px; }}
 li {{ margin:5px 0; }}
</style></head><body>
<h1>Атлас: 16 сидов × 2 режима</h1>
<p class="lead">Каждая картинка — один и тот же слой рельефа `height` и один
и тот же кадр 25×25 км (шаг ≈97,7 блока на пиксель) в обоих режимах. Но `L` в
научном режиме вчетверо крупнее, поэтому игровой кадр — это 100×100 L, а научный —
25×25 L: одни и те же материки выглядят вчетверо крупнее, и пары больше не
совпадают до последнего пикселя. Кадр уменьшен с 50 до 25 км, а размер вырос со
192 до 256 пикселей — шаг стал в 2,7 раза мельче, материки не мельчат. Зелёное —
суша, синее — океан. Нажми, чтобы открыть в полный размер.
Это материал для оценки по чеклисту 12.5: смотри, достаточно ли разные материки,
нет ли сетки, не один ли сплошной суперматерик и не россыпь ли мелких островов.</p>
<div class="grid">
{cards}</div>
<h2>Что отметить автору (чеклист 12.5)</h2>
<ul>
<li>А1. Горы на сближающихся границах, жёлоба и островные дуги, срединные хребты и рифты.</li>
<li>А2. Пояса идут от полюсов по порядку, между полюсами — широкие экваториальные зоны.</li>
<li>А3. Пустыни на западных берегах 15–30° и в глубине материков, влажные наветренные берега.</li>
<li>А4. Тайга в глубине материков высоких широт, тундра ближе к полюсам.</li>
<li>А5. Нигде не видно сетки: прямых линий, одинаковых повторов, кругов.</li>
<li>Б1. От точки появления в пределах 2000 блоков не меньше 4 разных биомов.</li>
<li>Б3. Реки есть и большинство доходит до моря или большой реки.</li>
<li>Б4. Материки разные: не одни мелкие острова и не один сплошной суперматерик.</li>
</ul>
<p class="lead">Ответ можно дать одной фразой: «нравится / не нравится / хочу вот так».
Код читать не нужно.</p>
<p class="lead">См. также <a href="index.html" style="color:#7fc4ff">все слои сида 42</a> ·
<a href="compare.html" style="color:#7fc4ff">сравнение с обычным Minecraft</a> ·
<a href="before-after.html" style="color:#7fc4ff">что изменилось: было / стало</a>.</p>
</body></html>
"#
    )
}

fn write_atlas(dir: &Path) -> Result<(), String> {
    std::fs::write(
        dir.parent().unwrap_or(Path::new(".")).join("atlas.html"),
        atlas_html(),
    )
    .map_err(|e| format!("запись atlas.html: {e}"))
}

/// Д-024 / Э2: разбивка времени по слоям, чтобы ускорять то, что реально
/// дорого, не меняя ни одного числа и ни одного замороженного хеша.
/// Д-026 / `freeze v0`: хеши параметров прямо из кода, а не из документа.
/// CI сверяет их с зафиксированными значениями, поэтому любая правка чисел
/// краснеет ещё до пересъёмки карт.
fn cmd_hash() -> Result<(), String> {
    for mode in Mode::ALL {
        let hash = Params::defaults(GenVersion::V0, mode).params_hash();
        println!("{} = {hash:016x}", mode.as_str());
    }
    Ok(())
}

fn cmd_profile() -> Result<(), String> {
    let generator =
        Generator::new(42, Mode::Gameplay, GenVersion::V0).map_err(|error| error.to_string())?;
    let n = 2000_usize;
    let points: Vec<(f64, f64)> = (0..n)
        .map(|k| {
            let x = k as f64 * 0.75;
            (x, -x * 0.5)
        })
        .collect();

    fn measure<F>(label: &str, points: &[(f64, f64)], mut f: F) -> f64
    where
        F: FnMut(f64, f64) -> f64,
    {
        let start = Instant::now();
        let mut sink = 0.0_f64;
        for &(x, z) in points {
            sink += f(x, z);
        }
        let us = start.elapsed().as_secs_f64() / points.len() as f64 * 1e6;
        println!("profile: {label:<22} {us:8.1} мкс/точку");
        sink
    }

    let mut sink = 0.0_f64;
    sink += measure("плиты", &points, |x, z| {
        generator
            .plate_sample(x, z)
            .map(|p| p.d_ab_l)
            .unwrap_or(0.0)
    });
    sink += measure("плиты + кора", &points, |x, z| {
        generator.crust_sample(x, z).map(|c| c.e_km).unwrap_or(0.0)
    });
    sink += measure("климат (луч 32)", &points, |x, z| {
        generator
            .climate_sample(x, z)
            .map(|c| c.precip.p_mm)
            .unwrap_or(0.0)
    });
    sink += measure("эталон целиком", &points, |x, z| {
        generator
            .world_sample(x, z)
            .map(|w| w.vanilla.c)
            .unwrap_or(0.0)
    });
    sink += measure("33 полюса", &points, |x, z| {
        let base = generator.macro_point(x, z);
        let mut acc = 0.0_f64;
        for k in 0..33 {
            let q = litho_core::math::Vec2::new(base.x - k as f64 * 0.25, base.z);
            acc += litho_core::climate::pole_sample(q, 42, generator.params())
                .map(|p| p.phi_deg)
                .unwrap_or(0.0);
        }
        acc
    });
    // Д-027: где именно внутри `surface_at` уходят 850 мкс.
    sink += measure("33 kappa_global", &points, |x, z| {
        let base = generator.macro_point(x, z);
        let mut acc = 0.0_f64;
        for k in 0..33 {
            let q = litho_core::math::Vec2::new(base.x - k as f64 * 0.25, base.z);
            acc += litho_core::crust::kappa_global(q, 42, generator.params());
        }
        acc
    });
    sink += measure("33 plate_query", &points, |x, z| {
        let base = generator.macro_point(x, z);
        let mut acc = 0.0_f64;
        for k in 0..33 {
            let q = litho_core::math::Vec2::new(base.x - k as f64 * 0.25, base.z);
            acc += litho_core::plates::plate_query(q, 42, generator.params())
                .map(|p| p.d_ab_l)
                .unwrap_or(0.0);
        }
        acc
    });
    sink += measure("33 crust_from_sample", &points, |x, z| {
        let base = generator.macro_point(x, z);
        let mut acc = 0.0_f64;
        for k in 0..33 {
            let q = litho_core::math::Vec2::new(base.x - k as f64 * 0.25, base.z);
            if let Some(pl) = litho_core::plates::plate_query(q, 42, generator.params()) {
                acc += litho_core::crust::crust_from_sample(q, &pl, 42, generator.params()).e_km;
            }
        }
        acc
    });
    println!("profile: sink={sink:.3} (чтобы оптимизатор не выкинул замеры)");
    std::hint::black_box(sink);
    Ok(())
}

/// `sweep`: 16 сидов × 2 режима, слой `height`, плюс HTML-атлас (T64).
fn cmd_sweep(args: &[String]) -> Result<(), String> {
    let out = value(args, "--out").unwrap_or_else(|| "docs/images/sweep".to_string());
    let dir = Path::new(&out);
    std::fs::create_dir_all(dir).map_err(|e| format!("не могу создать '{out}': {e}"))?;
    // Д-021: раньше bpp зависел от режима и обе картинки снимали одну и ту же
    // площадь 200×200 L — пары были попиксельно одинаковыми. Теперь шаг в
    // блоках общий, а кадр уменьшен вдвое, чтобы материки не мельчали.
    let size = 256_usize;
    let bpp = 100.0 * 250.0 / size as f64;
    for seed in SWEEP_SEEDS {
        for mode in Mode::ALL {
            let opts = RenderOptions {
                seed,
                mode,
                version: GenVersion::V0,
                center_x: 0.0,
                center_z: 0.0,
                size,
                bpp,
                path_fast: false,
                pv: false,
            };
            let image = render::render_layer(&opts, "height")?;
            let name = format!("s{seed}-{mode}", mode = mode.as_str());
            let png_path = dir.join(format!("{name}.png"));
            png::write_png(&png_path, &image)
                .map_err(|e| format!("запись '{}': {e}", png_path.display()))?;
            let hash = Params::defaults(GenVersion::V0, mode).params_hash();
            std::fs::write(
                dir.join(format!("{name}.json")),
                render::metadata(&opts, "height", hash),
            )
            .map_err(|e| format!("запись json: {e}"))?;
            println!("{name}: {}", png_path.display());
        }
    }
    write_atlas(dir)?;
    Ok(())
}

/// T151 / 10.1: вердикт автоматических критериев границ биома.
///
/// Полный объём — 16 сидов × 2 режима при сетке границ ≥200×200 L; такой скан
/// на одном прогоне слишком дорог, поэтому команда принимает подмножество:
/// `--mode` ограничивает режим, `--seed` — один сид, `--seeds 0,42,7` — список.
/// Итоговый вердикт `NO-VOLUME` означает «числа в порядке, но объём не тот»:
/// неполный скан не доказывает выполнение 10.1.
/// Замер строки 10.1 «озёра выше моря: на 16 сидах есть озёра на высоте 80 и выше».
/// Сетка `grid × grid` точек по квадрату `span_l` L вокруг (0, 0). Берётся уровень
/// воды R2 в блоках (`LakeHit::level_blocks`) для водоёмов `LakeKind::Lake`.
/// Озеро ловится, только если в сетке попала его вода: это нижняя оценка.
fn cmd_lake_levels(args: &[String]) -> Result<(), String> {
    let opts = options_from(args)?;
    let span_l = match value(args, "--span-l") {
        Some(text) => text.parse::<f64>().map_err(|e| format!("--span-l: {e}"))?,
        None => 200.0,
    };
    let grid = match value(args, "--grid") {
        Some(text) => text.parse::<usize>().map_err(|e| format!("--grid: {e}"))?,
        None => 200,
    };
    if !(span_l > 0.0 && span_l.is_finite()) || grid == 0 {
        return Err("--span-l > 0, --grid ≥ 1".into());
    }
    let generator =
        Generator::new(opts.seed, opts.mode, opts.version).map_err(|e| e.to_string())?;
    let side = span_l * opts.mode.l_blocks();
    let step = side / grid as f64;
    let threshold = 80.0_f64;
    let mut water_points = 0usize;
    let mut max_level = f64::NEG_INFINITY;
    let mut lakes_seen = std::collections::BTreeSet::new();
    let mut lakes_high = std::collections::BTreeSet::new();
    for j in 0..grid {
        for i in 0..grid {
            let x = -side / 2.0 + (i as f64 + 0.5) * step;
            let z = -side / 2.0 + (j as f64 + 0.5) * step;
            let sample = generator
                .hydrology_levels_at(x, z)
                .map_err(|error| error.to_string())?;
            let Some(hit) = sample.lakes.water_hit else {
                continue;
            };
            if hit.kind != LakeKind::Lake {
                continue;
            }
            let Some(level) = hit.level_blocks else {
                continue;
            };
            water_points += 1;
            max_level = max_level.max(level);
            lakes_seen.insert((hit.plate_id, hit.lake));
            if level >= threshold {
                lakes_high.insert((hit.plate_id, hit.lake));
            }
        }
    }
    let verdict = if lakes_high.is_empty() {
        "НЕТ"
    } else {
        "ЕСТЬ"
    };
    let max_text = if max_level.is_finite() {
        format!("{max_level:.1}")
    } else {
        "нет".to_string()
    };
    println!(
        "сид={} режим={} сетка={grid}×{grid} span={span_l} L: точек воды озёр {water_points}, \
         озёр в сетке {}, макс. уровень {max_text} блоков, озёр ≥{threshold:.0}: {} → {verdict}",
        opts.seed,
        opts.mode.as_str(),
        lakes_seen.len(),
        lakes_high.len(),
    );
    Ok(())
}

fn cmd_acceptance(args: &[String]) -> Result<(), String> {
    let base = options_from(args)?;
    let Some(model) = height_model_for(args, &base)? else {
        return Err("acceptance требует предпросмотр высоты: --game-data ПУТЬ, \
             --synthetic-height или --version v1-dev"
            .into());
    };
    let opts = height_stats::StatsOptions::parse(args, &base)?;
    let seeds = acceptance_seeds(args, &base)?;
    let modes = acceptance_modes(args, base.mode);
    let json_output = args.iter().any(|arg| arg == "--json");
    let mut summary = acceptance::Summary::default();
    for seed in seeds {
        for mode in modes.iter().copied() {
            let mut run = base.clone();
            run.seed = seed;
            run.mode = mode;
            let stats = height_stats::HeightStats::collect(&run, &opts, &model)?;
            summary.push(acceptance::RunVerdict::from_stats(&stats));
        }
    }
    if json_output {
        print!("{}", summary.json());
    } else {
        print!("{}", summary.text());
    }
    Ok(())
}

/// Сиды для `acceptance`: `--seed` (один), `--seeds 0,42,-7` (список) или весь
/// набор 16 сидов из `SWEEP_SEEDS`.
fn acceptance_seeds(args: &[String], opts: &RenderOptions) -> Result<Vec<i64>, String> {
    if let Some(text) = value(args, "--seeds") {
        let mut seeds = Vec::new();
        for part in text.split(',') {
            let part = part.trim();
            if part.is_empty() {
                continue;
            }
            seeds.push(
                part.parse::<i64>()
                    .map_err(|e| format!("--seeds '{part}': {e}"))?,
            );
        }
        if seeds.is_empty() {
            return Err("--seeds: пустой список".into());
        }
        return Ok(seeds);
    }
    if value(args, "--seed").is_some() {
        return Ok(vec![opts.seed]);
    }
    Ok(SWEEP_SEEDS.to_vec())
}

/// Режимы для `acceptance`: явный `--mode` ограничивает один режим, иначе оба.
fn acceptance_modes(args: &[String], default: Mode) -> Vec<Mode> {
    if value(args, "--mode").is_some() {
        return vec![default];
    }
    Mode::ALL.to_vec()
}

/// T123: сырые ингредиенты рельефа по сетке в TSV — для подбора гипсометрии
/// вне генератора (доли полос E, высоты, вклад гидрологии). Только v1/v1-dev.
fn cmd_dump(args: &[String]) -> Result<(), String> {
    let opts = options_from(args)?;
    if !opts.version.is_water_relief_dev() {
        return Err("dump: нужен --version v1-dev".into());
    }
    let span_l = match value(args, "--span-l") {
        Some(text) => text.parse::<f64>().map_err(|e| format!("--span-l: {e}"))?,
        None => 200.0,
    };
    let size = match value(args, "--size") {
        Some(text) => text.parse::<usize>().map_err(|e| format!("--size: {e}"))?,
        None => 32,
    };
    let g = generator(&opts)?;
    let p = g.params().clone();
    let step = span_l * opts.mode.l_blocks() / size as f64;
    let lambda_e = p.block.lambda_e_blocks;
    println!(
        "seed\tmode\tx\tz\tc\te\tw\tpv\ty\triver\tkind\twater\tfloodplain\tswamp\tdry\testuary\tdeferred\te_km\tmountain\tplateau\tiota\ta\tfoothill\tpaleo\tcraton\tescarp\tvolcanic\thills\tbasin\tbasin_km\trift_floor\trift_shoulder\tn_e\tw0\tw1\tw2\tw3\tw4\tw5\tw6\tw7\tt_bio\tratio\twater_y\tbed_y\twater_strength\tch_dist\tch_core\tch_depth\tch_mirror\tch_q\tch_end\tbank"
    );
    for j in 0..size {
        for i in 0..size {
            let x = opts.center_x + (i as f64 - size as f64 * 0.5) * step;
            let z = opts.center_z + (j as f64 - size as f64 * 0.5) * step;
            let Some(world) = g.world_sample_fast(x, z) else {
                continue;
            };
            let v = world.vanilla;
            if v.c < p.climate.ocean_c_threshold {
                continue;
            }
            let relief = g
                .try_relief_sample(x, z)
                .map_err(|e| e.to_string())?
                .ok_or("нет образца рельефа")?;
            let weights = g.morpho_weights(x, z).ok_or("нет морфозон")?;
            let n_e = litho_core::noise::fbm2_unit(
                litho_core::seed::subseed(g.seed(), litho_core::seed::SALT_RELIEF_E),
                x / lambda_e,
                z / lambda_e,
                1.0,
                3,
                0.5,
            );
            let h = world.hydrology;
            let s = world.climate.surface;
            let mut row = format!(
                "{}\t{}\t{x:.1}\t{z:.1}\t{:.4}\t{:.4}\t{:.4}\t{:.4}\t{:.2}\t{:.3}\t{}\t{:.3}\t{:.3}\t{:.3}\t{:.3}\t{:.3}\t{:.3}\t{:.4}\t{:.4}\t{:.4}\t{:.4}",
                opts.seed,
                opts.mode.as_str(),
                v.c,
                v.e,
                v.w,
                world.pv,
                world.height.surface_y,
                world.river,
                h.kind.as_str(),
                h.water,
                h.floodplain,
                h.swamp,
                h.dry_basin,
                h.estuary,
                h.r2_deferred,
                s.e_km,
                s.mountain,
                s.plateau,
                s.iota_l,
            );
            for value in [
                relief.a,
                relief.foothill,
                relief.paleosuture,
                relief.craton,
                relief.escarpment,
                relief.volcanic,
                relief.hills,
                relief.basin,
                relief.basin_depth_km,
                relief.rift_floor,
                relief.rift_shoulder,
                n_e,
            ] {
                row.push_str(&format!("\t{value:.4}"));
            }
            for value in weights.values {
                row.push_str(&format!("\t{value:.3}"));
            }
            row.push_str(&format!(
                "\t{:.2}\t{:.3}",
                world.climate.temperature.t_bio, world.climate.precip.ratio
            ));
            let l = opts.mode.l_blocks();
            row.push_str(&format!(
                "\t{:.2}\t{:.2}\t{:.3}",
                world.height.water_y, world.height.bed_y, world.height.water_strength
            ));
            match h.channels.nearest {
                Some(hit) => row.push_str(&format!(
                    "\t{:.1}\t{:.1}\t{:.2}\t{:.1}\t{:.1}\t{}",
                    hit.distance_l * l,
                    hit.core_l * l,
                    hit.depth_blocks,
                    hit.mirror_y,
                    hit.discharge_mm_l2,
                    hit.end.as_str()
                )),
                None => row.push_str("\t\t\t\t\t\t"),
            }
            row.push_str(&format!("\t{:.3}", h.channels.bank));
            println!("{row}");
        }
    }
    Ok(())
}

fn usage() -> &'static str {
    "Litospherity sandbox (этап Э1, песочница целиком)\n\n\
     Команды:\n\
       render       карты PNG в папку --out\n\
       probe        все поля в точке --at x,z\n\
       dump         T123: ингредиенты рельефа по сетке в TSV (--span-l, --size; v1-dev)\n\
       layers       список слоёв\n\
       stats        метрики 12.4 (доли климата, зональный профиль P(φ));\n\
                    с --game-data/--synthetic-height — T100\n\
       stats-all    16 сидов × 2 режима; принимает те же флаги высоты\n\
       acceptance   T151/10.1: вердикт границ PASS/FAIL/NO-VOLUME\n\
                    и ориентиры 12.4 (ORIENTATION, не приёмка)\n\
                    --seeds 0,42,-7 | --seed N | --mode | --json\n\
       seams        скачки C/E/W между соседними блоками\n\
       paths        Д-059: быстрый путь против эталона (μ, P, T/H, высота, зона)\n\
                    --n 48 --span-l 40 --min-zone-share 0.97 --ray-lattice ШАГ_L\n\
       drainage     T110–T116: сток, русла, озёра, дельты и поверхность R1 в --at x,z (v1-dev)\n\
       bench        время эталонного/быстрого пути, колонки и чанка v1-dev\n\
                    --chunk-target-ms N | --enforce-chunk-target\n\
       lod          T79: цена холодных тайлов дальнего рельефа 16 × 16 колонок\n\
                    --strides 4,8,16,32,64,128 --tiles 3 --json\n\
       profile      разбивка времени по слоям\n\
       hash         хеши параметров для замка v0\n\
       biomes       как часто меняется биом вдоль линий и размер пятен (К1)\n\
       belts        К11: биом против пояса (L1, матрица, лёд, горы);\n\
                    --gate — порог CI L1 ≤ 1 % и лёд только в t0,\n\
                    --all — 16 приёмочных сидов × оба режима (Ш8)\n\
       shores       доля берегов с сушей выше моря на 10+ в 4 блоках от воды (К4)\n\
       water-leaks  R2: инвариант «вода не уходит за берега» (v1-dev-r2),\n\
                    --size 2048 --step 4, три центра\n\
       water-points R2: до 20 мест с водой выше моря для CI и автора (v1-dev-r2),\n\
       water-stats  ВО0-3: реки (вода выше моря, врез), озёра по водоёмам, стены (v1-dev-r2),\n\
       river-profile-stats ВО5: длина по классам и водопады по высотам и долинам (диск --radius-l), JSON,\n\
       point-lake-survey ВО4: один мокрый пример каждого точечного типа в диске (--radius-l R), JSON,\n\
       point-lake-cost ВО4: парное время чанков W без/с точечными озёрами (--chunks-side N),\n\
       s0-node-cost ВО0-5: цена S0 в узлах стока и точность решётки S0 (v1-dev-w),\n\
                    --radius-l 32\n\
vanilla-biomes биом игры (копия ванильной таблицы) против нашего, горы на холмах (Д-118);\n\
             --report ПУТЬ: сверка копии с отчётом datagen biome_parameters\n\
       checkpoints  10 точек вокруг точки появления\n\
       sweep        16 сидов × 2 режима + HTML-атлас\n\
       atlas        пересобрать только HTML-атлас\n\
       help         эта справка\n\n\
     Общие флаги: --seed N (42), --mode scientific|gameplay (gameplay),\n\
       --version v0|v1|v1-dev|v1-dev-r2 (v0), --center x,z (0,0), --size N (512),\n\
       --bpp N, --path reference|fast,\n\
       --layers plates|all|список через запятую, --out ПАПКА\n\
     Слои: шум/плиты/кора, климат, зоны, биомы, пять ванильных чисел,\n\
       реки, лава и точка появления (rivers,lava,spawn); channels/lakes — T112–T114, hydrology — T115/T116, relief — T120 v1-dev.\n\
     T100: --game-data ПУТЬ (распакованные данные игры) или --synthetic-height.\n\
       stats: --span-l 200 --size 64 --relief-size 32 --relief-step 32 --boundary-size 64 --boundary-step 32 --json.\n\
       По умолчанию статистика высоты идёт быстрым путём; --path reference переключает.\n\
       v0: высота приближённая (offset без 3D-шума); синтетика не годится для приёмки.\n\
       v1-dev: собственная высота T144 автоматически; --game-data/--synthetic-height явно переопределяют.\n\
       --pv использует собственное поле PV (T141).\n"
}

fn main() -> Result<(), String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(command) = args.first() else {
        print!("{text}", text = usage());
        return Ok(());
    };
    tune::init(&args)?;
    if command == "acceptance" && !tune::label().is_empty() {
        return Err("acceptance считает только Params::defaults; --set здесь запрещён".into());
    }
    match command.as_str() {
        "render" => cmd_render(&args[1..]),
        "probe" => cmd_probe(&args[1..]),
        "dump" => cmd_dump(&args[1..]),
        "stats" => cmd_stats(&args[1..]),
        "stats-all" => cmd_stats_all(&args[1..]),
        "acceptance" => cmd_acceptance(&args[1..]),
        "lake-levels" => cmd_lake_levels(&args[1..]),
        "seams" => cmd_seams(&args[1..]),
        "lava" => cmd_lava(&args[1..]),
        "biomes" => cmd_biomes(&args[1..]),
        "belts" => cmd_belts(&args[1..]),
        "shores" => cmd_shores(&args[1..]),
        "walls" => cmd_walls(&args[1..]),
        "water-leaks" => cmd_water_leaks(&args[1..]),
        #[cfg(feature = "vanilla-noise")]
        "bank-relief" => {
            let opts = options_from(&args[1..])?;
            let step = value(&args[1..], "--step")
                .map(|s| s.parse::<usize>())
                .transpose()
                .map_err(|e| e.to_string())?
                .unwrap_or(1);
            bank_relief::run(
                opts.seed,
                opts.mode,
                opts.version,
                (opts.center_x, opts.center_z),
                opts.size,
                step,
            )
        }
        "water-points" => cmd_water_points(&args[1..]),
        "water-stats" => cmd_water_stats(&args[1..]),
        "river-profile-stats" => cmd_river_profile_stats(&args[1..]),
        "point-lake-survey" => cmd_point_lake_survey(&args[1..]),
        "point-lake-cost" => {
            let opts = options_from(&args[1..])?;
            if value(&args[1..], "--version").is_some() && !opts.version.is_water_update() {
                return Err("point-lake-cost только для v1-dev-w".into());
            }
            let side = value(&args[1..], "--chunks-side")
                .map(|s| s.parse::<usize>())
                .transpose()
                .map_err(|e| e.to_string())?
                .unwrap_or(4);
            point_lake_cost::run(opts.seed, opts.mode, (opts.center_x, opts.center_z), side)
        }
        "s0-node-cost" => cmd_s0_node_cost(&args[1..]),
        "vanilla-biomes" => cmd_vanilla_biomes(&args[1..]),
        "paths" => cmd_paths(&args[1..]),
        "drainage" => cmd_drainage(&args[1..]),
        "bench" => cmd_bench(&args[1..]),
        "lod" => cmd_lod(&args[1..]),
        "profile" => cmd_profile(),
        "hash" => cmd_hash(),
        "checkpoints" => cmd_checkpoints(&args[1..]),
        "sweep" => cmd_sweep(&args[1..]),
        "atlas" => write_atlas(Path::new(
            &value(&args[1..], "--out").unwrap_or_else(|| "docs/images/sweep".to_string()),
        )),
        "layers" => {
            for layer in LAYERS {
                println!("{layer}");
            }
            Ok(())
        }
        "help" | "--help" | "-h" => {
            print!("{text}", text = usage());
            Ok(())
        }
        other => Err(format!("неизвестная команда '{other}'; попробуйте help")),
    }
}
