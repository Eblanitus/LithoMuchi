//! Thread-safe registry of `litho_core::Generator` instances keyed by
//! `(seed, version, mode)`, plus lightweight tracking of worlds/chunks whose
//! terrain was actually produced by `litospherity:field`.
//!
//! In Horizon's `DensityFunction` API (#18350), the decoded node is independent
//! of the world seed and receives `seed` on every `sample`/`fill` call. Keeping
//! strong `Arc<Generator>` entries in a small bounded shared cache plus a
//! thread-local last-hit slot avoids rebuilding plate/drainage caches and avoids
//! taking locks on the hot worker path.
//!
//! Because `biome_modifier()` attaches `litospherity:water` and
//! `litospherity:water_flora` to `#minecraft:is_overworld` across all worlds,
//! tracking worlds/chunks seen by `FieldDensity` prevents our features from
//! injecting water or flora into vanilla `minecraft:normal` worlds (ГА-3).

use std::cell::RefCell;
use std::collections::{HashSet, VecDeque};
use std::sync::{Arc, LazyLock, RwLock};

use litho_core::{GenVersion, Generator, Mode};
use mod_api::{FeatureContext, HeightmapType};

/// Maximum number of active `(seed, version, mode)` generators kept alive.
const MAX_CACHED_GENERATORS: usize = 16;

/// Maximum number of `(seed, mode)` worlds remembered as Litospherity worlds.
const MAX_ACTIVE_WORLDS: usize = 32;

/// Bounded ring of recently generated `(seed, mode, cx, cz)` chunks.
const MAX_SEEN_CHUNKS: usize = 8192;

/// Fallback corner-height tolerance (blocks) when checking a chunk that was
/// not seen by `FieldDensity` in the current process (e.g. border decoration
/// after reload, vs. a same-seed vanilla world in the same session).
const FALLBACK_HEIGHT_TOLERANCE: i32 = 24;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct GeneratorKey {
    pub seed: i64,
    pub version: GenVersion,
    pub mode: Mode,
}

type WorldKey = (i64, Mode);
type ChunkKey = (i64, Mode, i32, i32);

struct SeenChunks {
    set: HashSet<ChunkKey>,
    order: VecDeque<ChunkKey>,
}

impl SeenChunks {
    fn new() -> Self {
        Self {
            set: HashSet::with_capacity(MAX_SEEN_CHUNKS),
            order: VecDeque::with_capacity(MAX_SEEN_CHUNKS),
        }
    }

    fn insert(&mut self, key: ChunkKey) {
        if !self.set.insert(key) {
            return;
        }
        self.order.push_back(key);
        while self.order.len() > MAX_SEEN_CHUNKS {
            if let Some(oldest) = self.order.pop_front() {
                self.set.remove(&oldest);
            }
        }
    }

    fn contains(&self, key: &ChunkKey) -> bool {
        self.set.contains(key)
    }
}

type Registry = RwLock<Vec<(GeneratorKey, Arc<Generator>)>>;

static REGISTRY: LazyLock<Registry> =
    LazyLock::new(|| RwLock::new(Vec::with_capacity(MAX_CACHED_GENERATORS)));

static ACTIVE_WORLDS: LazyLock<RwLock<Vec<WorldKey>>> =
    LazyLock::new(|| RwLock::new(Vec::with_capacity(MAX_ACTIVE_WORLDS)));

static SEEN_CHUNKS: LazyLock<RwLock<SeenChunks>> = LazyLock::new(|| RwLock::new(SeenChunks::new()));

thread_local! {
    static LOCAL_HIT: RefCell<Option<(GeneratorKey, Arc<Generator>)>> = const { RefCell::new(None) };
    static LOCAL_LAST_CHUNK: RefCell<Option<ChunkKey>> = const { RefCell::new(None) };
}

/// Record that `litospherity:field` evaluated chunk `(cx, cz)` for `(seed, mode)`.
///
/// Deduplicated per-thread on the hot path so thousands of `sample()` calls in
/// the same chunk take zero locks after the first hit.
pub fn record_density_chunk(seed: i64, mode: Mode, cx: i32, cz: i32) {
    let chunk_key: ChunkKey = (seed, mode, cx, cz);
    let already_local = LOCAL_LAST_CHUNK.with(|slot| *slot.borrow() == Some(chunk_key));
    if already_local {
        return;
    }
    LOCAL_LAST_CHUNK.with(|slot| {
        *slot.borrow_mut() = Some(chunk_key);
    });

    let world_key: WorldKey = (seed, mode);
    let world_known = ACTIVE_WORLDS
        .read()
        .is_ok_and(|guard| guard.contains(&world_key));
    if !world_known
        && let Ok(mut guard) = ACTIVE_WORLDS.write()
        && !guard.contains(&world_key)
    {
        if guard.len() >= MAX_ACTIVE_WORLDS {
            guard.remove(0);
        }
        guard.push(world_key);
    }

    let chunk_known = SEEN_CHUNKS
        .read()
        .is_ok_and(|guard| guard.contains(&chunk_key));
    if !chunk_known && let Ok(mut guard) = SEEN_CHUNKS.write() {
        guard.insert(chunk_key);
    }
}

