//! Перевод сети стока и озёр в C/E/W и биом (PLAN-REVISION 5.6–5.7, T115).
//!
//! Это подход A / R1: ванильная высота остаётся ванильной, собственного PV и
//! воды выше моря здесь нет. Низкое озеро использует речной биом, большое —
//! океанский, болото — E6. Высокое озеро до R2 не притворяется водой на море:
//! сохраняется честно помеченный запасной путь «сухая котловина / болото».

use crate::channel::{ChannelQuery, ReachEnd, ReachKind};
use crate::classify::{
    ClassSample, VanillaCell, allowed_rows, middle_cell, ocean_cell, step_toward,
};
use crate::climate::ClimateSample;
use crate::drainage::RiverNetError;
use crate::lake::{LakeKind, LakeQuery};
use crate::math::{clamp, clamp01, lerp, smoothstep};
use crate::params::Params;
use crate::vanilla::{VanillaSample, continentalness};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SurfaceKind {
    #[default]
    Land,
    River,
    Lake,
    InlandSea,
    Swamp,
    DryBasin,
    /// Вода диагностики T114 есть, но её уровень требует R2. В полях только суша.
    DeferredWater,
    /// ВО8: солёное озеро (замкнутая котловина при R ≥ 2 с уровнем по балансу).
    SaltLake,
}

impl SurfaceKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Land => "land",
            Self::River => "river",
            Self::Lake => "lake",
            Self::InlandSea => "inland_sea",
            Self::Swamp => "swamp",
            Self::DryBasin => "dry_basin",
            Self::DeferredWater => "deferred_water",
            Self::SaltLake => "salt_lake",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct HydrologySample {
    pub channels: ChannelQuery,
    pub lakes: LakeQuery,
    pub kind: SurfaceKind,
    /// Сила речного биома/среза W; океанское море и болото сюда не входят.
    pub river: f64,
    pub valley: f64,
    /// Геометрическая вода внутри контура, включая болото и внутреннее море.
    pub water: f64,
    pub floodplain: f64,
    pub swamp: f64,
    pub dry_basin: f64,
    pub estuary: f64,
    pub r2_deferred: f64,
    /// T116: сила галерейного леса после сухости и выхода из океана.
    pub gallery: f64,
    pub networks_considered: usize,
}

/// Предел уровня озера, который R1 считает водой на море. В R2 (`v1-dev-r2`,
/// PLAN-WATER-FABRIC §5) предела нет: вода стоит и выше моря, поэтому
/// `DeferredWater` не возникает, а вид воды выбирается как у R1.
pub fn r1_max_level_km(params: &Params) -> f64 {
    if params.version.is_water_relief_r2() {
        f64::INFINITY
    } else {
        params.hydrology.r1_max_level_km
    }
}

pub fn validate(params: &Params) -> Result<(), RiverNetError> {
    let h = &params.hydrology;
    let values = [
        h.bank_fraction,
        h.field_fade_l,
        h.channel_fade_l,
        h.bank_min_blocks,
        h.estuary_elevation_km,
    ];
    if values.iter().any(|v| !v.is_finite() || *v <= 0.0)
        || ![
            h.floodplain_e,
            h.swamp_e,
            h.dry_basin_e,
            h.estuary_c,
            h.inland_sea_c,
        ]
        .iter()
        .all(|v| v.is_finite() && (-1.0..=1.0).contains(v))
        || !h.r1_max_level_km.is_finite()
        || h.bank_fraction > 1.0
        || h.r1_max_level_km < 0.0
        || h.estuary_c >= params.climate.ocean_c_threshold
        || h.inland_sea_c >= params.climate.ocean_c_threshold
        || !h.gallery_q_min_mm_l2.is_finite()
        || h.gallery_q_min_mm_l2 <= 0.0
        || !h.gallery_width_factor.is_finite()
        || h.gallery_width_factor <= 1.0
        || !h.gallery_dry_r_lo.is_finite()
        || !h.gallery_dry_r_hi.is_finite()
        || h.gallery_dry_r_lo < 0.0
        || h.gallery_dry_r_hi <= h.gallery_dry_r_lo
        || !h.gallery_h_gain.is_finite()
        || !(0.0..=2.0).contains(&h.gallery_h_gain)
    {
        return Err(RiverNetError::InvalidParameters(
            "гидрология: ширины/влажность положительны, E/C в [-1,1], моря ниже порога C",
        ));
    }
    Ok(())
}

/// ВО6 (§4.3): сила дельты в ближайшем рукаве (для биома устья).
pub fn channels_delta(sample: &HydrologySample) -> f64 {
    sample.channels.delta
}

/// Чистое разрешение геометрии T113/T114. Максимумы силы не смешиваются с
/// типом другой поверхности: water_hit и shore_hit выбраны детерминированно.
pub fn resolve(
    channels: ChannelQuery,
    lakes: LakeQuery,
    climate: &ClimateSample,
    params: &Params,
) -> HydrologySample {
    resolve_with_limit(channels, lakes, climate, params, r1_max_level_km(params))
}

