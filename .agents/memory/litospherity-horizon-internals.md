Name
litospherity-horizon-internals
Description
Проверенные по исходникам Horizon (nightly 2026-11-05, f319701) точки внедрения генерации для Litospherity
Metadata
type: reference

Проверено 2026-11-06 по horizon-rust/horizon (тег nightly-source/2026-11-05-f319701) и докам horizon-mixins 5a64af9. На новых коммитах проверять заново. Полный разбор: /mnt/project-files/plan/litospherity-plan.md, разделы 5 и 10.

- Главная точка: cancellable HEAD на `horizon_core::density::graph::seeded::SeededContext::noise(graph, id)` → свой `Noise` для имён `litospherity:*`. Привязки только параметры цели (`self`, `graph`, `id`); вызовы и поля в привязках нельзя. Помощник вставляется локальной fn в seeded.rs, поэтому сам читает приватные `self.seed` и `graph.noise_entry(id)`. NoiseId это Copy.

- Trait `horizon_core::noise::Noise`: range(), get2, get3 (возвращают f32), add_to_volume (по умолчанию get3 на каждую точку, стоит переопределить по колонкам).

- Узел noise: get3(xxz_scale, yy_scale, z*xz_scale). Диапазон узла берётся из JSON-определения шума, не из экземпляра: фиктивный шум должен объявлять диапазон шире наших значений.

- 26.3: поля роутера ссылаются на `minecraft:overworld/{temperature,vegetation,continents,erosion,ridges,depth}` (по фикстуре Horizon), значит хватает переопределить 5 файлов функций плотности. Формат: `minecraft:noise` с noise/xz_scale/y_scale и необяз. shift_*, `minecraft:cache` с input; шум: base_amplitude/base_octave/octave_count; pack.mcmeta min/max_format 121 в фикстуре.

- Аквиферы: объект `aquifers` в noise_settings (6 полей). Лава: глобально y < min(-54, sea_level); в аквифере level ≤ -10 и |lava(x div 64, y div 40, z div 64)| > 0.3.

- GlobalFluidPicker::new это const fn, создаётся в generic `Pipeline::new`: обе цели mixins не принимает.

- Датапаки с worldgen работают; world_preset НЕ читается; новые биомы отбрасываются; WorldPreset закрытый enum. Feature-паки из `/data/minecraft/datapacks/`. Таблица биомов из отчёта `biome_parameters/.json`.

- Крейт мода: только крейты из Cargo.lock Horizon (serde, serde_json, toml, glam, libm 0.2.16, png; нет rayon/image/noise), без path/git, workspace-наследования, build.rs. [[module]]: id, file, name, source.

- Лаунчер собирает Rust 1.99.1, Windows x86_64-pc-windows-gnu. Первая сборка 20–30 мин. Smart App Control ломает сборку (os error 4551).

- LOD сэмплит генератор напрямую: наши поля видны и нагружены. Спавн ищется в радиусе 2048 от 0,0.

Связано: [[litospherity-horizon]], [[litospherity-decisions]].