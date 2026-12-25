//! xtask: документация параметров (T12/T04) и генерация шаблонов Э2
//! (T72–T75). Всё на std, без внешних крейтов: бандл уходит в workspace
//! Horizon, где лишние зависимости запрещены (план 5.4).

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use litho_core::height::SEA_LEVEL;
use litho_core::{GenVersion, Mode, Params};

/// Версия генератора, для которой сейчас собираются паки (план 6.8).
const GEN_VERSION: GenVersion = GenVersion::V0;
/// v0 остаётся в бандле неизменным; рядом собираются рабочие паки Э3.5.
const PACK_VERSIONS: [GenVersion; 2] = [GenVersion::V0, GenVersion::V1Dev];
/// Версия самого мода в `[mod] version` манифеста.
const MOD_VERSION: &str = "0.1.0";
/// Ревизия Horizon: единственное закрепление (К1, шаг 1). Подтверждена
/// автором и проверена на настоящих исходниках в CI (horizon-core-check).
const HORIZON_REV: &str = "66f3981f522b24c250b21523a70080965b940424";
/// Пять полей, которые подменяем в MVP (точка №2 плана 10.1).
/// v1-dev дополнительно переопределяет `overworld/ridges_folded` полем `pv`
/// (T141/I2-lite), `offset` своей высотой (T144/полная I2) и — с К4а/часть 1 —
/// `factor` и `jaggedness` из тех же таблиц ядра (Д-106): ванильный 3D-шум
/// больше не сдвигает поверхность относительно нашей. v0 остаётся ровно
/// с пятью полями.
const FIELDS: [&str; 5] = [
    "continents",
    "erosion",
    "ridges",
    "temperature",
    "vegetation",
];
/// v1-dev заменяет PV (`ridges_folded`), offset и factor (К4а, часть 1,
/// Д-106): игра перестаёт добавлять свой рельеф. `jaggedness` остаётся
/// ванильным (Д-117): наша таблица давала иглы на холмах, ваниль включает
/// острый шум только на пиках по нашему PV.
const I2_FIELDS: [&str; 3] = ["offset", "pv", "factor"];
/// Поля, которые v1-dev НЕ переопределяет (Д-117), и v0 тоже.
const VANILLA_FIELDS: [&str; 1] = ["jaggedness"];

fn repo_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn mod_dir() -> PathBuf {
    repo_dir().join("mod")
}

fn canonical_map(params: &Params) -> BTreeMap<String, String> {
    params
        .canonical_text()
        .lines()
        .filter_map(|line| line.split_once('='))
        .map(|(key, value)| (key.to_string(), value.to_string()))
        .collect()
}

fn cmd_params_doc(version: GenVersion) {
    let scientific = Params::defaults(version, Mode::Scientific);
    let gameplay = Params::defaults(version, Mode::Gameplay);
    let a = canonical_map(&scientific);
    let b = canonical_map(&gameplay);
    println!("# Параметры генератора {}", version.as_str());
    println!();
    let out_file = if version.as_str() == "v0" {
        "docs/PARAMS.md"
    } else {
        "docs/PARAMS-V1-DEV.md"
    };
    let version_arg = if version.as_str() == "v0" {
        String::new()
    } else {
        format!(" --version {}", version.as_str())
    };
    println!("Сгенерировано `cargo run -p xtask -- params-doc{version_arg} > {out_file}`.");
    println!("Источник правды — `Params::defaults` в `crates/litho-core/src/params.rs`.");
    println!();
    println!("| Параметр | scientific | gameplay |");
    println!("|---|---|---|");
    for (key, va) in &a {
        let vb = b.get(key).map(String::as_str).unwrap_or("—");
        println!("| `{key}` | `{va}` | `{vb}` |");
    }
    println!();
    println!(
        "params_hash: scientific = {:016x}, gameplay = {:016x}",
        scientific.params_hash(),
        gameplay.params_hash()
    );
}