/// То же, что [`resolve`], но с явным пределом уровня озера.
///
/// Нужен разделу 4 плана воды (`docs/PLAN-WATER-FABRIC.md`): `v1-dev-r2`
/// меняет **только слой воды**, а поля C/E/W/T/H и сухая поверхность `S`
/// обязаны совпасть с `v1-dev` побитово. `apply_fields` переводит `inland_sea`
/// и `floodplain` в C/E/W, поэтому гидрология, по которой строятся поля,
/// всегда считается с пределом R1 (`params.hydrology.r1_max_level_km`), а сам
/// слой воды — с пределом версии.
///
/// До этого R2 разрешал гидрологию без предела и на высоких озёрах земля
/// уходила из-под воды: мир строил сушу по одним полям, а уровень воды брался
/// с другой поверхности — 20 расхождений паритета Ф4 из 5000 и 8 протечек в
/// научном режиме (job `water`).
pub fn resolve_with_limit(
    channels: ChannelQuery,
    lakes: LakeQuery,
    climate: &ClimateSample,
    params: &Params,
    r1_max_km: f64,
) -> HydrologySample {
    let h = &params.hydrology;
    // Д-127: без предела (R2) озёрные силы относятся к высоким озёрам, и это
    // только слой воды. Поля `v1-dev-r2` обязаны совпасть с `v1-dev`, поэтому
    // при пределе R1 силы обнуляются, как их и обнулил бы предел.
    let r1 = r1_max_km.is_finite();
    let mut out = HydrologySample {
        channels,
        lakes,
        river: channels.core,
        valley: channels.valley,
        networks_considered: channels.networks_considered,
        ..HydrologySample::default()
    };
    // Классы озёр смешиваются максимумами сил: выбор одного shore_hit мог
    // скачком менять E, когда два берега почти равны (болото/котловина).
    let inside = lakes.water_hit.filter(|hit| hit.inside);
    out.water = lakes.r1_water;
    out.river = out.river.max(lakes.river_lake);
    if r1 {
        // Д-127: предел R1 означает «как в `v1-dev`». Геометрия уже приходит
        // с этим пределом (`LakeNetwork::query_with_limit`), поэтому здесь
        // ровно те силы озера, которые видел `v1-dev`.
        if inside.is_some_and(|hit| hit.level_km.is_some_and(|level| level <= r1_max_km)) {
            out.valley = out.valley.max(lakes.shore);
            out.water = 1.0;
        }
    } else {
        // Без предела (слой воды R2): сила берега остаётся.
        out.valley = out.valley.max(lakes.shore);
    }
    out.swamp = lakes.swamp;
    out.dry_basin = lakes.dry_basin;
    out.r2_deferred = lakes.deferred_water;
    out.kind = if lakes.inland_sea > 0.0
        || inside.is_some_and(|hit| {
            matches!(hit.kind, LakeKind::InlandSea | LakeKind::SeaConnected)
                && hit.level_km.is_some_and(|level| level <= r1_max_km)
        }) {
        SurfaceKind::InlandSea
    } else if lakes.salt_lake > 0.0
        || inside.is_some_and(|hit| {
            hit.kind == LakeKind::SaltLake && hit.level_km.is_some_and(|level| level <= r1_max_km)
        })
    {
        SurfaceKind::SaltLake
    } else if lakes.river_lake > 0.0
        || inside.is_some_and(|hit| {
            hit.kind == LakeKind::Lake && hit.level_km.is_some_and(|level| level <= r1_max_km)
        })
    {
        SurfaceKind::Lake
    } else if out.swamp > 0.0 {
        SurfaceKind::Swamp
    } else if out.r2_deferred > 0.0 {
        SurfaceKind::DeferredWater
    } else if out.dry_basin > 0.0 {
        SurfaceKind::DryBasin
    } else {
        SurfaceKind::Land
    };
    // Д-127: под пределом R1 высокое озеро — это отложенная вода, а не суша
    // с болотом: тот же кадр, что у `v1-dev`.
    if r1 && out.kind == SurfaceKind::Land && lakes.deferred_water > 0.0 {
        out.kind = SurfaceKind::DeferredWater;
    }
    // Пойма не перекрывает горный каньон: множитель (1-M) из §5.7.
    out.floodplain = out.valley * (1.0 - clamp01(climate.surface.mountain));
    // E6 только у геометрических болот и дельт (§5.4/5.7). Влажная пойма
    // остаётся E4: резкие тени влаги T131 не должны прыгать в E на блок.
    out.swamp = out.swamp.max(channels.delta);
    if out.swamp > 0.0 && out.kind == SurfaceKind::Land {
        out.kind = SurfaceKind::Swamp;
    }
    if let Some(hit) = channels.nearest {
        if matches!(hit.end, ReachEnd::Sea | ReachEnd::Lake) {
            let q = params.channels.delta_q_min_mm_l2;
            let mouth = 1.0
                - smoothstep(
                    0.0,
                    params.channels.delta_length_max_l,
                    hit.mouth_distance_l,
                );
            let low = 1.0
                - smoothstep(
                    0.5 * h.estuary_elevation_km,
                    h.estuary_elevation_km,
                    climate.surface.e_km,
                );
            out.estuary =
                smoothstep(q, 2.0 * q, hit.discharge_mm_l2) * mouth * low * hit.valley_strength;
        }
    }
    // Б7: только суша и сухая зона. Вес R плавный; порог биомов отдельно
    // переводит сильный коридор в лес, численные T/H меняются без ступени.
    let dry = smoothstep(h.gallery_dry_r_lo, h.gallery_dry_r_hi, climate.precip.ratio);
    let land = smoothstep(0.0, 0.05, climate.surface.e_km);
    out.gallery = clamp01(channels.gallery * dry * land);
    let river_kind = if params.version.is_water_update() {
        river_biome_mask(&out, params) > 0.0
    } else {
        out.river > 0.0
    };
    if out.kind == SurfaceKind::Land && river_kind {
        out.kind = SurfaceKind::River;
    }
    out.river = clamp01(out.river);
    out.valley = clamp01(out.valley);
    out.water = clamp01(out.water);
    out.floodplain = clamp01(out.floodplain);
    out.swamp = clamp01(out.swamp);
    out.dry_basin = clamp01(out.dry_basin);
    out.estuary = clamp01(out.estuary);
    out
}

/// ВВ1: узкая биомная маска реки для `v1-dev-w`.
///
/// В отличие от широкого `HydrologySample::river` (коридор `channel_fade_l`
/// в 56 блоков), маска держится русла с уровнями R2 и его берега: ядро
/// `half`, кромка `+2` блока, затухание ещё на `6` блоков. Вади и русла без
/// уровней маску не получают; низкое речное озеро (`river_lake`) входит в неё.
pub fn river_biome_mask(sample: &HydrologySample, params: &Params) -> f64 {
    let mut mask: f64 = if sample.lakes.river_lake > 0.0 {
        1.0
    } else {
        0.0
    };
    if let Some(hit) = sample.channels.nearest.as_ref() {
        mask = mask.max(river_biome_hit_mask(hit, sample, params));
    }
    for hit in sample.channels.extra.iter() {
        mask = mask.max(river_biome_hit_mask(hit, sample, params));
    }
    clamp01(mask)
}

fn river_biome_hit_mask(
    hit: &crate::channel::ChannelHit,
    sample: &HydrologySample,
    params: &Params,
) -> f64 {
    if hit.reach_kind == ReachKind::Wadi {
        return 0.0;
    }
    let Some(level) = hit.level_blocks else {
        return 0.0;
    };
    let l = params.block.l_blocks;
    let w_blocks = (hit.core_l * l).max(1.0);
    let braided = hit.valley_class == crate::water_profile::ValleyClass::Braided;
    let estuary = sample.estuary.clamp(0.0, 1.0);
    let half = if braided {
        1.25 * w_blocks
    } else {
        0.5 * w_blocks * (1.0 + estuary)
    };
    let d_abs = hit.distance_l * l;
    // На устье у уровня моря (`level <= 63`) не раздуваем сухую полосу `river`
    // поперёк песчаного `beach`: только внутри самого русла `d_abs <= half`.
    if level <= crate::height::SEA_LEVEL {
        return if d_abs <= half { 1.0 } else { 0.0 };
    }
    let edge = half + 2.0;
    let fade = 6.0;
    if d_abs <= edge {
        1.0
    } else {
        1.0 - smoothstep(edge, edge + fade, d_abs)
    }
}

