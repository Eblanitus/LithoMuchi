# 7. Horizon: точки внедрения, сборка, вода

Подробности и история разведки — [спецификация v1.0, разделы 5 и 10](../spec/PLAN-v1.0-2026-11-06.md#5-платформа-horizon-что-известно)
и [../archive/HORIZON.md](../archive/HORIZON.md).

Статус: обновлено **2026-12-19 (Д-146, Д-147)**. В репозитории две линии Horizon:
- **старая линия (`.hnmod`, пин `66f3981`)**: закрепления проверяет `tools/check_horizon_pins.py` (`horizon` `66f3981`, mixins `5a64af9`, 26.3 `5f312935`, libm `0.2.16`). Раздел ниже описывает именно её;
- **целевая линия (`.hmod`, новый Mod API)**: основной план переноса — [PLAN-HORIZON-PORT.md](../PLAN-HORIZON-PORT.md) (Java/Fabric заморожен Д-146). Мод закреплён на опубликованном SDK `sdk-7ec3f5b46c` (Nightly 2026-12-13), в котором есть `I-1` (`#18350`, `register_density_function_type`) и `I-3` (`#21364`, `register_feature_type`); вода `v1-dev-w` включена в обычную сборку `.hmod`, проверки `cargo horizon-mod check/build` проходят. Первая `.hmod`-версия выпускается с водой только в ближних чанках (Д-147); для воды > 64 в дальнем LOD остаётся `I-4` (`#16424` / PR `#19038` + хук `FluidPicker`).

## Точки внедрения

- Главная: cancellable HEAD на `horizon_core::density::graph::seeded::SeededContext::noise`
  (`graph`, `id`). Возвращает свой `Noise` для имён `litospherity:*`.
- Trait `Noise`: `range()`, `get2`, `get3`, `add_to_volume`. Переопределять `add_to_volume`
  по колонкам.
- Датапаки: поля роутера ссылаются на `minecraft:overworld/{temperature, vegetation,
  continents, erosion, ridges, depth}`. Достаточно переопределить 5 функций плотности.
- Лава: аквиферы (`aquifers` в `noise_settings`); глобально `y < min(−54, sea_level)`.
- Точка №4 `GlobalFluidPicker` — const fn `new`, создаётся один раз в `Pipeline<R>::new`;
  уровень — константа `sea_level`, без сида и без x/z; шум `surface_level` у аквифера различает только
  «сухой/затопленный», затопленные ячейки всегда получают `global.level` (море). См. Д-087.
  HEAD-хук на `<GlobalFluidPicker as FluidPicker>::compute` в пине невозможен (Д-088:
  деструктурированный параметр — E_INVALID_BINDING).

## Сборка мода

- Крейт мода: только крейты из `Cargo.lock` Horizon (serde, serde_json, toml, glam,
  libm, png). Без rayon, image, noise, без path и git-зависимостей.
- Лаунчер собирает Rust 1.99.1, Windows x86_64-pc-windows-gnu. Первая сборка 20–30 мин.
- Smart App Control на Windows ломает сборку (os error 4551).
- В CI собирается настоящий `.hnmod` (`tools/package_mod.py`). Для игры брать артефакт
  последнего зелёного CI на `main`.
- Паки едут внутри `.hnmod` (К6, Д-112), поэтому в игре их не надо распаковывать: при
  создании мира они уже в Data Packs. Клиентский хук — единственное место, где наш код
  попадает в клиент, и CI собирает `horizon-client` с ним (`cargo check
  --no-default-features`, без `audio`/`controllers`: на раннере нет ALSA).

## Вода

- Вода выше уровня моря: на старом пине `66f3981` механизма нет (Д-087, Д-088).
- На новом `.hmod` API (Д-146, [../PLAN-HORIZON-PORT.md](../PLAN-HORIZON-PORT.md)) вода `v1-dev-w` ставится единой фичей `RAW_GENERATION` через `register_feature_type` (`#21364`, влит `2026-12-10`). Замороженная ветка Fabric ([../PLAN-WATER-UPDATE.md](../PLAN-WATER-UPDATE.md) §8) больше не развивается.
- Для воды выше 64 в дальнем LOD и глубинной лавы на `-54` нужен `I-4` (`horizon#16424` / открытый PR `#19038` + API/хук `GlobalFluidPicker`).

### Разведка T142-бис: миксин-хук на пине невозможен (Д-088)

Попытка повесить cancellable HEAD на вердикт воды `<GlobalFluidPicker as FluidPicker>::compute`
отклонена CI (run 43587773951, маркер удалён, после уборки CI 43589348842 — 7/7):

- id трейт-impl метода — `crate::module::<Type as Trait>::function`; плэйсхолдером без
  `<… as …>` не резолвится (E_TARGET_NOT_FOUND в пинном `resolve()`);
- пинный horizon-mixins `5a64af9` безусловно отклоняет деструктурированный параметр
  `compute(&self, [_, y, _]: [i32; 3])` (E_INVALID_BINDING, `parameters()`), до любых
  биндингов; смёрженный 2026-11-09 [#24](https://github.com/horizon-rust/horizon-mixins/pull/24)
  эту ошибку снимает для именованных частей паттерна (`y`), но не для `position`, и в пин
  не входит (пин 2026-11-05, отставание на 3 коммита от main mixins);
- типово-generic кандидаты (`NoiseBasedAquifer::compute_substance`,
  `DisabledAquifer::compute_substance`, `fill_noise`) идут в E_UNSUPPORTED_SIGNATURE
  (`validate_target`); вопрос — открытая [horizon-mixins #16](https://github.com/horizon-rust/horizon-mixins/issues/16);
- `const fn` (`FluidStatus::at`, `GlobalFluidPicker::new`) — тоже E_UNSUPPORTED_SIGNATURE.

Итог: на пине 66f3981 / mixins 5a64af9 хук на любой воде-решатель Horizon невозможен;
тестовый маркер удалён.

### Решение по R2 (Д-088 → Д-102 → Д-146)

- **2026-11-15 (Д-102):** вода выше моря на старом пине отложена.
- **2026-11-18..19:** PR `#16422` влит, но в новом `.hmod` SDK миксины в `horizon_world` без `#[replaceable]` запрещены; issue `#16424` (пробы `i32::MAX`, `skip_above_y`, даль LOD > 64) остался открытым (PR `#19038` на рассмотрении).
- **2026-12-13 (Д-146):** Java/Fabric заморожен; перенос воды `v1-dev-w` идёт в новый `.hmod` ([../PLAN-HORIZON-PORT.md](../PLAN-HORIZON-PORT.md)).

## Ограничения старого пина Horizon (`.hnmod`)

- Mod-API старого пина: нативный мод — mixin-бандл, правящий исходники перед сборкой
  (HEAD, BEFORE_CALL, RETURN, MODIFY_ARG, OVERWRITE).
- Датапаки с worldgen работают; `world_preset` не читается; новые биомы отбрасываются.
- На новом `.hmod` API эти три ограничения сняты (`world_preset` и свои биомы работают, генерация идёт через `register_density_function_type` `#18350` и `register_feature_type` `#21364`).
- Спавн ищется в радиусе 2048 от (0, 0); на новом API влит `add_preset_spawn_center` (`#21925`).

Связанные: [relief.md](relief.md), [modes-and-versions.md](modes-and-versions.md).