fn cmd_params_hash(version: GenVersion) {
    for mode in Mode::ALL {
        let params = Params::defaults(version, mode);
        println!(
            "{name} {hash:016x}",
            name = mode.as_str(),
            hash = params.params_hash()
        );
    }
}

// ---------------------------------------------------------------- Э2, T72–T75

fn read_template(rel: &str) -> Result<String, String> {
    let path = mod_dir().join(rel);
    fs::read_to_string(&path).map_err(|e| format!("нет шаблона {}: {e}", path.display()))
}

fn unresolved(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'@' {
            i += 1;
            continue;
        }
        let Some(j) = text[i + 1..].find('@') else {
            i += 1;
            continue;
        };
        let token = &text[i + 1..i + 1 + j];
        if !token.is_empty()
            && token
                .chars()
                .all(|c| c.is_ascii_uppercase() || c == '_' || c.is_ascii_digit())
        {
            return Some(format!("@{token}@"));
        }
        i += 1;
    }
    None
}

fn render(src: &str, vars: &[(&str, &str)]) -> Result<String, String> {
    let mut out = src.to_string();
    for &(key, value) in vars {
        out = out.replace(&format!("@{key}@"), value);
    }
    if let Some(token) = unresolved(&out) {
        return Err(format!("неподставленный плейсхолдер {token}"));
    }
    Ok(out)
}

fn write_file(path: &Path, text: &str) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("не могу создать {}: {e}", parent.display()))?;
    }
    fs::write(path, text).map_err(|e| format!("не могу записать {}: {e}", path.display()))
}

/// Один датапак: метаданные, переопределения density_function и фиктивные
/// шумы. v0/smoke — пять полей; v1-dev добавляет pv/offset/factor/jaggedness
/// (К4а, часть 1, Д-106).
fn make_pack(
    dir: &Path,
    version: GenVersion,
    mode: Mode,
    label: &str,
    noise_prefix: &str,
    noise_dir: &str,
) -> Result<(), String> {
    let mcmeta = read_template("packs/pack.mcmeta.in")?;
    let density = read_template("packs/density_function.json.in")?;
    let noise = read_template("packs/noise.json.in")?;

    write_file(
        &dir.join("pack.mcmeta"),
        &render(
            &mcmeta,
            &[
                ("VERSION", version.as_str()),
                ("MODE", noise_dir),
                ("LABEL", label),
            ],
        )?,
    )?;
    let mut fields: Vec<&str> = FIELDS.to_vec();
    if version.is_water_relief_dev() {
        // Пак заменяет `overworld/offset` ЦЕЛИКОМ: в ванильном графе внутри
        // уже сидит −0,50375, поэтому наш шум должен быть y/128 − 1.
        // К4а/часть 1: factor/jaggedness тоже наши — иначе ванильный 3D-шум
        // сдвигает поверхность на десятки блоков (Д-106).
        fields.push("pv");
        fields.push("offset");
        fields.push("factor");
        // Д-117: jaggedness не наш — ваниль даёт зубцы только пикам.
    }
    for field in fields {
        // В ванили PV — именованная функция `ridges_folded`, на неё по имени
        // ссылаются offset/factor/jaggedness. Сам шум называется `pv`.
        // Пак заменяет ridges_folded, offset, factor и jaggedness.
        let df_name = if field == "pv" {
            "ridges_folded"
        } else {
            field
        };
        let noise_id = format!("{noise_prefix}/{field}");
        let df = render(&density, &[("NOISE", noise_id.as_str())])?;
        write_file(
            &dir.join(format!(
                "data/minecraft/worldgen/density_function/overworld/{df_name}.json"
            )),
            &df,
        )?;
        // Фиктивное определение шума обязано накрывать выдаваемые значения:
        // factor до 6,5 — амплитуда 8; остальным хватает 4.
        let amplitude = if field == "factor" { "8.0" } else { "4.0" };
        let noise_json = render(&noise, &[("AMPLITUDE", amplitude)])?;
        write_file(
            &dir.join(format!(
                "data/litospherity/worldgen/noise/{noise_dir}/{field}.json"
            )),
            &noise_json,
        )?;
    }
    if version.is_water_relief_dev() && mode == Mode::Scientific {
        write_tall_world(dir, version, mode)?;
    }
    println!("пак: {}", dir.display());
    Ok(())
}