/// Whether `litospherity:field` has been invoked for `(seed, mode)` in this session.
pub fn is_litospherity_world(seed: i64, mode: Mode) -> bool {
    ACTIVE_WORLDS
        .read()
        .is_ok_and(|guard| guard.contains(&(seed, mode)))
}

/// Whether `litospherity:field` recently evaluated chunk `(cx, cz)` for `(seed, mode)`.
pub fn is_density_chunk_seen(seed: i64, mode: Mode, cx: i32, cz: i32) -> bool {
    SEEN_CHUNKS
        .read()
        .is_ok_and(|guard| guard.contains(&(seed, mode, cx, cz)))
}

/// Verify that chunk `(x0, z0)` belongs to a Litospherity world before placing
/// water or water flora. Prevents polluting vanilla worlds (`ГА-3`), including
/// a same-seed vanilla world opened in the same launcher session.
pub(crate) fn chunk_belongs_to_litospherity(
    context: &mut dyn FeatureContext,
    generator: &Generator,
    seed: i64,
    mode: Mode,
    x0: i32,
    z0: i32,
) -> bool {
    if !is_litospherity_world(seed, mode) {
        return false;
    }
    if is_density_chunk_seen(seed, mode, x0 >> 4, z0 >> 4) {
        return true;
    }
    let mut probed = 0_usize;
    for (dx, dz) in [(2, 2), (13, 2), (2, 13), (13, 13)] {
        let x = x0 + dx;
        let z = z0 + dz;
        let Some(height) = context.height(HeightmapType::OceanFloorWg, x, z) else {
            continue;
        };
        let Some(s0) = generator.s0_node(f64::from(x), f64::from(z)) else {
            continue;
        };
        probed += 1;
        let actual_top = height - 1;
        let expected_top = s0.surface_y().round() as i32;
        if (actual_top - expected_top).abs() <= FALLBACK_HEIGHT_TOLERANCE {
            return true;
        }
    }
    probed == 0
}

/// Return a shared `Generator` for `(seed, version, mode)`, creating and
/// caching it lazily on first use.
pub fn generator_for(seed: i64, version: GenVersion, mode: Mode) -> Result<Arc<Generator>, String> {
    let key = GeneratorKey {
        seed,
        version,
        mode,
    };

    // Fast path: thread-local hit without any cross-thread synchronisation.
    if let Some(cached) = LOCAL_HIT.with(|slot| {
        slot.borrow()
            .as_ref()
            .filter(|(k, _)| *k == key)
            .map(|(_, g)| Arc::clone(g))
    }) {
        return Ok(cached);
    }

    // Shared read-lock lookup.
    if let Ok(guard) = REGISTRY.read()
        && let Some((_, existing)) = guard.iter().find(|(k, _)| *k == key)
    {
        let arc = Arc::clone(existing);
        remember_local(key, &arc);
        return Ok(arc);
    }

    // Build outside the write lock so parallel worlds/threads do not block each other.
    let created = Arc::new(
        Generator::new(seed, mode, version)
            .map_err(|err| format!("failed to create litho-core Generator: {err}"))?,
    );

    let arc = if let Ok(mut guard) = REGISTRY.write() {
        if let Some((_, existing)) = guard.iter().find(|(k, _)| *k == key) {
            Arc::clone(existing)
        } else {
            if guard.len() >= MAX_CACHED_GENERATORS {
                guard.remove(0);
            }
            guard.push((key, Arc::clone(&created)));
            created
        }
    } else {
        created
    };

    remember_local(key, &arc);
    Ok(arc)
}

fn remember_local(key: GeneratorKey, arc: &Arc<Generator>) {
    LOCAL_HIT.with(|slot| {
        *slot.borrow_mut() = Some((key, Arc::clone(arc)));
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tracks_litospherity_worlds_and_chunks() {
        let seed = 0x517C_C1B7_2722_0A95_i64;
        assert!(!is_litospherity_world(seed, Mode::Gameplay));
        assert!(!is_density_chunk_seen(seed, Mode::Gameplay, 3, -5));

        record_density_chunk(seed, Mode::Gameplay, 3, -5);
        assert!(is_litospherity_world(seed, Mode::Gameplay));
        assert!(!is_litospherity_world(seed, Mode::Scientific));
        assert!(is_density_chunk_seen(seed, Mode::Gameplay, 3, -5));
        assert!(!is_density_chunk_seen(seed, Mode::Gameplay, 4, -5));
    }
}
