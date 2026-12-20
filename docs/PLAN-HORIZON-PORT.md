# Litospherity: перенос мода и воды на новый Horizon (.hmod)

**Статус: основной действующий план интеграции (обновлено 2026-12-19, Д-146–Д-147).**
**Прогресс на 2026-12-19:** Г1 готов (`HORIZON-SDK-NOTES.md`); Г2–Г5 готовы и проверены на
опубликованном SDK `sdk-7ec3f5b46c2cd06bff377e8080bffef3e7edff19` (Nightly 2026-12-13, Rust 1.99.1):
`fmt`/`clippy -D warnings`/`cargo test` (10/10, включая 5000-точечный побитный паритет обоих режимов и
тесты воды) проходят, `cargo horizon-mod check/build` и упаковка `.hmod` проходят. Г5 включён в обычную
сборку: Cargo-фича `dev-water` снята, `tools/hmod_resources.py` по умолчанию генерирует
`data/litospherity/worldgen/feature/water.json` и `placed_feature/water.json`, а `litospherity:water`
регистрируется всегда (I-3 `#21364` есть в SDK). Г7 CI написан (`.github/workflows/hmod.yml`).
Осталось: ручной in-game прогон ГА-1 (вода только в ближних чанках по Д-147) и Г6 (LOD/лава,
I-4 `#19038`) ждёт `FluidPicker`. Автор отказался от дальнейшей разработки на Java / Fabric
(`Д-146`): Java-версия заморожена, а ядро `litho-core` (включая воду `v1-dev-w` из
[PLAN-WATER-UPDATE.md](PLAN-WATER-UPDATE.md)) переносится напрямую в новый Horizon `.hmod`.

> **Решение автора 2026-12-13 (Д-146, меняет Д-131).** На Java/Fabric больше ничего не делаем.
> Перенос мода на `.hmod` становится главным направлением. В `main` Horizon (`horizon-rust/horizon`)
> уже влиты `I-1` (`#18350`) и `I-3` (`#21364`), что закрывает рельеф, биомы и воду в чанках.
> 2026-12-19 мод переключён на опубликованный SDK `sdk-7ec3f5b46c` (Nightly 2026-12-13) с обоими API;
> локальный `developer-install` больше не нужен. Путь Б (`ChunkGenerator`) не нужен.

Рамки:
- Ядро `litho-core` одно, целевая версия генератора для `.hmod` — **`v1-dev-w`** (водное обновление:
  ВО0–ВО3, ВО4, ВО5, ВО7 уже в `litho-core`). Код `.hmod` только вызывает ядро.
- Цель по SDK — опубликованный `sdk-7ec3f5b46c` (Nightly 2026-12-13), включающий коммиты после
  `2026-12-10`; шаг достигнут, на нём закреплены `hmod/*` (факты раздела 1 при старте Г1 сверяются с
  актуальным SDK; в `main` Horizon идёт активный порт 26.4 — см. риски).
- Старая линия (пин `66f3981`, `.hnmod`, миры `v1-dev`) не трогается, пока автор её не закроет.
  Миры старого мода на новый Horizon не переносятся (новый мод = новые миры, раздел 7).
- Папка `fabric/` и `crates/litho-ffi` заморожены и не развиваются (Д-146); `crates/litho-core`
  продолжает проверяться в CI через `litho-sandbox` и тесты ядра.
- Свои блоки не добавляем. Пещеры не трогаем, кроме затычек под водой.

## 1. Что изменилось в Horizon (проверено по SDK 0b14f8a)

Источники: `docs/modding` на теге, SDK-релиз `sdk-0b14f8acfd97fa2c750e42795249dcc981178ca4`
(`sdk.json`, `build-data.tar.xz` → `functions.json`, `api-source.tar.xz`), исходники на теге.

**Пакет.** Один `.hmod` (zip): `horizon-mod.toml`, `Cargo.toml` + `Cargo.lock`, `src/`, `data/`, `assets/`.
Нативный мод собирает лаунчер на машине игрока против готового SDK, игра не пересобирается. `.hnmod`,
`horizon-native.json`, свой `horizon-mixin.toml` больше не принимаются. Крейт мода зависит только от
`horizon-mod-api` (не от `horizon-core`), свой `build.rs` запрещён, path-крейты разрешены только внутри
папки мода, крейты crates.io — с `Cargo.lock` (точная версия и SHA-256).