/// К7 (Д-113): научный мир выше ванильного. Horizon берёт высоту уровня из
/// `dimension_type`, а полосу шума — из `noise_settings`; пак научного режима
/// несёт оба файла. Числа — из параметров ядра: верх мира `height.max_y`,
/// высота уровня на единицу больше и кратна 16.
fn write_tall_world(dir: &Path, version: GenVersion, mode: Mode) -> Result<(), String> {
    let params = Params::defaults(version, mode);
    let min_y = params.height.min_y as i32;
    let raw = params.height.max_y as i32 + 1 - min_y;
    let height = (raw + 15) / 16 * 16;
    let min_y_text = min_y.to_string();
    let height_text = height.to_string();
    let logical_text = height.min(384).to_string();
    let sea_text = (SEA_LEVEL as i32).to_string();
    let dimension = read_template("packs/dimension_type.json.in")?;
    write_file(
        &dir.join("data/minecraft/dimension_type/overworld.json"),
        &render(
            &dimension,
            &[
                ("MIN_Y", min_y_text.as_str()),
                ("HEIGHT", height_text.as_str()),
                ("LOGICAL", logical_text.as_str()),
            ],
        )?,
    )?;
    let settings = read_template("packs/noise_settings.json.in")?;
    write_file(
        &dir.join("data/minecraft/worldgen/noise_settings/overworld.json"),
        &render(
            &settings,
            &[
                ("MIN_Y", min_y_text.as_str()),
                ("HEIGHT", height_text.as_str()),
                ("SEA_LEVEL", sea_text.as_str()),
            ],
        )?,
    )?;
    Ok(())
}

/// Удаляет ТОЛЬКО паки, которыми владеет xtask: после смены состава полей
/// старые `factor.json`/`jaggedness.json` не должны попасть в `.hnmod`.
fn reset_dir(path: &Path) -> Result<(), String> {
    if path.exists() {
        fs::remove_dir_all(path)
            .map_err(|e| format!("не могу очистить {}: {e}", path.display()))?;
    }
    fs::create_dir_all(path).map_err(|e| format!("не могу создать {}: {e}", path.display()))
}

fn owned_packs(out: &Path) -> Vec<PathBuf> {
    let mut names = Vec::new();
    for version in PACK_VERSIONS {
        for mode in Mode::ALL {
            names.push(out.join(format!(
                "litospherity_{}_{}",
                version.as_str(),
                mode.as_str()
            )));
        }
    }
    names.push(out.join("litospherity_smoke"));
    names
}

fn cmd_pack(out: &Path) -> Result<(), String> {
    fs::create_dir_all(out).map_err(|e| format!("не могу создать {}: {e}", out.display()))?;
    for pack in owned_packs(out) {
        reset_dir(&pack)?;
    }
    for version in PACK_VERSIONS {
        for mode in Mode::ALL {
            let name = format!("litospherity_{}_{}", version.as_str(), mode.as_str());
            let noise_dir = format!("{}/{}", version.as_str(), mode.as_str());
            make_pack(
                &out.join(&name),
                version,
                mode,
                if version == GenVersion::V1Dev {
                    "Э3.5: рабочая версия, не релиз"
                } else {
                    "поля Litospherity"
                },
                &format!("litospherity:{noise_dir}"),
                noise_dir.as_str(),
            )?;
        }
    }
    // Smoke-пак DoD Э2: всюду суша с постоянной континентальностью.
    make_pack(
        &out.join("litospherity_smoke"),
        GEN_VERSION,
        Mode::Gameplay,
        "smoke-тест точки №1 (всюду суша)",
        "litospherity:smoke",
        "smoke",
    )?;
    Ok(())
}