/// ВВ1: та же маска с учётом фактической воды колонки: мокрое речное русло,
/// сетевые пресные озёра (`Lake` / `InlandSea`) и точечные озёра (`point_body`)
/// получают `1.0` независимо от ширины запроса и предела R1. На устье у моря
/// (`level <= 63`) сухие отмели, острова дельты и открытый океан (`water_strength == 0`)
/// маску не получают, чтобы не рисовать зелёную «зебру» по песку и морю.
pub fn river_biome_mask_with_height(
    sample: &HydrologySample,
    height: &crate::height::HeightSample,
    params: &Params,
) -> f64 {
    // Сухая колонка (включая сухие края озёр, берега рек и сухой `point_body`)
    // не должна получать водный биом `river`/`frozen_river`.
    let is_wet = height.water_strength > 0.0 && height.surface_y < height.water_y;
    if !is_wet {
        return 0.0;
    }
    let mut mask: f64 = if sample.lakes.river_lake > 0.0 {
        1.0
    } else {
        0.0
    };
    if let Some(hit) = sample.channels.nearest.as_ref() {
        mask = mask.max(river_biome_hit_mask(hit, sample, params));
    }
    for hit in sample.channels.extra.iter() {
        mask = mask.max(river_biome_hit_mask(hit, sample, params));
    }
    if matches!(
        height.wet_kind,
        SurfaceKind::River | SurfaceKind::Lake | SurfaceKind::InlandSea
    ) {
        mask = 1.0;
    }
    if height.point_body.is_some() {
        mask = 1.0;
    }
    clamp01(mask)
}

/// Биом следует эффективной воде R1, а не сырому флагу высокого озера.
/// Климатические T/H сохраняются; замёрзшее малое озеро получает frozen_river.
pub fn classify_surface(
    base: ClassSample,
    hydrology: &HydrologySample,
    climate: &ClimateSample,
    params: &Params,
) -> ClassSample {
    classify_surface_with_limit(base, hydrology, climate, params, true)
}

/// [`classify_surface`] с явным выбором: брать ли вид воды из этой гидрологии.
/// Д-127: под пределом R1 (`own_kind = false`) высокое озеро не даёт водного
/// биома — ровно как `DeferredWater` в `v1-dev`.
pub fn classify_surface_with_limit(
    base: ClassSample,
    hydrology: &HydrologySample,
    climate: &ClimateSample,
    params: &Params,
    own_kind: bool,
) -> ClassSample {
    classify_surface_with_morpho(base, hydrology, climate, params, own_kind, None)
}

/// [`classify_surface_with_limit`] с весом влажной тропической морфозоны (индекс 5).
/// ВО6 (§4.3): в `v1-dev-w` мангры ставятся на дельтах и эстуариях только в морфозоне 5.
pub fn classify_surface_with_morpho(
    base: ClassSample,
    hydrology: &HydrologySample,
    climate: &ClimateSample,
    params: &Params,
    own_kind: bool,
    tropical_humid: Option<f64>,
) -> ClassSample {
    classify_surface_with_morpho_inner(
        base,
        hydrology,
        climate,
        params,
        own_kind,
        tropical_humid,
        None,
    )
}

/// ВВ1: [`classify_surface_with_morpho`] с узкой биомной маской реки вместо
/// широкого `hydrology.river` в речных и галерейных ветках.
#[allow(clippy::too_many_arguments)]
pub fn classify_surface_with_river_mask(
    base: ClassSample,
    hydrology: &HydrologySample,
    climate: &ClimateSample,
    params: &Params,
    own_kind: bool,
    tropical_humid: Option<f64>,
    river_biome_mask: f64,
) -> ClassSample {
    classify_surface_with_morpho_inner(
        base,
        hydrology,
        climate,
        params,
        own_kind,
        tropical_humid,
        Some(clamp01(river_biome_mask)),
    )
}

