//! Litospherity native `.hmod` entry point for Horizon (docs/PLAN-HORIZON-PORT.md).
//!
//! Registers density function types `litospherity:field`,
//! `litospherity:lava_aquifer` (I-1 `#18350`) and
//! `litospherity:water_cave_buffer`, the `litospherity:water` feature type
//! (I-3 `#21364`), plus the `/litospherity` informational server command.

pub mod ab_water;
pub mod canyon;
pub mod cave;
pub mod density;
pub mod flora;
pub mod json;
pub mod pflood_water;
pub mod registry;
pub mod vanilla_noise_core;
pub mod vanilla_terrain;
pub mod water;

use litho_core::{Mode, Params};
use mod_api::{
    self, Command, Flow, Hooks, RegisterCommandsEvent, Registrar, RegistrationContext,
    RunModCommandEvent, ServerHost, Text,
};

use crate::density::{
    DEFAULT_VERSION, FieldDensityType, LavaAquiferDensityType, WaterCaveBufferType,
};

/// Mod version matching `horizon-mod.toml`.
pub const MOD_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Пауза водного обновления (v1-dev-w).
///
/// При `false` мод регистрирует `water` (реки/озёра), `water_flora` и
/// плотностные обёртки `calm` / `water_cave_buffer` (ресурсы генерируются
/// без `--no-water`). При `true` регистрируются только плотностные функции
/// `field`, `lava_aquifer`, `water_cave_buffer` и команда `/litospherity`.
pub const WATER_UPDATE_PAUSED: bool = false;

/// Самописные карверы пещер и каньонов (`litospherity:cave` / `canyon`).
///
/// Пока `false`, игра использует ванильные пещеры и каньоны — их JSON
/// (`feature/cave.json`, `feature/canyon.json`) не генерируются в `main`.
pub const CUSTOM_CAVES_AND_CANYONS: bool = false;

/// Diagnostic line returned by `/litospherity`.
pub fn info_line() -> String {
    let gp = Params::defaults(DEFAULT_VERSION, Mode::Gameplay).params_hash();
    let sc = Params::defaults(DEFAULT_VERSION, Mode::Scientific).params_hash();
    format!(
        "Litospherity {MOD_VERSION} | generator={} | params gameplay={gp:016x} scientific={sc:016x}",
        DEFAULT_VERSION.as_str(),
    )
}

#[derive(Default)]
struct LitospherityMod;

#[mod_api::horizon_mod]
impl Hooks for LitospherityMod {
    fn register(&self, registrar: &mut dyn Registrar, _: &RegistrationContext) {
        // 0 = авто-бюджет: ядро берёт доп. потоки из общего lock-free бюджета
        // ThreadPermit (≤ числа ядер на весь процесс), поэтому 8–16 потоков
        // чанков Horizon не создают 8×8 = 64–128 конкурирующих OS-потоков
        // (99% CPU), а свободные ядра достаются строящейся плите. На ответ
        // генератора не влияет: внутренняя параллельность только ускоряет
        // чистые вычисления.
        litho_core::set_max_internal_threads(0);
        registrar.register_density_function_type("field", FieldDensityType);
        registrar.register_density_function_type("lava_aquifer", LavaAquiferDensityType);
        registrar.register_density_function_type("water_cave_buffer", WaterCaveBufferType);
        // Пауза водного обновления: при `true` ванильные пещеры, каньоны,
        // родники и диски остаются нетронутыми — без наших feature-типов.
        if WATER_UPDATE_PAUSED {
            return;
        }
        // Отключаем ванильные каньоны (`minecraft:canyon`), оставляя ванильные пещеры.
        registrar
            .declare_biome_modifier(
                "remove_vanilla_canyon",
                canyon::remove_vanilla_canyon_modifier(),
            )
            .expect("litospherity:remove_vanilla_canyon biome modifier");
        if CUSTOM_CAVES_AND_CANYONS {
            let canyon = canyon::CanyonFeature::resolve(|id| registrar.block_key(id));
            registrar.register_feature_type(canyon::FEATURE_NAME, canyon::config_fields(), canyon);
            registrar
                .declare_biome_modifier("canyon", canyon::biome_modifier())
                .expect("litospherity:canyon biome modifier");

            let cave = cave::CaveFeature::resolve(|id| registrar.block_key(id));
            registrar.register_feature_type(cave::FEATURE_NAME, cave::config_fields(), cave);
            registrar
                .declare_biome_modifier(
                    "remove_vanilla_caves",
                    cave::remove_vanilla_caves_modifier(),
                )
                .expect("litospherity:remove_vanilla_caves biome modifier");
            registrar
                .declare_biome_modifier("cave", cave::biome_modifier())
                .expect("litospherity:cave biome modifier");
        }

        let feature = water::WaterFeature::resolve(|id| registrar.block_key(id));
        registrar.register_feature_type(water::FEATURE_NAME, water::config_fields(), feature);
        registrar
            .declare_biome_modifier("water", water::biome_modifier())
            .expect("litospherity:water biome modifier");
        for (step, modifier) in water::remove_vanilla_water_junk_modifier()
            .into_iter()
            .enumerate()
        {
            registrar
                .declare_biome_modifier(&format!("remove_vanilla_water_junk_{step}"), modifier)
                .expect("litospherity:remove_vanilla_water_junk biome modifier");
        }
        let flora = flora::WaterFloraFeature::resolve(|id| registrar.block_key(id));
        registrar.register_feature_type(flora::FEATURE_NAME, flora::config_fields(), flora);
        registrar
            .declare_biome_modifier("water_flora", flora::biome_modifier())
            .expect("litospherity:water_flora biome modifier");
    }

    fn register_commands(&self, _host: &mut dyn ServerHost, event: &mut RegisterCommandsEvent<'_>) {
        event.commands.push(Command::new("litospherity"));
    }

    fn run_mod_command(
        &self,
        host: &mut dyn ServerHost,
        event: &mut RunModCommandEvent<'_>,
    ) -> Flow {
        if event.command.literals.len() == 1 && event.command.literals[0] == "litospherity" {
            let _ = host.commands().feedback(Text::literal(info_line()));
            return Flow::Cancel;
        }
        Flow::Continue
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use litho_core::GenVersion;

    #[test]
    fn info_line_contains_version_and_hashes() {
        let line = info_line();
        assert!(line.contains(MOD_VERSION), "{line}");
        assert!(line.contains(GenVersion::V1DevW2.as_str()), "{line}");
        let gp = format!(
            "{:016x}",
            Params::defaults(GenVersion::V1DevW2, Mode::Gameplay).params_hash()
        );
        let sc = format!(
            "{:016x}",
            Params::defaults(GenVersion::V1DevW2, Mode::Scientific).params_hash()
        );
        assert!(line.contains(&gp), "{line}");
        assert!(line.contains(&sc), "{line}");
    }
}