fn copy_dir(src: &Path, dst: &Path) -> Result<usize, String> {
    fs::create_dir_all(dst).map_err(|e| format!("не могу создать {}: {e}", dst.display()))?;
    let mut count = 0;
    let entries = fs::read_dir(src).map_err(|e| format!("не читаю {}: {e}", src.display()))?;
    for entry in entries {
        let entry = entry.map_err(|e| e.to_string())?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if name == "target" || name == ".git" || name.ends_with(".rs.bk") {
            continue;
        }
        let from = entry.path();
        let to = dst.join(&name);
        if from.is_dir() {
            count += copy_dir(&from, &to)?;
        } else {
            fs::copy(&from, &to).map_err(|e| format!("копия {}: {e}", from.display()))?;
            count += 1;
        }
    }
    Ok(count)
}

fn cmd_bundle(out: &Path) -> Result<(), String> {
    fs::create_dir_all(out).map_err(|e| format!("не могу создать {}: {e}", out.display()))?;
    // Чистим только свои подпапки: в бандл не должны попасть удалённые из
    // ядра файлы или паки прошлого состава полей.
    reset_dir(&out.join("glue"))?;
    reset_dir(&out.join("crates/litho-core"))?;
    reset_dir(&out.join("packs"))?;
    let manifest = read_template("horizon-mixin.toml.in")?;
    write_file(
        &out.join("horizon-mixin.toml"),
        &render(
            &manifest,
            &[("VERSION", MOD_VERSION), ("HORIZON_REV", HORIZON_REV)],
        )?,
    )?;
    for (src, dst) in [
        ("glue/noise_hook.rs.in", "glue/noise_hook.rs"),
        ("glue/aquifer_hook.rs.in", "glue/aquifer_hook.rs"),
        (
            "glue/aquifer_reset_hook.rs.in",
            "glue/aquifer_reset_hook.rs",
        ),
        ("glue/is_lava_hook.rs.in", "glue/is_lava_hook.rs"),
        ("glue/packs_seed_hook.rs.in", "glue/packs_seed_hook.rs"),
        ("glue/litospherity_glue.rs.in", "glue/litospherity_glue.rs"),
    ] {
        let text = read_template(src)?;
        if let Some(token) = unresolved(&text) {
            return Err(format!("{src}: неподставленный плейсхолдер {token}"));
        }
        write_file(&out.join(dst), &text)?;
    }
    let n = copy_dir(
        &repo_dir().join("crates/litho-core"),
        &out.join("crates/litho-core"),
    )?;
    cmd_pack(&out.join("packs"))?;
    write_file(
        &out.join("README.txt"),
        "Бандл собран xtask; план проверен horizon-mixins в CI, но НЕ собран лаунчером.\n\
         Команда на Windows: horizon-launcher native-build <эта папка> --instance <имя> --trust-native-code\n\
         Все паки (v0, v1-dev обоих режимов и smoke) уже внутри мода: при создании\n\
         мира они видны в Data Packs, отдельные zip-файлы не нужны (К6, Д-112).\n\
         Smoke: включите только litospherity_smoke, мир должен быть всюду сушей.\n\
         Тест №2: включите только litospherity_v1-dev_gameplay, запишите сид и номер сборки.\n\
         Актуальное состояние: docs/PLAN.md в репозитории.\n",
    )?;
    println!("бандл: {} (исходников ядра: {n})", out.display());
    Ok(())
}