#[allow(clippy::too_many_arguments)]
fn classify_surface_with_morpho_inner(
    base: ClassSample,
    hydrology: &HydrologySample,
    climate: &ClimateSample,
    params: &Params,
    own_kind: bool,
    tropical_humid: Option<f64>,
    river_mask_override: Option<f64>,
) -> ClassSample {
    let mut out = base;
    let river_strength = river_mask_override.unwrap_or(hydrology.river);
    let kind = if own_kind {
        hydrology.kind
    } else if hydrology.r2_deferred > 0.0 {
        SurfaceKind::DeferredWater
    } else {
        SurfaceKind::Land
    };
    let cell = match kind {
        SurfaceKind::InlandSea if river_mask_override.is_none() => {
            Some(ocean_cell(climate.temperature.sst_c, params))
        }
        SurfaceKind::Land
        | SurfaceKind::River
        | SurfaceKind::DryBasin
        | SurfaceKind::DeferredWater
            if hydrology.gallery >= 0.5
                && hydrology.gallery > river_strength
                && hydrology.swamp == 0.0
                && base.cell.t > 0 =>
        {
            // Сильный коридор получает лесную ячейку; слабая кромка только
            // плавно поднимает H (и опускает t4 к t3 ниже, в apply_fields).
            // К2 / Д-104: не дальше одной ступени от биома вокруг.
            // К11 / Д-119: строка T остаётся в допустимых для пояса.
            let (lo, hi) = allowed_rows(base.mean_belt);
            let cell = match base.zone.belt {
                0..=1 => base.cell,
                2 => step_toward(
                    base.cell,
                    VanillaCell {
                        t: 1,
                        h: 3,
                        biome: "taiga",
                    },
                ),
                _ => step_toward(
                    base.cell,
                    VanillaCell {
                        t: base.cell.t.saturating_sub(1).max(2),
                        h: 2,
                        biome: "forest",
                    },
                ),
            };
            Some(middle_cell(cell.t.clamp(lo, hi), cell.h))
        }
        SurfaceKind::Land
        | SurfaceKind::River
        | SurfaceKind::Lake
        | SurfaceKind::InlandSea
        | SurfaceKind::DryBasin
        | SurfaceKind::DeferredWater
            if hydrology.swamp == 0.0
                && if river_mask_override.is_some() {
                    river_strength >= 0.5
                } else {
                    kind != SurfaceKind::InlandSea && river_strength > 0.0
                } =>
        {
            // К11 / Д-119: лёд на воде — только в холодном поясе (строка t0,
            // П0–П1). В `v1-dev` `t_min` воду больше не замораживает: в
            // бореальном и умеренном поясе река остаётся рекой.
            let frozen = if params.version.is_water_relief_dev() {
                base.cell.t == 0
            } else {
                base.cell.t == 0 || climate.temperature.t_min <= params.lakes.frozen_t_min_c
            };
            Some(if frozen {
                VanillaCell {
                    t: 0,
                    h: 0,
                    biome: "frozen_river",
                }
            } else {
                VanillaCell {
                    t: base.cell.t,
                    h: 0,
                    biome: "river",
                }
            })
        }
        // ВО6 (§4.3): тропическое устье (дельты и эстуарии) в морфозоне 5
        // (tropical_humid) даёт мангры. Только `v1-dev-w`; остальные версии
        // не читают estuary/delta в биоме.
        SurfaceKind::River | SurfaceKind::Land | SurfaceKind::Swamp
            if params.version.is_water_update()
                && (hydrology.estuary > 0.0 || channels_delta(hydrology) > 0.0)
                && tropical_humid.map_or_else(
                    || climate.temperature.t_bio >= 22.0 && climate.precip.ratio < 1.0,
                    |w| w >= 0.5,
                ) =>
        {
            let (lo, hi) = allowed_rows(base.mean_belt);
            if hi >= 3 {
                Some(VanillaCell {
                    t: base.cell.t.clamp(lo.max(3), hi),
                    h: base.cell.h,
                    biome: "mangrove_swamp",
                })
            } else {
                None
            }
        }
        SurfaceKind::Swamp | SurfaceKind::DeferredWater if hydrology.swamp > 0.0 => {
            // К2 / Д-104: болото в ванили выбирается эрозией и температурой
            // при любой влажности, поэтому H остаётся как у биома вокруг.
            // К11 / Д-119: строка T не выходит из допустимых для пояса и
            // болотом в полярном поясе (t0) не ставится.
            let (lo, hi) = allowed_rows(base.mean_belt);
            if hi == 0 {
                // К11: болото возможно только от строки t1; в полярном поясе
                // (t0) его нет — остаётся биом вокруг.
                Some(base.cell)
            } else {
                let t = base.cell.t.clamp(lo.max(1), hi);
                Some(if t >= 3 {
                    VanillaCell {
                        t,
                        h: base.cell.h,
                        biome: "mangrove_swamp",
                    }
                } else {
                    VanillaCell {
                        t,
                        h: base.cell.h,
                        biome: "swamp",
                    }
                })
            }
        }
        SurfaceKind::DryBasin if hydrology.dry_basin > 0.0 => {
            // К2 / Д-104: сухая котловина на одну ступень суше биома вокруг,
            // температура та же. Прежняя цель (пустыня или саванна) ставила
            // равнину посреди тайги. Котловина, где вода отложена до R2
            // (`DeferredWater`), остаётся обычной сушей со своим биомом.
            Some(step_toward(
                base.cell,
                VanillaCell {
                    t: base.cell.t,
                    h: 0,
                    biome: base.cell.biome,
                },
            ))
        }
        _ => None,
    };
    if let Some(cell) = cell {
        out.cell = cell;
        out.is_ocean = kind == SurfaceKind::InlandSea && river_mask_override.is_none();
        if out.is_ocean {
            out.zone = crate::classify::LifeZone {
                belt: cell.t,
                province: 1,
            };
        }
    }
    out
}

#[cfg(test)]
mod r2_limit_tests {
    use super::*;
    use crate::lake::LakeHit;
    use crate::mode::Mode;
    use crate::version::GenVersion;

    fn empty() -> (ChannelQuery, LakeQuery, ClimateSample) {
        (
            ChannelQuery::default(),
            LakeQuery::default(),
            ClimateSample::default(),
        )
    }

    /// Д-127: под пределом R1 гидрология не отдаёт силы берега — поля
    /// `v1-dev-r2` считаются ровно как у `v1-dev`.
    #[test]
    fn r1_limit_hides_high_lake_from_fields() {
        let params = Params::defaults(GenVersion::V1DevR2, Mode::Gameplay);
        let (channels, mut lakes, climate) = empty();
        lakes.shore = 1.0;
        let limited = resolve_with_limit(
            channels,
            lakes,
            &climate,
            &params,
            params.hydrology.r1_max_level_km,
        );
        assert_eq!(limited.valley, 0.0, "сила берега не должна попадать в E");
        let water = resolve(channels, lakes, &climate, &params);
        assert_eq!(water.valley, 1.0, "без предела сила берега остаётся");
    }

    /// Низкое озеро под пределом R1 возвращается в поле как вода, даже если
    /// `LakeNetwork::query` в R2 отдал `r1_water = 0` (низкую воду знает
    /// только предел). Высокое озеро под пределом в поле не идёт.
    #[test]
    fn r1_limit_restores_low_lake_water() {
        let params = Params::defaults(GenVersion::V1DevR2, Mode::Gameplay);
        let (channels, mut lakes, climate) = empty();
        let mut hit = LakeHit {
            body: crate::water_profile::WaterBody::Lake,
            plate_id: 0,
            lake: 0,
            depression: 0,
            kind: LakeKind::Lake,
            distance_l: 0.0,
            inside: true,
            level_km: Some(0.1),
            max_depth_km: 0.0,
            frozen: false,
            rift: false,
            high: false,
            water_strength: 1.0,
            shore_strength: 0.0,
            level_blocks: None,
        };
        lakes.water_hit = Some(hit);
        let limited = resolve_with_limit(
            channels,
            lakes,
            &climate,
            &params,
            params.hydrology.r1_max_level_km,
        );
        assert_eq!(limited.water, 1.0);
        assert_eq!(limited.kind, SurfaceKind::Lake);
        // Высокое озеро под пределом R1 — отложенная вода, не вода.
        hit.level_km = Some(0.8);
        lakes.water_hit = Some(hit);
        let high = resolve_with_limit(
            channels,
            lakes,
            &climate,
            &params,
            params.hydrology.r1_max_level_km,
        );
        assert_eq!(high.water, 0.0);
        assert_ne!(high.kind, SurfaceKind::Lake);
    }

