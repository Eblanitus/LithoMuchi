Name
litospherity-horizon
Description
Horizon (Minecraft 26.3 на Rust) — целевая платформа Litospherity; факты и мод-API
Metadata
type: project
modified: 2026-11-06T07:27:14.128Z

Повод идеи: ролик Bratishkin Rofls про Minecraft на Rust (youtu.be/WrEb8jzRwvY, 05.11.2026). Проект — Horizon, github.com/horizon-rust/horizon: Minecraft Java 26.3 на Rust, клиент+сервер+лаунчер со встроенной системой модов, MIT, с окт. 2026. Нужна лицензия Java Edition (файлы игры берутся из неё).

Факты на 2026-11-06: дальность до 128 чанков, LOD до 1024; по их замерам на RD32 Java быстрее по FPS, но Horizon ест вдвое меньше памяти. Java-моды не работают. Код в основном ИИ, проекту недели.

Mod-API (docs/native-mods.md, mods.md): отдельных worldgen-хуков нет; нативный мод = mixin-бандл, правящий Rust-исходники перед сборкой (HEAD, BEFORE_CALL, RETURN, MODIFY_ARG, OVERWRITE). Подмена биомов/рельефа через OVERWRITE возможна, но хрупко, привязка к версии. Датапаки не умеют Voronoi.

**How to apply:** не утверждать «Java не тянет N чанков» без доказательств. Решения пользователя — [[litospherity-decisions]]. Анализ: /mnt/project-files/analysis/litospherity-analiz.md.

## 2026-11-15: мод-API апстримом + раскол (сообщение автора из Discord Horizon)

- [horizon-rust/horizon#16941](https://github.com/horizon-rust/horizon/issues/16941) (open, без ревью, ~11k коммитов, «далеко не готово»): мод-API в духе NeoForge — 736 хуков, нативные моды против готового SDK (игру не пересобирать), WASM-моды, регистры, свои измерения и chunk generator, biome modifiers/regions, datapack registries, редакторы world presets. После влива ВСЕ старые .hnmod не грузятся, без пути совместимости: пересборка в .hmod. horizon-mixins остаётся.

- Часть мод-команды ушла в форк Sunrise (playsunrise.net, arismoko/horizon, MIT, 26.3, мод-API там).

- Для нас: на пине 66f3981 ничего не меняется. Если влито — точка решения: перенос связки (~600 строк) на SDK, проверить, дают ли свой chunk generator/biome regions новые биомы, воду выше моря и выбор режима (тогда меньше ждём #16422 и меньше нужен Fabric). Не проверено по коду.

## 2026-11-18: мод-API вышел в Nightly (новость от автора)

- Новый SDK: один `.hmod` (контент / нативный Rust / WASM), игра не пересобирается. Старые `.hnmod` НЕ грузятся — наш мод на пине 66f3981 на свежем Nightly не работает, нужен перенос в .hmod. Публикация через PR в horizon-rust/horizon-mods. Недостающий хук — issue в horizon-rust/horizon с заголовком «mod API: …» (обещают приоритет).

- По докам docs/modding (прочитал 2026-11-18): нативный путь сохранил `[[native.mixin]]` (тот же horizon-mixins, пин сборки в `[native] horizon`), то есть связку можно перенести. **Свои биомы теперь можно**: `data//worldgen/biome/*.json` (полубиомы на Horizon возможны). Biome modifiers в стиле NeoForge. Про world_preset, noise_settings, fluid picker в доках не нашёл — не проверено.

- 2026-11-18: проверено git-историей horizon main: PR #16422 (maaz7409, «Name the position parameter of GlobalFluidPicker::compute (#16388)») ВЛИТ 2026-11-17, коммит 6234a5bb8a, правка в crates/horizon-world/src/worldgen/aquifer.rs; входит в Nightly nightly-source/2026-11-18-0b14f8a — ту же, что сломала .hnmod. Статус #16424 (skip_above_y, пробы i32::MAX, LOD до моря+64) по git не виден. Автор 11-18: «ничего не переносим» (пин 66f3981 остаётся) — значит, хук воды на Horizon пока не используем.