fn check_no_placeholders(dir: &Path) -> Result<usize, String> {
    let mut count = 0;
    let entries = fs::read_dir(dir).map_err(|e| format!("не читаю {}: {e}", dir.display()))?;
    for entry in entries {
        let entry = entry.map_err(|e| e.to_string())?;
        let path = entry.path();
        if path.is_dir() {
            count += check_no_placeholders(&path)?;
            continue;
        }
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        if !(name.ends_with(".json")
            || name.ends_with(".toml")
            || name.ends_with(".rs")
            || name.ends_with(".mcmeta"))
        {
            continue;
        }
        let text =
            fs::read_to_string(&path).map_err(|e| format!("не читаю {}: {e}", path.display()))?;
        if let Some(token) = unresolved(&text) {
            return Err(format!("{}: остался {token}", path.display()));
        }
        if name.ends_with(".json") || name.ends_with(".mcmeta") {
            let trimmed = text.trim();
            if !trimmed.starts_with('{') || !trimmed.ends_with('}') {
                return Err(format!("{}: не похоже на JSON", path.display()));
            }
        }
        count += 1;
    }
    Ok(count)
}

fn cmd_bundle_check(out: &Path) -> Result<(), String> {
    let manifest = out.join("horizon-mixin.toml");
    let text =
        fs::read_to_string(&manifest).map_err(|e| format!("нет {}: {e}", manifest.display()))?;
    if !text.contains("dependent = \"horizon-core\"") {
        return Err("манифест не подключает litho-core к horizon-core".into());
    }
    for rel in [
        "glue/noise_hook.rs",
        "glue/aquifer_hook.rs",
        "glue/aquifer_reset_hook.rs",
        "glue/is_lava_hook.rs",
        "glue/litospherity_glue.rs",
        "crates/litho-core/Cargo.toml",
        "crates/litho-core/src/lib.rs",
    ] {
        if !out.join(rel).is_file() {
            return Err(format!("в бандле нет {rel}"));
        }
    }
    for version in PACK_VERSIONS {
        for mode in Mode::ALL {
            let pack = out.join(format!(
                "packs/litospherity_{}_{}",
                version.as_str(),
                mode.as_str()
            ));
            for field in FIELDS {
                let f = pack.join(format!(
                    "data/minecraft/worldgen/density_function/overworld/{field}.json"
                ));
                if !f.is_file() {
                    return Err(format!("в паке {} нет {field}", pack.display()));
                }
            }
            let df_path = |df_name: &str| {
                pack.join(format!(
                    "data/minecraft/worldgen/density_function/overworld/{df_name}.json"
                ))
            };
            let noise_path = |field: &str| {
                pack.join(format!(
                    "data/litospherity/worldgen/noise/{}/{}/{field}.json",
                    version.as_str(),
                    mode.as_str()
                ))
            };
            if version.is_water_relief_dev() {
                for field in I2_FIELDS {
                    let df_name = if field == "pv" {
                        "ridges_folded"
                    } else {
                        field
                    };
                    if !df_path(df_name).is_file() || !noise_path(field).is_file() {
                        return Err(format!("в паке {} нет I2-поля {field}", pack.display()));
                    }
                }
                for field in VANILLA_FIELDS {
                    if df_path(field).exists() || noise_path(field).exists() {
                        return Err(format!(
                            "v1-dev пак {} не должен менять {field} (Д-117)",
                            pack.display()
                        ));
                    }
                }
            } else {
                for field in I2_FIELDS.iter().chain(VANILLA_FIELDS.iter()).copied() {
                    let df_name = if field == "pv" {
                        "ridges_folded"
                    } else {
                        field
                    };
                    if df_path(df_name).exists() || noise_path(field).exists() {
                        return Err(format!(
                            "v0 пак {} не должен менять {field}",
                            pack.display()
                        ));
                    }
                }
            }
        }
    }
    let smoke = out.join("packs/litospherity_smoke/pack.mcmeta");
    if !smoke.is_file() {
        return Err("нет smoke-пака (DoD Э2)".into());
    }
    let n = check_no_placeholders(out)?;
    println!("Э2: бандл проверен, файлов {n}, плейсхолдеров нет");
    println!("Э2: сборка лаунчером на Windows НЕ подтверждена (T70/T72)");
    Ok(())
}

