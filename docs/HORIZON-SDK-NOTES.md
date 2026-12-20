# Horizon SDK Spike Notes (Г1)

Проверено `2026-12-19` по последнему опубликованному SDK **`sdk-7ec3f5b46c2cd06bff377e8080bffef3e7edff19`** (`Nightly 2026-12-13 · 7ec3f5b`, `game = "26.3"`, `content_api = "0.2"`, `mixins = "e59da9094f0c2fdda6c627fe9eff22dec6a906f0"`, `rust = "1.99.1"`), а также по исходникам `horizon-rust/horizon@7ec3f5b46c2cd06bff377e8080bffef3e7edff19`. В `sdk.json` присутствует `handle:Registrar::register_feature_type` (`surface.source = "breaking"`, но на стороне мода изменений не потребовалось).

## Сводка по пунктам Г1

| Пункт Г1 | Ответ | Детали и обход |
|---|---|---|
| 1. Миксины на `SeededContext::noise` и цели лавы (`compile_aquifer`, `AquiferSamplers::new`, `is_lava`, `GlobalFluidPicker::compute`) | **Отклоняются** (`E_MIXIN_NOT_REPLACEABLE`) | В `build-data.tar.xz` → `functions.json` (13 897 замещаемых функций) **0** функций из `horizon_core` и **0** из `horizon_world` (только `horizon_client` и `horizon_mod_render`). Обход: использовать Mod API `I-1` (`register_density_function_type`, влит в `#18350`, есть в SDK `7ec3f5b46c`) для всех полей и `aquifers.lava`; `I-3` (`register_feature_type`, `#21364`) — для воды `v1-dev-w`, **опубликован в SDK `sdk-7ec3f5b46c` (Nightly 2026-12-13)** и включён в обычную сборку; `I-4` (`#19038` + API/`#[replaceable]` для `FluidPicker`) для воды > 64 в LOD и глубинной лавы Д-098. |
| 2. `world_preset` из `data/` мода в «Типе мира» и на выделенном сервере (`level-type`) | **Клиент: да / Сервер (`f1bb66f`): нет** (на `7ec3f5b46c` не перепроверено) | На клиенте `Title::set_preset_data_source` + `WorldOptions::refresh_presets` (`crates/horizon-client/src/title/preset_editors.rs`) читают `data/<ns>/worldgen/world_preset/*.json` и тег `data/minecraft/tags/worldgen/world_preset/normal.json` из включённых модов. На выделенном сервере `Game::write_world_gen` (`crates/horizon-client/src/game/interface/dedicated/mod.rs`) на `f1bb66f` разбирает `level-type` только через `WorldPreset::of_id` (5 ванильных пресетов) и при `litospherity:*` откатывается на `minecraft:normal` (исходников `horizon-client` в `sdk-7ec3f5b46c` нет, поведение не перепроверено). **Обход для headless-сервера:** `write_world_gen` запускается только для нового мира без `world/data/world_gen_settings.dat` — достаточно заранее положить `world_gen_settings.dat` с `dimensions["minecraft:overworld"].generator.settings = "litospherity:<mode>"` (и `type = "litospherity:scientific"` для научного режима). |
| 3. Применяется ли `data/` мода к уже созданным ванильным мирам | **Да** | `data/` включённых модов монтируется слоем `mods` во всех мирах (ниже пользовательских датапаков). Правило раздела 1 **обязательно**: не кладём ни одного файла в `data/minecraft/worldgen/density_function/overworld/*`. В 26.3 граф `overworld/` чистый: 15 затронутых узлов (`continents`, `erosion`, `ridges`, `ridges_folded`, `temperature`, `vegetation`, `offset`, `factor`, `base_3d_noise`, `depth`, `jaggedness`, `preliminary_surface_level`, `chunk_surface_level`, `sloped_cheese`, `final_density`) целиком выносятся в `data/litospherity/worldgen/density_function/<mode>/*`, а `caves/*` и `ore_vein/*` ссылаются на ваниль. |
| 4. Path-крейт `litho-core` внутри папки мода и `libm 0.2.16` из `Cargo.lock` | **Да (внутри `src/`), `libm` не нужен** | Валидатор `.hmod` (`crates/horizon-mod-package/src/manifest.rs`) допускает из исходников только `Cargo.toml`, `Cargo.lock`, `build.rs`, `src/**/*.rs`, `src/**/*.toml` и корневые `README*`/`LICENSE*`. Папка `crates/litho-core/` в корне `.hmod` отклоняется (`unsupported package path`), но размещение path-крейта в **`src/litho_core/`** (`litho-core = { path = "src/litho_core" }`) полностью валидно: проверено живым спайком `litho-spike` (`horizon-launcher native-lock` → `exit 0`, `cargo check` против `api-source.tar.xz` → `exit 0`). У `litho-core` **0 внешних зависимостей** (детерминированные `dexp`/`dln`/`dpow` реализованы в `math.rs` без `libm`), поэтому registry-зависимости из crates.io и `Cargo.lock` для `.hmod` не требуются. |
| 5. `horizon-launcher native-build --server-output` и headless-сервер на Linux-раннере | **Да (при наличии 26.3 ресурсов)** | В `sdk-7ec3f5b46c` опубликованы все Linux server-срезы (`api`/`runtime`/`engine-x86_64-unknown-linux-gnu-server.tar.xz`), а в релизе `launcher@0.2.109` — готовый `horizon-launcher-linux-x86_64.tar.gz`. SDK уже с `I-3` (`#21364`), так что условие для `headless`-джобы Г5 выполнено (для headless-генерации `litospherity:*` по-прежнему нужен обход `world_gen_settings.dat`, п. 2; сама джоба в `.github/workflows/hmod.yml` пока не добавлена). |

