//! # litho-core
//!
//! Ядро генерации мира Litospherity: вся «наука» без зависимостей от игры и без
//! внешних крейтов (план 6.1, 9.2). Оно отвечает на вопрос «какие значения
//! полей в точке `(x, z)` мира с сидом `S` в режиме `M` версии `V`».
//!
//! Статус: реализованы Э0, Э1a–Э1f, решётка и кэш (T13/T14), эталонный и
//! быстрый пути с пятью полями для игры (T55). Дальше: оценка автором (Э1h).
//!
//! Вода выше моря (`GenVersion::V1DevR2`, раздел 4 [PLAN-WATER-FABRIC]): уровень
//! берётся от сухой поверхности колонки `S`, а не из километров — озеро `min(S)`
//! по контуру минус 1, русло — низший берег сечения минус 1 вниз по течению,
//! вырез только вниз, берег добивается на 1–2 блока (Д-123, Д-125).
//!
//! [PLAN-WATER-FABRIC]: ../docs/PLAN-WATER-FABRIC.md

#![forbid(unsafe_code)]

use std::sync::atomic::{AtomicUsize, Ordering};

/// Лимит внутренних рабочих потоков ядра: `0` = авто (`available_parallelism`,
/// прежнее поведение CLI/песочницы). Игра (Horizon) сама распараллеливает
/// чанки по своим потокам, поэтому `.hmod` ставит `1`: без вложенных
/// `std::thread::scope` из каждого рабочего потока нет 8×8 = 64 конкурирующих
/// OS-потоков (thread oversubscription, 99% CPU). На ответ генератора не
/// влияет: внутренняя параллельность только ускоряет чистые вычисления.
static MAX_INTERNAL_THREADS: AtomicUsize = AtomicUsize::new(0);

/// Установить лимит внутренних потоков ядра (`0` — авто, все ядра).
pub fn set_max_internal_threads(limit: usize) {
    MAX_INTERNAL_THREADS.store(limit, Ordering::Relaxed);
}

/// Сколько потоков ядро может использовать для своих `thread::scope`.
pub(crate) fn internal_worker_threads() -> usize {
    let limit = MAX_INTERNAL_THREADS.load(Ordering::Relaxed);
    if limit == 0 {
        std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1)
    } else {
        limit
    }
}

/// Сколько **дополнительных** OS-потоков ядро завело сверх текущих во всём
/// процессе. Бюджет общий: когда несколько потоков игры строят разные плиты
/// одновременно, каждый берёт свою долю, и суммарное число доп. потоков
/// никогда не превышает бюджета (никаких 8×8 = 64–128 потоков).
static ACTIVE_EXTRA_THREADS: AtomicUsize = AtomicUsize::new(0);

/// RAII-разрешение на `extra` дополнительных потоков: пока живо, бюджет
/// занят; `Drop` возвращает его.
pub(crate) struct ThreadPermit {
    extra: usize,
}

impl ThreadPermit {
    /// Полное число потоков для `std::thread::scope`: текущий + доп.
    /// `1` — выполнять цикл напрямую в текущем потоке, без спавна.
    pub(crate) fn total_threads(&self) -> usize {
        1 + self.extra
    }
}

impl Drop for ThreadPermit {
    fn drop(&mut self) {
        if self.extra > 0 {
            ACTIVE_EXTRA_THREADS.fetch_sub(self.extra, Ordering::AcqRel);
        }
    }
}

/// Занять до `want` потоков из общего бюджета. Лок-фри (CAS): без ожидания,
/// при пустом бюджете возвращает разрешение «только текущий поток».
pub(crate) fn acquire_worker_threads(want: usize) -> ThreadPermit {
    let want = want.max(1);
    if want == 1 {
        return ThreadPermit { extra: 0 };
    }
    let budget = internal_worker_threads().saturating_sub(1);
    loop {
        let active = ACTIVE_EXTRA_THREADS.load(Ordering::Acquire);
        let avail = budget.saturating_sub(active);
        let extra = (want - 1).min(avail);
        if extra == 0 {
            return ThreadPermit { extra: 0 };
        }
        match ACTIVE_EXTRA_THREADS.compare_exchange(
            active,
            active + extra,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => return ThreadPermit { extra },
            Err(_) => continue,
        }
    }
}

pub mod cache;
pub mod channel;
pub mod classify;
pub mod climate;
pub mod crust;
pub mod drainage;
pub mod field;
pub mod generator;
pub mod hash;
pub mod height;
pub mod hydrology;
pub mod lake;
pub mod lattice;
pub mod lava;
pub mod math;
pub mod mode;
pub mod morphoclimate;
pub mod noise;
pub mod noise_tables;
pub mod params;
pub mod plates;
pub mod ray_field;
pub mod relief;
pub mod relief_fields;
pub mod rivers;
pub mod runoff;
pub mod seed;
pub mod spawn;
pub mod vanilla;
pub mod vanilla_biome;
pub mod version;
pub mod water_profile;

pub use classify::{ClassSample, LifeZone, VanillaCell};
pub use climate::{ClimateSample, PoleSample, PrecipSample, TemperatureSample};
pub use crust::CrustSample;
pub use drainage::{DrainageStats, drainage_stats, reset_drainage_stats};
pub use field::{Field, FullSample, to_f32};
pub use generator::{
    GenError, Generator, S0Sample, WaterColumn, WorldSample, field_error_log_count, net_build_count,
};
pub use hydrology::{HydrologySample, SurfaceKind};
pub use math::Vec2;
pub use mode::{BlockParams, Mode};
pub use morphoclimate::{MorphoMix, MorphoWeights};
pub use params::Params;
pub use plates::{BoundaryType, Plate, PlateSample};
pub use relief::ReliefSample;
pub use vanilla::VanillaSample;
pub use version::GenVersion;
pub use water_profile::{FlowClass, SegmentClass, SlopeClass, ValleyClass};