// ---------------------------------------------------------- Horizon .hmod (Г2–Г3)

fn hmod_dir() -> PathBuf {
    repo_dir().join("hmod")
}

fn copy_litho_core_for_hmod(dst: &Path) -> Result<usize, String> {
    reset_dir(dst)?;
    let src_root = repo_dir().join("crates/litho-core");
    fs::copy(src_root.join("Cargo.toml"), dst.join("Cargo.toml"))
        .map_err(|e| format!("копия Cargo.toml: {e}"))?;
    let count = copy_dir(&src_root.join("src"), &dst.join("src"))?;
    Ok(count + 1)
}

fn collect_tree_bytes(base: &Path, rel: &Path, out: &mut BTreeMap<String, Vec<u8>>) -> Result<(), String> {
    let full = base.join(rel);
    let entries = fs::read_dir(&full).map_err(|e| format!("не читаю {}: {e}", full.display()))?;
    for entry in entries {
        let entry = entry.map_err(|e| e.to_string())?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if name == "target" || name == ".git" || name.ends_with(".rs.bk") {
            continue;
        }
        let child_rel = rel.join(&name);
        let child_full = entry.path();
        if child_full.is_dir() {
            collect_tree_bytes(base, &child_rel, out)?;
        } else {
            let key = child_rel.to_string_lossy().replace('\\', "/");
            let bytes = fs::read(&child_full)
                .map_err(|e| format!("не читаю {}: {e}", child_full.display()))?;
            out.insert(key, bytes);
        }
    }
    Ok(())
}

fn collect_core_snapshot(base: &Path) -> Result<BTreeMap<String, Vec<u8>>, String> {
    let mut map = BTreeMap::new();
    let cargo = base.join("Cargo.toml");
    map.insert(
        "Cargo.toml".to_string(),
        fs::read(&cargo).map_err(|e| format!("не читаю {}: {e}", cargo.display()))?,
    );
    collect_tree_bytes(base, Path::new("src"), &mut map)?;
    Ok(map)
}

fn fnv1a_tree_hash(files: &BTreeMap<String, Vec<u8>>) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for (name, bytes) in files {
        for &b in name.as_bytes() {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x100000001b3);
        }
        h ^= 0xff;
        h = h.wrapping_mul(0x100000001b3);
        for &b in bytes {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x100000001b3);
        }
        h ^= 0xfe;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

fn check_hmod_src_extensions(dir: &Path) -> Result<(), String> {
    let entries = fs::read_dir(dir).map_err(|e| format!("не читаю {}: {e}", dir.display()))?;
    for entry in entries {
        let entry = entry.map_err(|e| e.to_string())?;
        let path = entry.path();
        if path.is_dir() {
            check_hmod_src_extensions(&path)?;
        } else {
            let name = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            if !(name.ends_with(".rs") || name.ends_with(".toml")) {
                return Err(format!(
                    "недопустимый файл в hmod/src/ (horizon-mod-package допускает только .rs и .toml): {}",
                    path.display()
                ));
            }
        }
    }
    Ok(())
}

fn find_arg(args: &[String], flag: &str) -> Result<Option<String>, String> {
    if let Some(pair) = args.windows(2).find(|pair| pair[0] == flag) {
        return Ok(Some(pair[1].clone()));
    }
    if args.last().map(String::as_str) == Some(flag) {
        return Err(format!("{flag} требует значение"));
    }
    Ok(None)
}