    /// Замкнутая впадина под пределом R1 остаётся отложенной водой: в
    /// `v1-dev` это `DeferredWater`, а не суша с болотом.
    #[test]
    fn r1_limit_keeps_deferred_water_deferred() {
        let params = Params::defaults(GenVersion::V1DevR2, Mode::Gameplay);
        let (channels, mut lakes, climate) = empty();
        lakes.deferred_water = 1.0;
        let limited = resolve_with_limit(
            channels,
            lakes,
            &climate,
            &params,
            params.hydrology.r1_max_level_km,
        );
        assert_eq!(limited.kind, SurfaceKind::DeferredWater);
        let water = resolve(channels, lakes, &climate, &params);
        assert_eq!(water.kind, SurfaceKind::DeferredWater);
    }

    /// Обёртки без флага — прежнее поведение: поля и биом видят воду.
    #[test]
    fn default_wrappers_keep_own_kind() {
        let params = Params::defaults(GenVersion::V1Dev, Mode::Gameplay);
        let (channels, mut lakes, climate) = empty();
        lakes.shore = 1.0;
        lakes.swamp = 1.0;
        let limited = resolve_with_limit(
            channels,
            lakes,
            &climate,
            &params,
            params.hydrology.r1_max_level_km,
        );
        let same = resolve(channels, lakes, &climate, &params);
        assert_eq!(limited.valley, same.valley);
        assert_eq!(limited.swamp, same.swamp);
        let base = VanillaSample {
            c: 0.0,
            e: 0.5,
            w: 0.0,
            t: 0.0,
            h: 0.0,
        };
        let a = apply_fields(base, 0.0, &limited, &params);
        let b = apply_fields_with_limit(base, 0.0, &limited, &params, true);
        assert_eq!(a, b);
    }
}

/// `base.w` ещё не подавлен рекой. Один общий множитель объединяет русло
/// сети, низкое озеро и локальную рифт/трансформную реку, без двойного среза.
pub fn apply_fields(
    base: VanillaSample,
    local_river: f64,
    hydrology: &HydrologySample,
    params: &Params,
) -> VanillaSample {
    apply_fields_with_limit(base, local_river, hydrology, params, true)
}

/// [`apply_fields`] с явным выбором: считать или нет силы вида поверхности.
/// Д-127: поля `v1-dev-r2` обязаны совпасть с `v1-dev`, поэтому при пределе
/// R1 вид поверхности не чужой (высокое озеро — `DeferredWater`) и в C/E
/// идёт только то, что попало бы в поле под этим пределом.
pub fn apply_fields_with_limit(
    base: VanillaSample,
    local_river: f64,
    hydrology: &HydrologySample,
    params: &Params,
    own_kind: bool,
) -> VanillaSample {
    apply_fields_inner(base, local_river, hydrology, params, own_kind, None)
}

/// ВВ1: [`apply_fields`] с узкой биомной маской реки для `v1-dev-w`: `base.w`
/// гасится маской (плюс локальная рифтовая река), а не широким `hydrology.river`.
pub fn apply_fields_with_river_mask(
    base: VanillaSample,
    local_river: f64,
    hydrology: &HydrologySample,
    params: &Params,
    river_biome_mask: f64,
) -> VanillaSample {
    apply_fields_inner(
        base,
        local_river,
        hydrology,
        params,
        true,
        Some(clamp01(river_biome_mask)),
    )
}