**Главное: наши точки в генерации больше не перехватываются миксином.** Миксин `[[native.mixin]]`
остался, но функцию ниже игрового крейта (`horizon_core`, `horizon_world`) он берёт, только если она
помечена `#[horizon_mod_api_macros::replaceable]` и есть в `functions.json` SDK. В `functions.json`
0b14f8a 13 440 замещаемых функций, **ни одной** в `horizon_core` и `horizon_world`. Значит:

| Наша точка (сейчас) | Где | На 0b14f8a |
|---|---|---|
| `SeededContext::noise` (поля C/E/W/T/H, offset, factor) | `horizon_core` | `E_MIXIN_NOT_REPLACEABLE` |
| `MaterialRuleLibrary::compile_aquifer` (лава у стыков, Д-098) | `horizon_world` | то же |
| `AquiferSamplers::new`, `is_lava` (Д-098) | `horizon_world` | то же |
| `GlobalFluidPicker::compute` (вода, horizon#16422 назвал `position`) | `horizon_world` | то же: #16422 влит, но без пометки им не воспользоваться |
| `Title::click`, `confirm_key_size` (паки в новый мир, К6) | `horizon_client` | функций нет; не нужно (ниже) |
| `native_mods`, `native_register_commands`, `native_perform_command` | `horizon_client` | заменены API: строка в «Моды» из манифеста, `register_commands` |

Второй барьер: даже если пометку дадут, наш шум реализует трейт `horizon_core::noise::Noise`, а крейт
мода от `horizon_core` зависеть не может; `[[native.module]]` разрешён только в `horizon_client`, который
ниже по графу не виден. Поэтому просить надо **API**, а не пометку (раздел 5, I-1).

**Что появилось и пригодится:**
- `world_preset` из датапаков читается (хук `register_preset_editors`; пресет попадает в «Тип мира»
  через тег `data/minecraft/tags/worldgen/world_preset/normal.json`). Выбор режима как на Fabric.
- `data/` мода — обычный пак, работает во всех мирах. Отсюда правило: **не переопределять**
  `minecraft:overworld/*`, только свои `litospherity:*` (свой `noise_settings` в своём пресете).
- Свои биомы `data/<ns>/worldgen/biome/*.json`, biome modifiers (фичи/спавны в ванильные биомы).
- `register_chunk_generator` (свой рельеф в `build_terrain` + выбранные ванильные стадии: поверхность,
  карверы, структуры, фичи) и `register_biome_source` (`noise_biome(quart, seed) -> u16`).
- Своих типов функций плотности, шумов, фич (`Feature`) и хука «после шумовой заливки» в API **нет**
  (поиск по `api-source`).

**Дальний LOD.** `lod_grid` (`horizon-world/src/worldgen/generator.rs:2318`) строит даль из
`final_density` роутера `noise_settings` и `aquifer.compute_substance` и не знает о мод-генераторе
(`mod_terrain`). Значит: рельеф, заданный через граф плотности, в дали виден; рельеф своего
`ChunkGenerator` — нет (даль покажет рельеф `noise_settings`). Вода в дали — только из fluid picker.

**horizon#16424 (актуально на 2026-12-13):** в `main` Horizon (`aquifer/noise_based.rs`) пробы
`[0, i32::MAX, 0]` / `[±i32::MAX…]` и `skip_above_y` всё ещё на месте. Открытый PR `horizon#19038`
чинит по-колонковый опрос и верхнюю границу воды в `lod_grid`, но пока **не влит**.

## 2. Выбор пути

**Путь А (основной и принятый): поля через граф плотности.** На Fabric этот подход уже доказал
совпадение с ядром (`litospherity:field`). На Horizon то же самое даёт `register_density_function_type`
(`#18350`, **I-1** — влит `2026-11-19`, есть в SDK `7ec3f5b46c`). Тогда:
- JSON `data/` генерируются `tools/fabric_resources.py` (переименуем/обобщим для `.hmod`);
- 3D-форма рельефа (ванильный `jaggedness`, Д-117), шумовые пещеры, высота структур — нативные;
- дальний LOD Horizon видит наш рельеф (плюс влит фикс ступенек `#21335` от `2026-12-11` и выбор
  центра спавна `#21925` от `2026-12-12`).

**Путь Б (резерв, Д-131): свой `ChunkGenerator` + `BiomeSource`** — **не требуется**, так как I-1 влит.
Также отпадает потребность в перенесении миров с Fabric (Java-линия заморожена Д-146).

**Форк Sunrise** не рассматриваем: тот же 26.3, но другой мод-API и меньшая аудитория.

## 3. Вода на Horizon: единая фича на `RAW_GENERATION`

В [PLAN-WATER-UPDATE.md](PLAN-WATER-UPDATE.md) (§8.2, Д-124) вся постановка воды выше моря
(`v1-dev-w`: вода, дно `bed_mat`, берега `shore_mat`, водопады, зачистка нависаний, затычки пещер и
герметизация) уже переведена в одну фичу на шаге `RAW_GENERATION`, без правки шумовой заливки.
Поэтому **отдельный хук после заливки шума (прежний I-2) не нужен**: достаточно **I-3**
(`register_feature_type`, влит в `main` Horizon `2026-12-10` в PR `#21364`).

| Что | Как на Horizon (`.hmod`) | Статус на 2026-12-19 |
|---|---|---|
| Уровень, дно, материалы по колонке | `Generator::water_column` / `water_batch2` прямо из `litho-core` | Готово в ядре (`v1-dev-w`) |
| Постановка воды, берегов и герметизация | `register_feature_type` (`litospherity:water` на `RAW_GENERATION`) — **I-3** | Влит (`#21364`), есть в SDK `7ec3f5b46c`; включён в обычную сборку (Г5) |
| Вода в дальнем LOD (выше 64) | `FluidPicker` по колонке + починка `#16424` (`#19038`) — **I-4** | `#19038` открыт, API для `FluidPicker` нет |
| Лава ниже −54 только у стыков (Д-098) | Тот же **I-4** (`GlobalFluidPicker::compute`) | Ждём API / `#[replaceable]` |
| Лава аквиферов (Д-097) | `aquifers.lava` → `litospherity:lava_aquifer` через **I-1** | Влит (`#18350`), есть в SDK `7ec3f5b46c` |

*Ограничения `#21364` сейчас:* `FeatureContext::dimension()` и `biome()` пока не бэкятся (отдают `None`),
`set_block` работает с флагами `NEIGHBORS | CLIENTS` (пост-обработка тиков жидкости не ставится). Для
различения `gameplay` / `scientific` в фиче достаточно передавать режим через конфиг фичи или
проверять `max_y()`.

Без **I-4** вода в ближних чанках будет полностью, а в дальнем LOD выше `y = 64` реки и озёра не
отобразятся. Решением **Д-147 (2026-12-19)** первая `.hmod`-версия выпускается именно в таком виде:
вода только в ближних чанках, дальний LOD — после I-4.

## 4. Шаги

Оценки грубые, в днях кодера.

### Г0. Предусловия (автор / мейнтейнеры Horizon)

- В `litho-core` зафиксирована целевая версия `v1-dev-w` (ВО0–ВО3, ВО4, ВО5, ВО7 уже в `main`; доработка
  ВО6/ВО8/ВО9 может идти параллельно с портом или после Г5). От ожидания Fabric шаг Г0 освобождён (Д-146).
- **Свежий Nightly/SDK с I-3 (`#21364`): выполнено.** Опубликован
  `sdk-7ec3f5b46c2cd06bff377e8080bffef3e7edff19` (Nightly 2026-12-13, `game = "26.3"`,
  `mixins = "e59da90"`, `rust = "1.99.1"`); в `sdk.json` есть
  `handle:Registrar::register_feature_type`. Пин `hmod_*` переключён 2026-12-19.

### Г1. Спайк SDK (кодер, ~1 день)

- Поставить `cargo-horizon-mod`, `cargo horizon-mod new litho-spike --template native --horizon <commit>`.
- Проверить и записать в `docs/HORIZON-SDK-NOTES.md`:
  - миксин на `horizon_core::density::graph::seeded::SeededContext::noise` действительно отклоняется
    (`E_MIXIN_NOT_REPLACEABLE`); то же для трёх целей лавы;
  - `world_preset` из `data/` мода появляется в «Типе мира»; есть ли он на выделенном сервере
    (`server.properties` / `level-type`);
  - применяется ли `data/` мода к уже созданным ванильным мирам (если да — правило раздела 1 обязательно);
  - собирается ли мод с path-крейтом `litho-core` внутри папки мода и `libm 0.2.16` из `Cargo.lock`;
  - работает ли на Linux-раннере `horizon-launcher native-build --server-output` и headless-сервер
    (нужен для CI Г7). Если нет — CI ограничивается `check`/`fits` и тестами ядра.
- **Готово, если** заметки есть и на каждый пункт ответ «да / нет / как обойти».

### Г2. Каркас `.hmod` (кодер, ~2 дня)

Новый каталог `hmod/` (старый `mod/` остаётся для пина 66f3981):

```text
hmod/
├── horizon-mod.toml   id = "litospherity", api = "0.2", [native] game/horizon/mixins из tools/horizon-revisions.json
├── Cargo.toml         [package] build = false; deps: horizon-mod-api (SDK), litho-core = { path = "crates/litho-core" }
├── Cargo.lock         libm 0.2.16 с SHA-256 (horizon-launcher native-lock hmod)
├── src/lib.rs         #[mod_api::horizon_mod] impl Hooks: register_commands (/litospherity), регистрации из I-1…I-4
└── data/              генерирует xtask (Г3), в git не лежит
```

- `crates/litho-core` в `hmod/` **не копируется руками**: `xtask hmod` кладёт копию при упаковке и
  пишет её хеш; CI сверяет хеш с `crates/litho-core` репозитория (как `check_horizon_pins.py`).
- `tools/horizon-revisions.json`: новые ключи `hmod_horizon`, `hmod_mixins`, `hmod_sdk` рядом со старыми.
- `/litospherity` через API `register_commands`: версия мода, версия генератора, хеш параметров.
- **Готово, если** `cargo horizon-mod check` в `hmod/` проходит, `.hmod` собирается, игра его грузит
  (строка в «Моды», `/litospherity` отвечает). Рельефа ещё нет.

### Г3. Ресурсы: пресеты и `noise_settings` (кодер, ~1 день)

- `tools/fabric_resources.py` (или выделенный общий генератор `data/` для `.hmod`) пишет дерево в
  `hmod/data/`.
- Содержимое: `worldgen/world_preset/litospherity/{gameplay,scientific}.json` +
  `tags/worldgen/world_preset/normal.json`; `worldgen/noise_settings/litospherity/*`; свои
  `worldgen/density_function/litospherity/<режим>/*` вместо переопределения `minecraft:overworld/*`;
  маска `calm` для `overworld/base_3d_noise` (или нативный эквивалент для своих `noise_settings` без порчи ванильных миров);
  свой `dimension_type` научного режима (высота 512, Д-113).
- Пресеты сразу на **`v1-dev-w`** (решение Д-146). Других типов мира нет.
- Файлы Mojang в git не кладутся: берутся из `server.jar` при упаковке (как было для Fabric).
- **Готово, если** оба пресета видны в «Типе мира» и мир создаётся.

### Г4. Поля и лава аквиферов через I-1 (кодер, ~3 дня)

- Зарегистрировать тип `litospherity:field` (параметр `field`: c/e/w/t/h/pv/offset/factor/calm/…) и
  `litospherity:lava_aquifer`. Реализация зовёт `Generator` ядра пакетом по колонке и кэширует по чанку,
  как `LithoNoise::add_to_volume` в `mod/glue/litospherity_glue.rs.in` сейчас. Вызов на каждый блок запрещён.
- Генераторы по `(сид, версия, режим)` — общий реестр (ленивая инициализация по сиду, т.к. сид в `#18350`
  приходит в `sample`/`fill`).
- **Готово, если:**
  - тест Rust: значения поля через путь мода совпадают с эталоном `litho-core` и `golden/` побитно на 5000 точках
    обоих режимов;
  - время чанка не хуже старого `.hnmod` на пине 66f3981 больше чем на 15 %.

### Г5. Вода в чанках через I-3 (кодер, ~3 дня) — ВЫПОЛНЕНО на SDK `7ec3f5b46c`

- Перенос логики воды `v1-dev-w` (аналог `LithoWaterFeature` из `fabric/`): один вызов `litho-core` на
  чанк (18×18 колонок) в фиче `litospherity:water` на шаге `RAW_GENERATION`: заливка, чистка нависаний,
  дно, берега, водопады, затычки пещер и герметизация. Отдельный I-2 не нужен.
- **Статус (2026-12-19).** Порт включён в обычную сборку: `hmod/src/water.rs` (18×18 колонок,
  `SEA_LEVEL=63`, дно, герметизация, пляж, водопады, режим — по `max_y()`; `WaterColumn::default()` =
  сухо), данные `feature/water.json` + `placed_feature/water.json` генерит `tools/hmod_resources.py`
  **по умолчанию**, biome modifier (`#minecraft:is_overworld`, `raw_generation`) объявляется в коде.
  Cargo-фича `dev-water` снята (`hmod/Cargo.toml`, `hmod/src/lib.rs`): `litospherity:water`
  регистрируется всегда, т.к. в SDK `7ec3f5b46c` есть `register_feature_type` (I-3 `#21364`).
  Проверено: `cargo fmt -- --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test --release`
  10/10 (вкл. 5000-точечный паритет и тесты воды), `cargo horizon-mod check/build` и
  `hmod-check --require-data`. Остался ручной in-game прогон ГА-1. Известные отклонения: модификатор
  действует на все миры (ванильные получат gameplay-режим, т.к. `dimension()` не бэкенд), статическая
  river-маска и postprocess-метки Fabric не перенесены; в дальнем LOD выше `y = 64` воды нет до I-4
  (принято Д-147).
- **Готово, если** в игре и на headless-сервере (если Г1 сказал «да») проходят пороги `PLAN-WATER-UPDATE`
  (протечки 0, сухие русла ≤ 1 %, заделки ≤ 1 на чанк, `calm_fit` ≥ 95 %), и уровни воды совпадают с `litho-core`.

### Г6. Вода и лава в дали через I-4 (кодер, ~2 дня, после влива I-4)

- Fluid picker по колонке: выше 63 — наш уровень из `water_column`, ниже −54 — лава только у стыков
  (Д-098), иначе ваниль. Один кэш на чанк, без вызова ядра на каждую пробу.
- **Готово, если** в LOD на 512 чанков видно горные озёра и реки выше 64 (проверка ГА-2), а пробы
  `i32::MAX` не ломают ничего (I-4 их убрал или наш picker отвечает на них ванилью).

### Г7. CI (кодер, ~2 дня, параллельно с Г2–Г6)

Новый workflow `.github/workflows/hmod.yml`:
1. `check-pins`: ключи `hmod_*` в `tools/horizon-revisions.json`; хеш копии `litho-core` в пакете =
   хеш `crates/litho-core`.
2. `sdk-check`: ставит `cargo-horizon-mod`, тянет SDK по пину (Linux-срез `api`, ~30 МБ), запускает
   `cargo horizon-mod check` в `hmod/`. Кэш SDK по коммиту.
3. `parity`: Rust тулчейна лаунчера; тест сравнивает поля и `water_column` пути `.hmod` с `litho-core`
   и `golden/` побитно.
4. `package`: собирает `.hmod`, артефакт `litospherity-hmod`.
5. `headless` (если Г1 сказал «да»): `horizon-launcher native-build --server-output`, сервер
   генерирует окна вокруг `water-points` обоих режимов, считает метрики Г5. Порог провала — как в `PLAN-WATER-UPDATE`.
6. `fits-next` (раз в сутки, не блокирует): `cargo horizon-mod fits --build <последний Nightly>` — ранний
   сигнал, что новая сборка Horizon ломает мод. Для мода с `[native]` команда отвечает «не применимо»;
   тогда job пробует собрать мод против нового SDK и пишет результат в отчёт.

Старые job'ы (`horizon-core-contract`, `horizon-mixins-contract`, `hnmod`) живут, пока жива старая линия.

### Г8. Проверки автора

- **ГА-1.** Новый мир каждого режима на свежем Nightly с `.hmod`: «Тип мира» → Litospherity, сид 42.
  Сравнить 3–5 точек из `water-points` с ожиданием `litho-sandbox`: рельеф, биом, вода.
- **ГА-2.** Полёт вдоль горной реки с LOD 512 (`docs/CHECKLIST-LOD-512.md`): видна ли вода в дали (после I-4), TPS.
- **ГА-3.** Ванильный мир с установленным модом остаётся ванильным.

## 5. Статус запросов и issue для Horizon (обновлено 2026-12-13)

- **I-1: `horizon#18281` → PR `#18350` (`register_density_function_type`) — ЗАКРЫТ / ВЛИТ `2026-11-19`, есть в SDK `f1bb66f` и `7ec3f5b46c`.**
  Дополнительно в `main` влиты: `#21335` (LOD не искажается на резких шагах), `#21925` (`add_preset_spawn_center` — выбор центра спавна пресетом). Follow-up батчинг `#18372` взят в работу `2026-12-12`.
- **I-2 (хук после шумовой заливки) — БОЛЬШЕ НЕ НУЖЕН:**
  Вода `v1-dev-w` полностью ставится на шаге `RAW_GENERATION` одной фичей (Д-124, `PLAN-WATER-UPDATE` §8.2), поэтому I-3 покрывает оба пункта. (При необходимости доработки готового чанка до освещения в `main` `2026-12-11` также влит `chunk_shaper_for` `#21334` с `#[replaceable]`.)
- **I-3: PR `#21364` (`register_feature_type`, закрыл `#21359`) — ВЛИТ В `main` `2026-12-10`, ОПУБЛИКОВАН в SDK `sdk-7ec3f5b46c` (Nightly 2026-12-13).**
  Отдельный issue отправлять не нужно. Мод переключён на этот SDK 2026-12-19, вода Г5 включена в обычную сборку. Следим за follow-up'ами `#21607`, `#21683`, `#21911`.
- **I-4 (`GlobalFluidPicker` + `horizon#16424`) — ОТКРЫТ:**
  Готовый PR `horizon#19038` (по-колонковый опрос в `fill_noise` и учёт в `lod_grid`) открыт с 20.11 и ждёт влива. Своего Mod API / `#[replaceable]` на `GlobalFluidPicker::compute` пока нет — после влива `#19038` просить или API для `FluidPicker`, или пометку `#[replaceable]` на `<GlobalFluidPicker as FluidPicker>::compute`.

## 6. Риски

- **Переход Horizon на Minecraft 26.4 (`#21345` / `#21842`).** На `main` активно готовится поддержка 26.4.
  При смене версии до старта `.hmod` нужно перепроверить формат worldgen JSON и ассеты в Г1.
- **Задержка публикации нового Nightly/SDK (снято).** SDK с `#21364` опубликован
  (`sdk-7ec3f5b46c`, Nightly 2026-12-13), пин переключён 2026-12-19; `developer-install` больше не нужен.
- **API работают «не так»** (без батчинга или расходятся с `lod_grid`). Замер Г4 (≤ +15 %) и ГА-2 это
  ловят; отслеживать `#18372`.
- **Мод с `[native]` привязан к одной сборке.** Каждый новый Nightly требует пересборки и проверки
  (`cargo horizon-mod update`). Job `fits-next` даёт ранний сигнал; выпускать мод под конкретный Nightly.
- **Компилятор лаунчера против нашего stable.** Ядро считает через `libm`, поэтому должно совпадать;
  `parity` в CI гоняется на версии компилятора лаунчера.
- **`data/` мода во всех мирах.** Переопределение `minecraft:*` испортит ванильные миры — запрещено правилом
  раздела 1, проверка ГА-3.
- **Старые миры.** `.hnmod`-миры `v1-dev` на новом Horizon не откроются с нашим генератором (мод не
  грузится). Это решение автора, не баг (раздел 7).

## 7. Решения автора

- Принято 2026-11-18 (Д-131), **заменено Д-146 (2026-12-13)**: Java/Fabric-ветка заморожена окончательно
  («Java не грузит, не тянет, эффективнее ждать и делать на Horizon»); перенос на `.hmod` (`v1-dev-w`) —
  единственный путь развития мода.
- Принято 2026-12-19 (**Д-147**):
  1. Старую линию (пин `66f3981`, `.hnmod`, `mod/`) **оставляем** в репозитории, не удаляем.
  2. Первую `.hmod`-версию выпускаем **с водой только в ближних чанках** (без ожидания I-4 / `#19038`
     и воды выше `y = 64` в дальнем LOD).

Открытых вопросов по переносу не осталось: пин SDK переключён с `f1bb66f` на
`7ec3f5b46c`, `dev-water` снят, вода Г5 в обычной сборке. Остался ручной in-game прогон ГА-1
(вода только в ближних чанках по Д-147).

## 8. Файлы

| Файл | Что |
|---|---|
| `hmod/horizon-mod.toml`, `hmod/Cargo.toml`, `hmod/Cargo.lock`, `hmod/src/*.rs` | новый мод |
| `tools/xtask` (команда `hmod`) | копия `litho-core`, `data/`, упаковка `.hmod` |
| `tools/fabric_resources.py` | общий генератор `data/` для Fabric и Horizon |
| `tools/horizon-revisions.json`, `tools/check_horizon_pins.py` | пины `hmod_*`, хеш копии ядра |
| `.github/workflows/hmod.yml` | CI Г7 |
| `docs/HORIZON-SDK-NOTES.md` | итог Г1 |
| `docs/DECISIONS.md` | записи: путь А/Б, точка воды, закрытие старой линии |