fn run_hmod_resources(
    server_jar: &Path,
    out: &Path,
    version: GenVersion,
    no_water: bool,
) -> Result<(), String> {
    let script = repo_dir().join("tools/hmod_resources.py");
    let python = if cfg!(windows) { "python" } else { "python3" };
    let mut command = Command::new(python);
    command
        .arg(&script)
        .arg(server_jar)
        .arg(out)
        .arg("--version")
        .arg(version.as_str());
    if no_water {
        // Пауза водного обновления: чистый ванильный 3D-рельеф (без
        // calm-обёрток и water_cave_buffer) и без воды/флоры в data/.
        command.arg("--no-water");
    }
    let status = command
        .status()
        .map_err(|e| format!("не удалось запустить {python} {}: {e}", script.display()))?;
    if !status.success() {
        return Err(format!(
            "tools/hmod_resources.py завершился с кодом {status}"
        ));
    }
    Ok(())
}

/// Водное обновление на паузе (`WATER_UPDATE_PAUSED` в `hmod/src/lib.rs`):
/// тогда data/ генерируется без `water.json`/`water_flora.json` и
/// `hmod-check --require-data` не должен их требовать.
fn hmod_water_update_paused(dir: &Path) -> bool {
    let Ok(text) = fs::read_to_string(dir.join("src/lib.rs")) else {
        return false;
    };
    text.contains("WATER_UPDATE_PAUSED: bool = true")
}

fn cmd_hmod(args: &[String]) -> Result<(), String> {
    let out = match find_arg(args, "--out")? {
        Some(path) => PathBuf::from(path),
        None => hmod_dir(),
    };
    let version = match find_arg(args, "--version")? {
        Some(v) => GenVersion::parse(&v).ok_or_else(|| format!("неизвестная версия {v}"))?,
        None => GenVersion::V1DevW,
    };
    let no_water = args.iter().any(|a| a == "--no-water");
    let core_dst = out.join("src/litho_core");
    let copied = copy_litho_core_for_hmod(&core_dst)?;
    let snapshot = collect_core_snapshot(&core_dst)?;
    let core_hash = fnv1a_tree_hash(&snapshot);

    if let Some(jar) = find_arg(args, "--server-jar")? {
        run_hmod_resources(Path::new(&jar), &out, version, no_water)?;
    }

    cmd_hmod_check_dir(&out, false)?;
    println!(
        "hmod подготовлен: {} (litho-core: {} файлов, fnv1a={core_hash:016x}, version={})",
        out.display(),
        copied,
        version.as_str()
    );
    Ok(())
}

fn cmd_hmod_check_dir(dir: &Path, require_data: bool) -> Result<(), String> {
    for rel in ["horizon-mod.toml", "Cargo.toml", "src/lib.rs"] {
        if !dir.join(rel).is_file() {
            return Err(format!("в {} нет {rel}", dir.display()));
        }
    }
    let expected = collect_core_snapshot(&repo_dir().join("crates/litho-core"))?;
    let actual = collect_core_snapshot(&dir.join("src/litho_core"))?;
    if expected != actual {
        return Err("hmod/src/litho_core не совпадает побайтово с crates/litho-core".into());
    }
    check_hmod_src_extensions(&dir.join("src"))?;

    // Правило раздела 1 (ГА-3): ни одного переопределения minecraft:overworld/*
    let forbidden_mc_df = dir.join("data/minecraft/worldgen/density_function");
    if forbidden_mc_df.exists() {
        return Err(format!(
            "запрещённое переопределение ванильных функций плотности: {}",
            forbidden_mc_df.display()
        ));
    }

    let data_dir = dir.join("data");
    if require_data || data_dir.exists() {
        for rel in [
            "data/litospherity/worldgen/world_preset/gameplay.json",
            "data/litospherity/worldgen/world_preset/scientific.json",
            "data/litospherity/worldgen/noise_settings/gameplay.json",
            "data/litospherity/worldgen/noise_settings/scientific.json",
            "data/litospherity/dimension_type/scientific.json",
            "data/minecraft/tags/worldgen/world_preset/normal.json",
            "assets/litospherity/lang/en_us.json",
            "assets/litospherity/lang/ru_ru.json",
        ] {
            if !dir.join(rel).is_file() {
                return Err(format!("в {} нет обязательного ресурса {rel}", dir.display()));
            }
        }
        // Вода (`litospherity:water`, I-3 `#21364`) входит в обычную сборку
        // .hmod; строгий ресурсный режим требует её файлы данных. На паузе
        // водного обновления (`WATER_UPDATE_PAUSED` в `hmod/src/lib.rs`,
        // ресурсная генерация с `--no-water`) вода в data/ отсутствует
        // по замыслу — не падаем.
        if require_data && !hmod_water_update_paused(dir) {
            for rel in [
                "data/litospherity/worldgen/feature/water.json",
                "data/litospherity/worldgen/placed_feature/water.json",
            ] {
                if !dir.join(rel).is_file() {
                    return Err(format!("в {} нет обязательного ресурса {rel}", dir.display()));
                }
            }
        }
    }
    Ok(())
}