fn apply_fields_inner(
    mut base: VanillaSample,
    local_river: f64,
    hydrology: &HydrologySample,
    params: &Params,
    own_kind: bool,
    river_mask_override: Option<f64>,
) -> VanillaSample {
    let h = &params.hydrology;
    let river = match river_mask_override {
        Some(mask) => mask,
        None => hydrology.river.max(local_river),
    };
    base.w *= 1.0 - clamp01(river);
    base.e = lerp(base.e, h.floodplain_e, hydrology.floodplain);
    base.e = lerp(base.e, h.dry_basin_e, hydrology.dry_basin);
    if own_kind {
        base.e = lerp(base.e, h.swamp_e, hydrology.swamp);
    }
    // В `v1-dev-w` в ванильной таблице `OverworldBiomeBuilder::valleys` при
    // `C >= MID` и горной эрозии `E[0..1]` (`E < -0.375`) даже при `W = 0`
    // выбирается горный/сухопутный биом вместо `river`/`frozen_river`.
    // На реальной пресной воде (`mask >= 0.5`) переводим эрозию в `E[3]`,
    // чтобы высокогорные реки и озёра получали водный биом (рельеф S0 от
    // `vanilla.e` не зависит).
    if river_mask_override.is_some_and(|m| m >= 0.5) && base.e < -0.15 {
        base.e = -0.15;
    }
    if own_kind && river_mask_override.is_none() && hydrology.kind == SurfaceKind::InlandSea {
        // Глубина большого озера идёт через морской сплайн C, не через W.
        let depth_c = continentalness(-hydrology.lakes.sea_depth_km.max(0.0), 0.0, params);
        let target = clamp(depth_c, -1.0, h.inland_sea_c);
        base.c = lerp(base.c, target.min(base.c), hydrology.lakes.inland_sea);
    }
    if own_kind && river_mask_override.is_none() && base.c > h.estuary_c {
        base.c = lerp(base.c, h.estuary_c, hydrology.estuary);
    }
    // Б7 не меняет C/E/W: только влажность и жаркая полоса температуры.
    base.h = clamp(base.h + h.gallery_h_gain * hydrology.gallery, -1.0, 1.0);
    if base.t > params.climate.t_centers[3] {
        base.t = lerp(base.t, params.climate.t_centers[3], hydrology.gallery);
    }
    base.c = clamp(base.c, -1.0, 1.0);
    base.e = clamp(base.e, -1.0, 1.0);
    base.w = clamp(base.w, -1.0, 1.0);
    base
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::channel::{ChannelHit, ReachKind};
    use crate::classify::classify_inputs;
    use crate::climate::{PoleSample, PrecipSample, SurfaceSample, TemperatureSample};
    use crate::lake::LakeHit;
    use crate::math::Vec2;
    use crate::mode::Mode;
    use crate::version::GenVersion;

    fn params() -> Params {
        Params::defaults(GenVersion::V1Dev, Mode::Gameplay)
    }

    fn climate(ratio: f64, mountain: f64, e_km: f64) -> ClimateSample {
        ClimateSample {
            point: Vec2::default(),
            surface: SurfaceSample {
                e_km,
                mountain,
                ..SurfaceSample::default()
            },
            pole: PoleSample {
                phi_deg: 40.0,
                north: Vec2::new(0.0, -1.0),
                east: Vec2::new(1.0, 0.0),
                pole: Vec2::default(),
                distance_l: 1.0,
            },
            wind: Vec2::new(1.0, 0.0),
            temperature: TemperatureSample {
                t_c: 15.0,
                sst_c: 15.0,
                amp_c: 8.0,
                t_bio: 15.0,
                t_min: 5.0,
            },
            precip: PrecipSample {
                mu: 0.5,
                cont: 0.5,
                p_mm: 1000.0,
                pet_mm: 1000.0 * ratio,
                ratio,
                slope: 0.0,
            },
        }
    }

    fn lake(kind: LakeKind, level: f64) -> LakeHit {
        LakeHit {
            body: crate::water_profile::WaterBody::Lake,
            plate_id: 1,
            lake: 0,
            depression: 0,
            kind,
            distance_l: 0.0,
            inside: true,
            level_km: Some(level),
            max_depth_km: 0.2,
            frozen: false,
            rift: false,
            high: level > 0.0,
            water_strength: 1.0,
            shore_strength: 1.0,
            level_blocks: None,
        }
    }

    fn lakes(hit: LakeHit) -> LakeQuery {
        let r1 = hit.level_km.is_some_and(|level| level <= 0.3);
        let mut q = LakeQuery {
            water: 1.0,
            shore: 1.0,
            basin: 1.0,
            nearest: Some(hit),
            water_hit: Some(hit),
            shore_hit: Some(hit),
            networks_considered: 1,
            ..LakeQuery::default()
        };
        if r1 {
            q.r1_water = 1.0;
        }
        match hit.kind {
            LakeKind::Swamp => {
                q.swamp = 1.0;
                if hit.high {
                    q.deferred_water = 1.0;
                }
            }
            LakeKind::DryBasin | LakeKind::ClosedSurplus => q.dry_basin = 1.0,
            LakeKind::InlandSea | LakeKind::SeaConnected if r1 => {
                q.inland_sea = 1.0;
                q.sea_depth_km = hit.max_depth_km;
            }
            LakeKind::Lake if r1 => q.river_lake = 1.0,
            _ => {
                q.deferred_water = 1.0;
                q.dry_basin = 1.0;
            }
        }
        q
    }

    fn base() -> VanillaSample {
        VanillaSample {
            c: 0.5,
            e: -0.2,
            w: 0.4,
            t: 0.0,
            h: 0.0,
        }
    }

    #[test]
    fn channel_core_and_bank_follow_distance_and_floodplain_avoids_mountains() {
        let p = params();
        let hit = ChannelHit {
            plate_id: 1,
            segment: 0,
            reach: 0,
            mirror_y: 70.0,
            distance_l: 0.016,
            discharge_mm_l2: 100.0,
            core_l: 0.016,
            valley_l: 0.08,
            depth_blocks: 1.5,
            core_strength: 1.0,
            valley_strength: 0.8,
            delta_strength: 0.0,
            end: ReachEnd::Confluence,
            mouth_distance_l: 1.0,
            level_blocks: None,
            along: 0.0,
            side: 1.0,
            bend: 0.,
            valley_class: crate::water_profile::ValleyClass::Plain,
            flow_class: crate::water_profile::FlowClass::Calm,
            plunge_depth: 0.,
            gp: 0.0,
            alluvial_fan: false,
            reach_kind: ReachKind::Channel,
            near_step: false,
        };
        let q = ChannelQuery {
            core: 1.0,
            valley: 0.8,
            nearest: Some(hit),
            networks_considered: 1,
            ..ChannelQuery::default()
        };
        let flat = resolve(q, LakeQuery::default(), &climate(2.0, 0.0, 0.1), &p);
        let mountain = resolve(q, LakeQuery::default(), &climate(2.0, 1.0, 2.0), &p);
        assert_eq!(flat.river, 1.0);
        assert!(flat.floodplain > 0.7 && mountain.floodplain == 0.0);
        let v = apply_fields(base(), 0.0, &flat, &p);
        assert_eq!(v.w, 0.0);
        // Пойма тянет E к floodplain_e не слабее своей силы (>0.7).
        assert!(v.e > crate::math::lerp(base().e, p.hydrology.floodplain_e, 0.7));
        let mut bank = hit;
        let fade = (bank.core_l * p.hydrology.bank_fraction).max(p.hydrology.channel_fade_l);
        bank.distance_l = bank.core_l + fade;
        assert_eq!(
            1.0 - smoothstep(bank.core_l, bank.core_l + fade, bank.distance_l),
            0.0
        );
    }

    #[test]
    fn small_lake_is_river_large_lake_is_ocean_and_swamp_is_e6() {
        let p = params();
        let c = climate(0.8, 0.0, 0.1);
        let small = resolve(
            ChannelQuery::default(),
            lakes(lake(LakeKind::Lake, 0.1)),
            &c,
            &p,
        );
        assert_eq!(small.kind, SurfaceKind::Lake);
        assert_eq!(small.river, 1.0);
        let big_hit = lake(LakeKind::InlandSea, 0.1);
        let big = resolve(ChannelQuery::default(), lakes(big_hit), &c, &p);
        let v = apply_fields(base(), 0.0, &big, &p);
        assert!(v.c < p.climate.ocean_c_threshold);
        assert_eq!(big.river, 0.0);
        let class = classify_surface(classify_inputs(15.0, 0.8, 5.0, &p), &big, &c, &p);
        assert!(class.is_ocean && class.cell.biome.contains("ocean"));
        let swamp = resolve(
            ChannelQuery::default(),
            lakes(lake(LakeKind::Swamp, 0.005)),
            &c,
            &p,
        );
        let v = apply_fields(base(), 0.0, &swamp, &p);
        assert_eq!(v.e, p.hydrology.swamp_e);
        assert!(v.c >= p.climate.ocean_c_threshold);
    }

    #[test]
    fn high_water_is_not_faked_at_sea_level_in_r1() {
        let p = params();
        let c = climate(2.0, 0.0, 1.0);
        let high = resolve(
            ChannelQuery::default(),
            lakes(lake(LakeKind::InlandSea, 0.8)),
            &c,
            &p,
        );
        assert_eq!(high.kind, SurfaceKind::DeferredWater);
        assert_eq!(high.dry_basin, 1.0);
        assert_eq!(high.water, 0.0);
        assert_eq!(high.river, 0.0);
        assert_eq!(high.r2_deferred, 1.0);
        let v = apply_fields(base(), 0.0, &high, &p);
        assert!(v.c >= p.climate.ocean_c_threshold);
        // Сухая котловина тянет E к `dry_basin_e`; `lerp(a, b, 1)` не
        // гарантирует побитовое равенство, поэтому сравниваем с допуском.
        assert!((v.e - p.hydrology.dry_basin_e).abs() < 1e-12);
    }

    #[test]
    fn frozen_lake_and_estuary_use_the_correct_biome_and_coast() {
        let p = params();
        let mut c = climate(0.8, 0.0, 0.02);
        c.temperature.t_min = -5.0;
        let mut hit = lake(LakeKind::Lake, 0.1);
        hit.frozen = true;
        let water = resolve(ChannelQuery::default(), lakes(hit), &c, &p);
        let class = classify_surface(classify_inputs(2.0, 0.8, -5.0, &p), &water, &c, &p);
        assert_eq!(class.cell.biome, "frozen_river");
        let mouth = ChannelHit {
            plate_id: 1,
            segment: 0,
            reach: 0,
            mirror_y: 70.0,
            distance_l: 0.0,
            discharge_mm_l2: 2000.0,
            core_l: 0.02,
            valley_l: 0.1,
            depth_blocks: 2.0,
            core_strength: 1.0,
            valley_strength: 1.0,
            delta_strength: 0.0,
            end: ReachEnd::Sea,
            mouth_distance_l: 0.0,
            level_blocks: None,
            along: 0.0,
            side: 1.0,
            bend: 0.,
            valley_class: crate::water_profile::ValleyClass::Plain,
            flow_class: crate::water_profile::FlowClass::Calm,
            plunge_depth: 0.,
            gp: 0.0,
            alluvial_fan: false,
            reach_kind: ReachKind::Channel,
            near_step: false,
        };
        let q = ChannelQuery {
            core: 1.0,
            valley: 1.0,
            nearest: Some(mouth),
            networks_considered: 1,
            ..ChannelQuery::default()
        };
        let estuary = resolve(q, LakeQuery::default(), &c, &p);
        assert_eq!(estuary.estuary, 1.0);
        let v = apply_fields(base(), 0.0, &estuary, &p);
        assert!((v.c - p.hydrology.estuary_c).abs() < 1e-12);
    }

    #[test]
    fn gallery_forest_needs_a_large_river_corridor_and_dry_land() {
        let p = params();
        let mut c = climate(5.0, 0.0, 0.2);
        c.temperature.t_bio = 30.0;
        c.temperature.t_min = 12.0;
        let corridor = ChannelQuery {
            gallery: 1.0,
            core: 0.0,
            valley: 0.0,
            ..ChannelQuery::default()
        };
        let h = resolve(corridor, LakeQuery::default(), &c, &p);
        assert_eq!(h.gallery, 1.0);
        // R = 8: глубже каймы пустыни (Д-104), ячейка — песок t4/h0.
        let dry = classify_inputs(30.0, 8.0, 12.0, &p);
        assert_eq!(dry.cell.biome, "desert");
        // К2 / Д-104: коридор в пустыне — одна ступень к лесу, то есть
        // саванна t3/h1; лес t3/h2 встал бы к песку через ступень.
        let forest = classify_surface(dry, &h, &c, &p);
        assert_eq!(forest.cell.biome, "savanna");
        assert_eq!((forest.cell.t, forest.cell.h), (3, 1));
        let savanna = classify_inputs(30.0, 3.0, 12.0, &p);
        assert_eq!((savanna.cell.t, savanna.cell.h), (3, 1));
        let forest = classify_surface(savanna, &h, &c, &p);
        assert_eq!(forest.cell.biome, "forest");
        // К11 / Д-119: строка T остаётся строкой пояса (П6 → t3), галерея
        // поднимает только влажность — t3/h2, лес.
        assert_eq!((forest.cell.t, forest.cell.h), (3, 2));
        let mut numbers = base();
        numbers.t = p.climate.t_centers[4];
        numbers.h = p.climate.h_centers[0];
        let v = apply_fields(numbers, 0.0, &h, &p);
        assert_eq!(v.t, p.climate.t_centers[3]);
        assert!((v.h - (numbers.h + p.hydrology.gallery_h_gain)).abs() < 1e-12);
        assert_eq!((v.c, v.e, v.w), (numbers.c, numbers.e, numbers.w));
        let wet = resolve(corridor, LakeQuery::default(), &climate(0.4, 0.0, 0.2), &p);
        let sea = resolve(corridor, LakeQuery::default(), &climate(5.0, 0.0, -0.1), &p);
        assert_eq!(wet.gallery, 0.0);
        assert_eq!(sea.gallery, 0.0);
        let edge = ChannelQuery {
            gallery: 0.25,
            ..ChannelQuery::default()
        };
        let edge = resolve(edge, LakeQuery::default(), &c, &p);
        assert_eq!(classify_surface(dry, &edge, &c, &p).cell.biome, "desert");
        assert!(apply_fields(numbers, 0.0, &edge, &p).h > numbers.h);
    }

    fn river_hit(
        core_l: f64,
        distance_l: f64,
        level_blocks: Option<f64>,
        valley_class: crate::water_profile::ValleyClass,
        reach_kind: ReachKind,
    ) -> ChannelHit {
        ChannelHit {
            plate_id: 1,
            segment: 0,
            reach: 0,
            mirror_y: 70.0,
            distance_l,
            discharge_mm_l2: 100.0,
            core_l,
            valley_l: 0.1,
            depth_blocks: 2.0,
            core_strength: 1.0,
            valley_strength: 1.0,
            delta_strength: 0.0,
            end: ReachEnd::Confluence,
            mouth_distance_l: 1.0,
            level_blocks,
            along: 0.0,
            side: 1.0,
            bend: 0.0,
            valley_class,
            flow_class: crate::water_profile::FlowClass::Calm,
            plunge_depth: 0.0,
            gp: 0.0,
            alluvial_fan: false,
            reach_kind,
            near_step: false,
        }
    }

    #[test]
    fn vv1_river_biome_mask_is_narrow_and_requires_water_levels() {
        let p = Params::defaults(GenVersion::V1DevW, Mode::Gameplay);
        let l = p.block.l_blocks;
        let core = 4.0 / l;
        let plain = crate::water_profile::ValleyClass::Plain;
        let q = |distance_blocks: f64, level, kind, valley_class| ChannelQuery {
            core: 1.0,
            valley: 1.0,
            nearest: Some(river_hit(
                core,
                distance_blocks / l,
                level,
                valley_class,
                kind,
            )),
            networks_considered: 1,
            ..ChannelQuery::default()
        };
        let sample = |channels| HydrologySample {
            channels,
            ..HydrologySample::default()
        };
        // w=4: half=2, край +2 = 4 блока, затухание до 10 блоков.
        assert_eq!(
            river_biome_mask(&sample(q(4.0, Some(70.0), ReachKind::Channel, plain)), &p),
            1.0
        );
        let part = river_biome_mask(&sample(q(7.0, Some(70.0), ReachKind::Channel, plain)), &p);
        assert!((part - 0.5).abs() < 1e-12, "середина затухания: {part}");
        assert_eq!(
            river_biome_mask(&sample(q(10.0, Some(70.0), ReachKind::Channel, plain)), &p),
            0.0
        );
        assert_eq!(
            river_biome_mask(&sample(q(12.0, Some(70.0), ReachKind::Channel, plain)), &p),
            0.0
        );
        // Вади и русло без уровней R2 маску не получают.
        assert_eq!(
            river_biome_mask(&sample(q(0.0, Some(70.0), ReachKind::Wadi, plain)), &p),
            0.0
        );
        assert_eq!(
            river_biome_mask(&sample(q(0.0, None, ReachKind::Channel, plain)), &p),
            0.0
        );
        // Разветвлённое русло шире: half=5, край +2 = 7 блоков.
        let braided = crate::water_profile::ValleyClass::Braided;
        assert_eq!(
            river_biome_mask(&sample(q(7.0, Some(70.0), ReachKind::Channel, braided)), &p),
            1.0
        );
        // Эстуарий и низкое речное озеро входят в маску.
        let mut estuary = HydrologySample {
            channels: q(6.0, Some(70.0), ReachKind::Channel, plain),
            estuary: 1.0,
            ..HydrologySample::default()
        };
        assert_eq!(river_biome_mask(&estuary, &p), 1.0);
        estuary.channels = ChannelQuery::default();
        estuary.estuary = 0.0;
        estuary.lakes.river_lake = 1.0;
        assert_eq!(river_biome_mask(&estuary, &p), 1.0);
    }

    #[test]
    fn vv1_narrow_mask_keeps_dry_valley_fields_and_biome() {
        let p = Params::defaults(GenVersion::V1DevW, Mode::Gameplay);
        let l = p.block.l_blocks;
        // Точка в 12 блоках от узкой реки: широкий channels.core=1 остаётся.
        let hit = river_hit(
            4.0 / l,
            12.0 / l,
            Some(70.0),
            crate::water_profile::ValleyClass::Plain,
            ReachKind::Channel,
        );
        let q = ChannelQuery {
            core: 1.0,
            valley: 1.0,
            nearest: Some(hit),
            networks_considered: 1,
            ..ChannelQuery::default()
        };
        let c = climate(2.0, 0.0, 0.2);
        let h = resolve(q, LakeQuery::default(), &c, &p);
        assert!(h.river > 0.9, "широкий гидрологический river сохранён");
        assert_eq!(h.kind, SurfaceKind::Land, "сухая долина не River-вид");
        let dry = base();
        assert_eq!(apply_fields(dry, 0.0, &h, &p).w, 0.0);
        let narrow = apply_fields_with_river_mask(dry, 0.0, &h, &p, 0.0);
        assert_eq!(narrow.w, dry.w);
        let wet = apply_fields_with_river_mask(dry, 0.0, &h, &p, 1.0);
        assert_eq!(wet.w, 0.0);
        // На биом сухой долины широкая река больше не влияет.
        let input = classify_inputs(15.0, 0.8, 5.0, &p);
        let old = classify_surface(input, &h, &c, &p);
        assert_eq!(old.cell.biome, "river");
        let narrow_class = classify_surface_with_river_mask(input, &h, &c, &p, true, None, 0.0);
        assert_ne!(narrow_class.cell.biome, "river");
        assert_ne!(narrow_class.cell.biome, "frozen_river");
        let wet_class = classify_surface_with_river_mask(input, &h, &c, &p, true, None, 1.0);
        assert_eq!(wet_class.cell.biome, "river");
        // height.water_strength/wet_kind (River/Lake/InlandSea) и point_body дают 1
        // только на реально мокрой колонке (`surface_y < water_y`); сухая колонка,
        // включая сухой край озера (`river_lake = 1.0`) и сухой `point_body`, — 0.
        let mut height = crate::height::HeightSample {
            surface_y: 60.0,
            water_y: 64.0,
            water_strength: 1.0,
            wet_kind: SurfaceKind::River,
            ..crate::height::HeightSample::default()
        };
        let empty = HydrologySample::default();
        assert_eq!(river_biome_mask_with_height(&empty, &height, &p), 1.0);
        height.wet_kind = SurfaceKind::Lake;
        assert_eq!(river_biome_mask_with_height(&empty, &height, &p), 1.0);
        height.wet_kind = SurfaceKind::InlandSea;
        assert_eq!(river_biome_mask_with_height(&empty, &height, &p), 1.0);
        height.wet_kind = SurfaceKind::SaltLake;
        assert_eq!(river_biome_mask_with_height(&empty, &height, &p), 0.0);
        height.point_body = Some(crate::water_profile::WaterBody::Tarn);
        assert_eq!(river_biome_mask_with_height(&empty, &height, &p), 1.0);
        height.water_strength = 0.0;
        assert_eq!(river_biome_mask_with_height(&empty, &height, &p), 0.0);
        let mut dry_lake = HydrologySample::default();
        dry_lake.lakes.river_lake = 1.0;
        height.wet_kind = SurfaceKind::Lake;
        height.point_body = None;
        assert_eq!(river_biome_mask_with_height(&dry_lake, &height, &p), 0.0);
    }

    #[test]
    fn v0_formula_is_not_called_by_the_new_resolution_and_params_validate() {
        let mut p = params();
        assert!(validate(&p).is_ok());
        p.hydrology.bank_fraction = 0.0;
        assert!(matches!(
            validate(&p),
            Err(RiverNetError::InvalidParameters(_))
        ));
        let old = Params::defaults(GenVersion::V0, Mode::Gameplay);
        assert!(!old.canonical_text().contains("hydrology."));
    }
}