## Контракты API `sdk-7ec3f5b46c`, важные для реализации (Г2–Г4)

1. **`DensityFunctionType` и `DensityFunction`** (`crates/horizon-mod-vocab/src/world/density_function.rs`, PR `#18350`):
   - Регистрация в `Hooks::register(&self, registrar: &mut dyn Registrar, _: &RegistrationContext)`:
     `registrar.register_density_function_type("field", ...)` и `registrar.register_density_function_type("lava_aquifer", ...)`.
   - `decode(&self, json: &str) -> Result<Arc<dyn DensityFunction>, String>` получает весь JSON-объект узла — значит, `mode` (`gameplay`/`scientific`) и `version` (`v1-dev-w`) задаются прямо в JSON узла (`{"type": "litospherity:field", "field": "continents", "mode": "gameplay", "version": "v1-dev-w"}`), без угадывания режима по высоте мира.
   - `varies_with_y(&self) -> bool`: `false` для всех колоночных полей (`litospherity:field`), `true` для `litospherity:lava_aquifer` (зависит от ячейки `y`).
   - **Строгий контракт `range()`:** возврат `NaN` или значения за пределами `range()` в `sample`/`fill` вызывает панику воркера (значение не клэмпится движком). Для `Offset` в научном режиме (высота до `y = 447`) значение доходит до `~2.5`, поэтому старый диапазон `[-2.0, 2.0]` из `.hnmod` опасен; используем безопасные конечные диапазоны с запасом (`Offset: [-4.0, 4.0]`, `Factor: [0.0, 16.0]`, `Jaggedness: [0.0, 2.0]`, `Calm/Lava: [0.0, 1.0]`, `C/E/W/T/H/PV: [-2.0, 2.0]`, `LavaAquifer: [-1.0, 1.0]`) и клэмпинг в эти же рамки на границе `f64 -> f32` после проверки на `is_finite()`.
   - Буфер `fill(origin, step, count, seed, out)` имеет порядок **Y самый быстрый, затем X, затем Z** (`for z { for x { for y { ... } } }`), предварительно заполнен `NaN`, и обязан перезаписать каждый элемент.
2. **Команды** (`register_commands` + `run_mod_command`):
   - В `Hooks::register_commands(&self, _host, event)` добавляем `Command::new("litospherity")`.
   - В `Hooks::run_mod_command(&self, host, event) -> Flow` при `event.command.literals == ["litospherity"]` отвечаем через `let _ = host.commands().feedback(Text::literal(...));` и возвращаем `Flow::Cancel`.
3. **Зависимость от SDK в `Cargo.toml`:**
   - `horizon-mod-api = { path = ".horizon/sdk/api/crates/horizon-mod-api" }` (как в шаблоне `cargo horizon-mod new --template native`), `build = false` в `[package]`. Папка `hmod/.horizon/` в `.gitignore` и не попадает в `.hmod`.

## Проверка против опубликованного SDK с I-3 (2026-12-19)

Пин переключён на `sdk-7ec3f5b46c2cd06bff377e8080bffef3e7edff19` (Nightly 2026-12-13): в `sdk.json`
появился `handle:Registrar::register_feature_type` (I-3 `#21364`), `surface.source = "breaking"`, но
API, которое использует мод, осталось совместимым — правок в `hmod/src/water.rs` и `density.rs` не
потребовалось. В релизе также добавлен ассет `calls.json` (`kind: "calls"`): старый локальный
`cargo-horizon-mod` его не знает (`unknown asset kind "calls"`); проверка/сборка выполнялись с
временным удалением этой записи из локального `sdk.json` (или обновлённым `cargo-horizon-mod`).

Cargo-фича `dev-water` снята (`hmod/Cargo.toml`, `hmod/src/lib.rs`): `litospherity:water`
регистрируется в обычной сборке, а `tools/hmod_resources.py` по умолчанию пишет
`data/litospherity/worldgen/feature/water.json` и `worldgen/placed_feature/water.json`. Проверено на
новом SDK: `cargo fmt -- --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test --release`
(10/10, включая 5000-точечный побитный паритет и тесты воды), `cargo horizon-mod check/build`.
Dev-крейт против `main` и `--features dev-water` больше не нужны.