fn cmd_hmod_check(args: &[String]) -> Result<(), String> {
    let dir = match find_arg(args, "--out")? {
        Some(path) => PathBuf::from(path),
        None => hmod_dir(),
    };
    let require_data = args.iter().any(|a| a == "--require-data");
    cmd_hmod_check_dir(&dir, require_data)?;
    let hash = fnv1a_tree_hash(&collect_core_snapshot(&dir.join("src/litho_core"))?);
    println!("hmod-check OK: {} (litho-core fnv1a={hash:016x})", dir.display());
    Ok(())
}

fn out_arg(args: &[String]) -> Result<PathBuf, String> {
    for pair in args.windows(2) {
        if pair[0] == "--out" {
            return Ok(PathBuf::from(pair[1].as_str()));
        }
    }
    if args.last().map(String::as_str) == Some("--out") {
        return Err("--out требует путь".into());
    }
    Ok(repo_dir().join("out/bundle"))
}

fn version_arg(args: &[String]) -> Result<GenVersion, String> {
    match args.windows(2).find(|pair| pair[0] == "--version") {
        Some(pair) => {
            GenVersion::parse(&pair[1]).ok_or_else(|| format!("неизвестная версия {}", pair[1]))
        }
        None => Ok(GEN_VERSION),
    }
}

fn usage() -> &'static str {
    "xtask — задачи разработки\n\n\
     params-doc [--version V]      таблица параметров (v0 по умолчанию)\n\
     params-hash [--version V]     хэши параметров для scientific и gameplay\n\
     pack  [--out ПАПКА]           v0 + v1-dev: 2 режима каждый, и smoke\n\
     bundle [--out ПАПКА]          бандл нативного мода из шаблонов mod/\n\
     bundle-check [--out ПАПКА]    жёсткая проверка бандла (используется в CI)\n\
     hmod [--out ПАПКА] [--server-jar JAR] [--version V] [--no-water]\n\
                                   копия litho-core в hmod/src/litho_core и data/ из server.jar\n\
                                   (--no-water: пауза водного обновления, чистый ванильный 3D-рельеф)\n\
     hmod-check [--out ПАПКА] [--require-data]\n\
                                   проверка копии litho-core, расширений src/ и изоляции data/\n\
     help                          эта справка\n"
}

fn main() -> Result<(), String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("params-doc") => cmd_params_doc(version_arg(&args[1..])?),
        Some("params-hash") => cmd_params_hash(version_arg(&args[1..])?),
        Some("pack") => cmd_pack(&out_arg(&args[1..])?)?,
        Some("bundle") => cmd_bundle(&out_arg(&args[1..])?)?,
        Some("bundle-check") => cmd_bundle_check(&out_arg(&args[1..])?)?,
        Some("hmod") => cmd_hmod(&args[1..])?,
        Some("hmod-check") => cmd_hmod_check(&args[1..])?,
        Some("help") | Some("--help") | Some("-h") | None => print!("{text}", text = usage()),
        Some(other) => return Err(format!("неизвестная команда '{other}'")),
    }
    Ok(())
}
