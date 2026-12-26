//! Интерактивная 3D воксельная песочница Litospherity: HTTP-сервер (`std::net`)
//! с полностью самодостаточным WebGL2-клиентом (без CDN), настоящим ванильным
//! 3D-шумом Horizon (`old_blended_noise`, навесы, губы, окопы, вода) и
//! мгновенным сравнением `v1-dev-w` / `v1-dev-w2` (`ab_water`) / `dry`.
//!
//! Запуск:
//!   cargo run --offline --release --manifest-path crates/litho-sandbox/Cargo.toml \
//!       --example sandbox3d -- [--port 7878] [--no-open]

#[path = "../../../hmod/src/ab_water.rs"]
mod ab_water;
#[path = "../../../hmod/src/vanilla_noise_core.rs"]
mod vanilla_noise_core;
#[path = "../../../hmod/src/vanilla_terrain.rs"]
mod vanilla_terrain;

use litho_core::channel::{ReachEnd, ReachKind, max_query_radius_l};
use litho_core::hydrology::SurfaceKind;
use litho_core::noise::fbm2_unit;
use litho_core::plates::plates_near;
use litho_core::seed::subseed;
use litho_core::water_profile::{BedMaterial, FlowClass, WaterBody};
use litho_core::{Field, GenVersion, Generator, Mode, Vec2, WaterColumn};
use vanilla_terrain::{VanillaTerrain, VolumeFieldsSource};

use std::cmp::{Ordering, Reverse};
use std::collections::{BinaryHeap, HashMap, HashSet, VecDeque};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

const DEFAULT_PORT: u16 = 7878;
const SEA_LEVEL: i32 = 63;
const TILE_BLOCKS: i64 = 256;
const TILE_CELLS: usize = 128;
const GRID_SIDE: usize = TILE_CELLS + 1;
const EXT_SIDE: usize = TILE_CELLS + 2;
const CELL_BLOCKS_F: f64 = 2.0;
const MAX_TILES: usize = 24;
const NO_WATER: i32 = i32::MIN;

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Ver {
    W,
    W2,
    Dry,
    Elastic,
    Astar2d,
    PFlood,
}

impl Ver {
    fn parse(s: &str) -> Option<Self> {
        match s {
            "w" => Some(Self::W),
            "w2" => Some(Self::W2),
            "dry" => Some(Self::Dry),
            "elastic" => Some(Self::Elastic),
            "astar2d" => Some(Self::Astar2d),
            "pflood" => Some(Self::PFlood),
            _ => None,
        }
    }

    fn gen_version(self) -> GenVersion {
        match self {
            Self::W | Self::Dry | Self::Elastic | Self::Astar2d | Self::PFlood => {
                GenVersion::V1DevW
            }
            Self::W2 => GenVersion::V1DevW2,
        }
    }
}

type TileKey = (i64, u8, Ver, i64, i64);

struct Entry {
    generator: Generator,
    terrain: VanillaTerrain,
    engine: Option<ab_water::WorldEngine>,
}

struct State {
    entries: HashMap<(i64, u8, Ver), Entry>,
    tiles: HashMap<TileKey, Box<ab_water::TileDebugSnapshot>>,
    tile_order: Vec<TileKey>,
    pflood_macros: HashMap<(u64, bool, bool, i32, i32), Arc<PFloodMacro>>,
    minimap_cache: HashMap<(i64, bool, Ver, bool, i32, i32), Vec<u8>>,
}

static STATE: OnceLock<Mutex<State>> = OnceLock::new();

fn state() -> &'static Mutex<State> {
    STATE.get_or_init(|| {
        Mutex::new(State {
            entries: HashMap::new(),
            tiles: HashMap::new(),
            tile_order: Vec::new(),
            pflood_macros: HashMap::new(),
            minimap_cache: HashMap::new(),
        })
    })
}

fn mode_of(scientific: bool) -> Mode {
    if scientific {
        Mode::Scientific
    } else {
        Mode::Gameplay
    }
}

fn get_entry(st: &mut State, seed: i64, sci: u8, ver: Ver) -> Result<&Entry, String> {
    let key = (seed, sci, ver);
    if !st.entries.contains_key(&key) {
        let mode = mode_of(sci != 0);
        let generator =
            Generator::new(seed, mode, ver.gen_version()).map_err(|e| format!("generator: {e}"))?;
        let terrain = VanillaTerrain::new(seed)?;
        let engine = if ver == Ver::W2 {
            Some(
                ab_water::WorldEngine::new(seed, mode, GenVersion::V1DevW2)
                    .map_err(|e| format!("world engine: {e}"))?,
            )
        } else {
            None
        };
        st.entries.insert(
            key,
            Entry {
                generator,
                terrain,
                engine,
            },
        );
    }
    Ok(st.entries.get(&key).expect("just inserted"))
}

fn get_pflood_macro(
    st: &mut State,
    seed: i64,
    sci: bool,
    breach: bool,
    snap_x: i32,
    snap_z: i32,
) -> Result<Arc<PFloodMacro>, String> {
    let key = (seed as u64, sci, breach, snap_x, snap_z);
    if !st.pflood_macros.contains_key(&key) {
        get_entry(st, seed, u8::from(sci), Ver::PFlood)?;
        let built = {
            let entry = st
                .entries
                .get(&(seed, u8::from(sci), Ver::PFlood))
                .expect("entry");
            Arc::new(PFloodMacro::build(&entry.generator, snap_x, snap_z, breach))
        };
        if st.pflood_macros.len() >= 3 {
            if let Some(old) = st.pflood_macros.keys().next().copied() {
                st.pflood_macros.remove(&old);
            }
        }
        st.pflood_macros.insert(key, built);
    }
    Ok(Arc::clone(
        st.pflood_macros.get(&key).expect("pflood macro"),
    ))
}

fn get_tile(
    st: &mut State,
    seed: i64,
    sci: u8,
    tx: i64,
    tz: i64,
) -> Result<&ab_water::TileDebugSnapshot, String> {
    let key = (seed, sci, Ver::W2, tx, tz);
    if !st.tiles.contains_key(&key) {
        if !st.entries.contains_key(&(seed, sci, Ver::W2)) {
            get_entry(st, seed, sci, Ver::W2)?;
        }
        let snap = {
            let entry = st
                .entries
                .get_mut(&(seed, sci, Ver::W2))
                .expect("w2 entry present");
            let engine = entry.engine.as_mut().expect("w2 engine");
            engine.build_tile(tx as i32, tz as i32)
        };
        if st.tiles.len() >= MAX_TILES {
            while st.tiles.len() > MAX_TILES / 2 {
                if let Some(old) = st.tile_order.first().copied() {
                    st.tiles.remove(&old);
                    st.tile_order.remove(0);
                } else {
                    break;
                }
            }
        }
        st.tiles.insert(key, Box::new(snap));
        st.tile_order.push(key);
    }
    Ok(st.tiles.get(&key).expect("just inserted"))
}

fn tile_at<'a>(
    tiles: &'a HashMap<TileKey, Box<ab_water::TileDebugSnapshot>>,
    seed: i64,
    sci: u8,
    x: i64,
    z: i64,
) -> Option<&'a ab_water::TileDebugSnapshot> {
    let tx = x.div_euclid(TILE_BLOCKS);
    let tz = z.div_euclid(TILE_BLOCKS);
    tiles.get(&(seed, sci, Ver::W2, tx, tz)).map(|b| &**b)
}

fn grid_bilinear(grid: &[f32], fx: f64, fz: f64) -> f32 {
    let fx = fx.clamp(0.0, (GRID_SIDE - 1) as f64);
    let fz = fz.clamp(0.0, (GRID_SIDE - 1) as f64);
    let ix = fx.floor() as usize;
    let iz = fz.floor() as usize;
    let ix1 = (ix + 1).min(GRID_SIDE - 1);
    let iz1 = (iz + 1).min(GRID_SIDE - 1);
    let tx = (fx - ix as f64) as f32;
    let tz = (fz - iz as f64) as f32;
    let a = grid[iz * GRID_SIDE + ix];
    let b = grid[iz * GRID_SIDE + ix1];
    let c = grid[iz1 * GRID_SIDE + ix];
    let d = grid[iz1 * GRID_SIDE + ix1];
    a + (b - a) * tx + (c - a) * tz + (a - b - c + d) * tx * tz
}

fn ext_bilinear(grid: &[f32], lx: i64, lz: i64) -> f32 {
    let fx = (lx as f64 + 1.5) / CELL_BLOCKS_F;
    let fz = (lz as f64 + 1.5) / CELL_BLOCKS_F;
    let fx = fx.clamp(0.0, (EXT_SIDE - 1) as f64);
    let fz = fz.clamp(0.0, (EXT_SIDE - 1) as f64);
    let ix = fx.floor() as usize;
    let iz = fz.floor() as usize;
    let ix1 = (ix + 1).min(EXT_SIDE - 1);
    let iz1 = (iz + 1).min(EXT_SIDE - 1);
    let tx = (fx - ix as f64) as f32;
    let tz = (fz - iz as f64) as f32;
    let a = grid[iz * EXT_SIDE + ix];
    let b = grid[iz * EXT_SIDE + ix1];
    let c = grid[iz1 * EXT_SIDE + ix];
    let d = grid[iz1 * EXT_SIDE + ix1];
    a + (b - a) * tx + (c - a) * tz + (a - b - c + d) * tx * tz
}

/// Источник `(offset, calm)` из тайлов `ab_water` для `v1-dev-w2`.
struct TileFields<'a> {
    tiles: &'a HashMap<TileKey, Box<ab_water::TileDebugSnapshot>>,
    seed: i64,
    sci: u8,
    generator: &'a Generator,
    valley_factor: bool,
}

impl VolumeFieldsSource for TileFields<'_> {
    fn factor_override(&self, x: i32, z: i32) -> Option<f32> {
        if !self.valley_factor {
            return None;
        }
        let base = base_factor_at(self.generator, x, z);
        let xi = i64::from(x);
        let zi = i64::from(z);
        let d = if let Some(tile) = tile_at(self.tiles, self.seed, self.sci, xi, zi) {
            let tx = xi.div_euclid(TILE_BLOCKS);
            let tz = zi.div_euclid(TILE_BLOCKS);
            let lx = (xi - tx * TILE_BLOCKS) as usize;
            let lz = (zi - tz * TILE_BLOCKS) as usize;
            let ecx = lx / 2;
            let ecz = lz / 2;
            let ei = (ecz + 1) * EXT_SIDE + (ecx + 1);
            f64::from(tile.fresh_dist[ei])
        } else {
            f64::INFINITY
        };
        Some(valley_factor_boost(base, d))
    }

    fn offset_calm(&self, x: i32, z: i32) -> (f32, f32) {
        let Some(tile) = tile_at(self.tiles, self.seed, self.sci, i64::from(x), i64::from(z))
        else {
            return (0.0, 1.0);
        };
        let tx = i64::from(x).div_euclid(TILE_BLOCKS);
        let tz = i64::from(z).div_euclid(TILE_BLOCKS);
        let lx = (i64::from(x) - tx * TILE_BLOCKS) as usize;
        let lz = (i64::from(z) - tz * TILE_BLOCKS) as usize;
        let bi = lz * TILE_BLOCKS as usize + lx;
        let t = tile.river_block_terrain[bi];
        if t.is_finite() {
            let c = tile.river_block_calm[bi];
            let calm = if c.is_finite() { c } else { 0.0 };
            let offset = ((t - 128.0) / 128.0).clamp(-4.0, 4.0);
            return (offset, calm.clamp(0.0, 1.0));
        }
        let fx = (lx as f64 + 0.5) / CELL_BLOCKS_F;
        let fz = (lz as f64 + 0.5) / CELL_BLOCKS_F;
        let sy = f64::from(grid_bilinear(&tile.surface_grid, fx, fz));
        let c = f64::from(grid_bilinear(&tile.calm_grid, fx, fz));
        (
            (((sy - 128.0) / 128.0) as f32).clamp(-4.0, 4.0),
            (c as f32).clamp(0.0, 1.0),
        )
    }
}

struct WValleyFields<'a> {
    generator: &'a Generator,
    min_x: i32,
    min_z: i32,
    gx: usize,
    gz: usize,
    dist: Vec<f32>,
}

impl<'a> WValleyFields<'a> {
    fn build(generator: &'a Generator, x0: i32, z0: i32, n: usize) -> Self {
        let min_x = x0 - 40;
        let min_z = z0 - 40;
        let gx = ((n as i32 + 80 + 1) / 2 + 1) as usize;
        let gz = gx;
        let mut dist = vec![f32::INFINITY; gx * gz];
        let mut queue: VecDeque<usize> = VecDeque::new();
        for iz in 0..gz {
            let z = min_z + iz as i32 * 2;
            for ix in 0..gx {
                let x = min_x + ix as i32 * 2;
                let col = generator.water_column(x as f64, z as f64);
                if col.level != WaterColumn::NONE && col.level >= 63 {
                    let i = iz * gx + ix;
                    dist[i] = 0.0;
                    queue.push_back(i);
                }
            }
        }
        while let Some(i) = queue.pop_front() {
            let ix = i % gx;
            let iz = i / gx;
            let nd = dist[i] + 2.0;
            if ix > 0 {
                let ni = i - 1;
                if nd < dist[ni] {
                    dist[ni] = nd;
                    queue.push_back(ni);
                }
            }
            if ix + 1 < gx {
                let ni = i + 1;
                if nd < dist[ni] {
                    dist[ni] = nd;
                    queue.push_back(ni);
                }
            }
            if iz > 0 {
                let ni = i - gx;
                if nd < dist[ni] {
                    dist[ni] = nd;
                    queue.push_back(ni);
                }
            }
            if iz + 1 < gz {
                let ni = i + gx;
                if nd < dist[ni] {
                    dist[ni] = nd;
                    queue.push_back(ni);
                }
            }
        }
        Self {
            generator,
            min_x,
            min_z,
            gx,
            gz,
            dist,
        }
    }

    fn dist_at(&self, x: i32, z: i32) -> f64 {
        let ix = (((x - self.min_x) as f64) / 2.0)
            .round()
            .clamp(0.0, (self.gx - 1) as f64) as usize;
        let iz = (((z - self.min_z) as f64) / 2.0)
            .round()
            .clamp(0.0, (self.gz - 1) as f64) as usize;
        f64::from(self.dist[iz * self.gx + ix])
    }
}

impl VolumeFieldsSource for WValleyFields<'_> {
    fn offset_calm(&self, x: i32, z: i32) -> (f32, f32) {
        let calm = self.generator.field_column(Field::Calm, x as f64, z as f64);
        let offset = self
            .generator
            .field_column(Field::Offset, x as f64, z as f64);
        let calm = if calm.is_finite() { calm as f32 } else { 1.0 };
        let offset = if offset.is_finite() {
            offset as f32
        } else {
            0.0
        };
        (offset.clamp(-4.0, 4.0), calm.clamp(0.0, 1.0))
    }

    fn factor_override(&self, x: i32, z: i32) -> Option<f32> {
        let base = base_factor_at(self.generator, x, z);
        Some(valley_factor_boost(base, self.dist_at(x, z)))
    }
}

/// Высота и вода колонки `v1-dev-w2` (как в `bigmap` из `w2_ab_seamless`).
struct W2Column {
    surf: f32,
    /// Любая запись из `river_block_cols` (влажная или сухой override берега).
    river: Option<WaterColumn>,
    dry_override: bool,
    ocean: bool,
    wadi: bool,
    level: f64,
    bed: f64,
    kind: SurfaceKind,
    flow: FlowClass,
    body: WaterBody,
    bed_mat: BedMaterial,
    shore_mat: BedMaterial,
}

#[allow(clippy::too_many_arguments)]
fn w2_column(
    tiles: &HashMap<TileKey, Box<ab_water::TileDebugSnapshot>>,
    seed: i64,
    sci: u8,
    x: i64,
    z: i64,
) -> Result<W2Column, String> {
    let tile = tile_at(tiles, seed, sci, x, z)
        .ok_or_else(|| format!("w2_column: нет тайла для ({x}, {z})"))?;
    let tx = x.div_euclid(TILE_BLOCKS);
    let tz = z.div_euclid(TILE_BLOCKS);
    let lx = (x - tx * TILE_BLOCKS) as usize;
    let lz = (z - tz * TILE_BLOCKS) as usize;
    let bi = lz * TILE_BLOCKS as usize + lx;
    let s = (lz / 2) * TILE_CELLS + (lx / 2);
    let ocean_cell = tile.dry_h[s] < f64::from(SEA_LEVEL) && !tile.is_inland_pit[s];
    let col = tile.river_block_cols.get(&(bi as u32));
    let river_wet = col.is_some_and(|c| c.level != WaterColumn::NONE);
    let river_dry_override = col.is_some_and(|c| c.level == WaterColumn::NONE)
        && !ocean_cell
        && tile.kind[s] == SurfaceKind::River;
    let base_h = ext_bilinear(&tile.ext_terrain, lx as i64, lz as i64);
    let surf = if river_wet {
        let t = tile.river_block_terrain[bi];
        if t.is_finite() { t } else { base_h }
    } else if river_dry_override {
        let c = col.expect("checked above");
        let t = tile.river_block_terrain[bi];
        if t.is_finite() {
            t
        } else {
            f64::from(c.surface).max(f64::from(SEA_LEVEL)) as f32
        }
    } else {
        base_h
    };
    let (level, bed, kind, flow) = if river_wet {
        let c = col.expect("checked above");
        (
            f64::from(c.level),
            f64::from(c.bed),
            SurfaceKind::River,
            c.flow,
        )
    } else {
        (tile.water_lvl[s], tile.bed[s], tile.kind[s], tile.flow[s])
    };
    Ok(W2Column {
        surf,
        river: col.copied(),
        dry_override: river_dry_override,
        ocean: ocean_cell,
        wadi: tile.is_wadi[s],
        level,
        bed,
        kind,
        flow,
        body: tile.body[s],
        bed_mat: tile.bed_mat[s],
        shore_mat: tile.shore_mat[s],
    })
}

/// `BedMaterial` → тип блока дна/берега (как `hmod/src/water.rs`).
fn material_block(mat: BedMaterial, rapid: bool) -> u8 {
    match mat {
        BedMaterial::None => 0,
        BedMaterial::Sand => 4,
        BedMaterial::Gravel => 6,
        BedMaterial::Cobble => {
            if rapid {
                15
            } else {
                6
            }
        }
        BedMaterial::Clay => 16,
        BedMaterial::Mud => 17,
        BedMaterial::Moss => 18,
        BedMaterial::Tuff => 20,
        BedMaterial::Salt => 19,
        BedMaterial::Underwash => 14,
    }
}

fn is_rapid_flow(flow: FlowClass) -> bool {
    matches!(
        flow,
        FlowClass::Rapid | FlowClass::Cascade | FlowClass::FallTop | FlowClass::Plunge
    )
}

fn water_type(kind: SurfaceKind, flow: FlowClass) -> u8 {
    if is_rapid_flow(flow) {
        9
    } else if matches!(kind, SurfaceKind::River | SurfaceKind::DeferredWater) {
        7
    } else {
        8
    }
}

fn smoothstep01(t: f64) -> f64 {
    let t = t.clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

fn valley_factor_boost(base_factor: f32, d_blocks: f64) -> f32 {
    if !d_blocks.is_finite() || d_blocks >= 38.0 {
        return base_factor;
    }
    let w = 1.0 - smoothstep01((d_blocks - 6.0) / 32.0);
    let target = 6.0_f64;
    let boosted = f64::from(base_factor) + (target - f64::from(base_factor)) * w;
    base_factor.max(boosted as f32)
}

fn base_factor_at(g: &Generator, x: i32, z: i32) -> f32 {
    let v = g.field_column(Field::Factor, x as f64, z as f64);
    if v.is_finite() {
        (v as f32).clamp(0.0, 16.0)
    } else {
        0.0
    }
}

fn lerp_f64(a: f64, b: f64, t: f64) -> f64 {
    a + (b - a) * t
}

// ---------------------------------------------------------------------------
// Вариант 2: elastic snap + односторонний 3D-шум
// ---------------------------------------------------------------------------

/// Грубая билинейная сетка сухой поверхности `S0` (шаг 4 блока).
struct S0Grid {
    x0: f64,
    z0: f64,
    step: f64,
    nx: usize,
    nz: usize,
    data: Vec<f32>,
}

impl S0Grid {
    fn build(g: &Generator, min_x: f64, max_x: f64, min_z: f64, max_z: f64) -> Self {
        Self::build_step(g, min_x, max_x, min_z, max_z, 4.0)
    }

    fn build_step(
        g: &Generator,
        min_x: f64,
        max_x: f64,
        min_z: f64,
        max_z: f64,
        step: f64,
    ) -> Self {
        let nx = (((max_x - min_x) / step).ceil() as usize + 1).max(2);
        let nz = (((max_z - min_z) / step).ceil() as usize + 1).max(2);
        let mut data = vec![63.0_f32; nx * nz];
        for iz in 0..nz {
            let wz = min_z + iz as f64 * step;
            for ix in 0..nx {
                let wx = min_x + ix as f64 * step;
                let h = g.dry_surface_at(wx, wz).ok().flatten().unwrap_or(63.0);
                data[iz * nx + ix] = h as f32;
            }
        }
        Self {
            x0: min_x,
            z0: min_z,
            step,
            nx,
            nz,
            data,
        }
    }

    fn sample(&self, x: f64, z: f64) -> f64 {
        let fx = ((x - self.x0) / self.step).clamp(0.0, (self.nx - 1) as f64);
        let fz = ((z - self.z0) / self.step).clamp(0.0, (self.nz - 1) as f64);
        let ix = fx.floor() as usize;
        let iz = fz.floor() as usize;
        let ix1 = (ix + 1).min(self.nx - 1);
        let iz1 = (iz + 1).min(self.nz - 1);
        let tx = fx - ix as f64;
        let tz = fz - iz as f64;
        let a = f64::from(self.data[iz * self.nx + ix]);
        let b = f64::from(self.data[iz * self.nx + ix1]);
        let c = f64::from(self.data[iz1 * self.nx + ix]);
        let d = f64::from(self.data[iz1 * self.nx + ix1]);
        a + (b - a) * tx + (c - a) * tz + (a - b - c + d) * tx * tz
    }
}

struct RawChain {
    orig: Vec<(f64, f64)>,
    halfs: Vec<f64>,
    depths: Vec<f64>,
    is_source: bool,
    is_mouth: bool,
}

struct ElasticSeg {
    ax: f64,
    az: f64,
    bx: f64,
    bz: f64,
    level_a: f64,
    level_b: f64,
    half_a: f64,
    half_b: f64,
    depth_a: f64,
    depth_b: f64,
    slope: f64,
    guard_step: bool,
    source_first: bool,
}

/// Кэш высоты сухой поверхности `S0` на сетке 8×8 блоков (центры клеток).
struct S0CellCache<'a> {
    g: &'a Generator,
    h: HashMap<(i32, i32), f64>,
}

impl<'a> S0CellCache<'a> {
    fn new(g: &'a Generator) -> Self {
        Self {
            g,
            h: HashMap::new(),
        }
    }

    fn cell_h(&mut self, gx: i32, gz: i32) -> f64 {
        if let Some(&v) = self.h.get(&(gx, gz)) {
            return v;
        }
        let wx = gx as f64 * 8.0 + 4.0;
        let wz = gz as f64 * 8.0 + 4.0;
        let v = self.g.dry_surface_at(wx, wz).ok().flatten().unwrap_or(63.0);
        self.h.insert((gx, gz), v);
        v
    }

    fn s0_at(&mut self, x: f64, z: f64) -> f64 {
        let fx = x / 8.0 - 0.5;
        let fz = z / 8.0 - 0.5;
        let gx0 = fx.floor() as i32;
        let gz0 = fz.floor() as i32;
        let tx = fx - gx0 as f64;
        let tz = fz - gz0 as f64;
        let a = self.cell_h(gx0, gz0);
        let b = self.cell_h(gx0 + 1, gz0);
        let c = self.cell_h(gx0, gz0 + 1);
        let d = self.cell_h(gx0 + 1, gz0 + 1);
        a + (b - a) * tx + (c - a) * tz + (a - b - c + d) * tx * tz
    }
}

#[derive(Clone, Copy)]
struct AStarNode {
    f: f64,
    g: f64,
    gx: i32,
    gz: i32,
}

impl PartialEq for AStarNode {
    fn eq(&self, other: &Self) -> bool {
        self.f == other.f && self.gx == other.gx && self.gz == other.gz
    }
}

impl Eq for AStarNode {}

impl Ord for AStarNode {
    fn cmp(&self, other: &Self) -> Ordering {
        other
            .f
            .total_cmp(&self.f)
            .then_with(|| self.gx.cmp(&other.gx))
            .then_with(|| self.gz.cmp(&other.gz))
    }
}

impl PartialOrd for AStarNode {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

const ASTAR_DIRS8: [(i32, i32); 8] = [
    (-1, -1),
    (0, -1),
    (1, -1),
    (-1, 0),
    (1, 0),
    (-1, 1),
    (0, 1),
    (1, 1),
];

fn dist_to_polyline_pts(x: f64, z: f64, pts: &[(f64, f64)]) -> f64 {
    let mut best = f64::INFINITY;
    for &(px, pz) in pts {
        let d = ((x - px).powi(2) + (z - pz).powi(2)).sqrt();
        if d < best {
            best = d;
        }
    }
    best
}

fn astar_route(
    cache: &mut S0CellCache<'_>,
    orig: &[(f64, f64)],
    meander_seed: u64,
) -> Option<Vec<(f64, f64)>> {
    const CORRIDOR: f64 = 160.0;
    const MAX_EXPANSIONS: usize = 40_000;
    if orig.len() < 2 {
        return None;
    }
    let sgx = (orig[0].0 / 8.0).floor() as i32;
    let sgz = (orig[0].1 / 8.0).floor() as i32;
    let ggx = (orig[orig.len() - 1].0 / 8.0).floor() as i32;
    let ggz = (orig[orig.len() - 1].1 / 8.0).floor() as i32;
    let start = (sgx, sgz);
    let goal = (ggx, ggz);
    let h_start = cache.cell_h(sgx, sgz);
    let goal_h = cache.cell_h(ggx, ggz);
    let goal_high = goal_h > SEA_LEVEL as f64 + 4.0;
    let sea = SEA_LEVEL as f64;

    let mut open: BinaryHeap<AStarNode> = BinaryHeap::new();
    let mut g_score: HashMap<(i32, i32), f64> = HashMap::new();
    let mut came_from: HashMap<(i32, i32), (i32, i32)> = HashMap::new();
    g_score.insert(start, 0.0);
    open.push(AStarNode {
        f: 0.5 * (((sgx - ggx) as f64).hypot((sgz - ggz) as f64)),
        g: 0.0,
        gx: sgx,
        gz: sgz,
    });

    let mut expansions = 0usize;
    let mut reached = false;
    while let Some(cur) = open.pop() {
        if cur.g
            > g_score
                .get(&(cur.gx, cur.gz))
                .copied()
                .unwrap_or(f64::INFINITY)
                + 1e-9
        {
            continue;
        }
        if (cur.gx, cur.gz) == goal {
            reached = true;
            break;
        }
        expansions += 1;
        if expansions > MAX_EXPANSIONS {
            break;
        }
        let hu = cache.cell_h(cur.gx, cur.gz);
        for (dx, dz) in ASTAR_DIRS8 {
            let vx = cur.gx + dx;
            let vz = cur.gz + dz;
            let vcx = vx as f64 * 8.0 + 4.0;
            let vcz = vz as f64 * 8.0 + 4.0;
            let dist_orig = dist_to_polyline_pts(vcx, vcz, orig);
            if dist_orig > CORRIDOR {
                continue;
            }
            let hv = cache.cell_h(vx, vz);
            let is_goal = (vx, vz) == goal;
            if hv < sea && !is_goal && goal_high {
                continue;
            }
            let step_len = if dx != 0 && dz != 0 {
                2.0_f64.sqrt()
            } else {
                1.0_f64
            };
            let climb = (hv - hu).max(0.0) * 18.0;
            let over = (hv - h_start).max(0.0);
            let over_cost = 12.0 * over + 0.8 * over * over.min(30.0);
            let elev_cost = 0.55 * (hv - sea).max(0.0);
            let guide_cost = 0.005 * dist_orig;
            let mut meander = 0.0;
            if (hv - hu).abs() < 1.0 {
                meander = 0.25
                    * (fbm2_unit(meander_seed, vcx / 48.0, vcz / 48.0, 1.0, 2, 0.5)
                        .clamp(-1.0, 1.0)
                        + 1.0);
            }
            let cost = climb
                + over_cost
                + elev_cost
                + guide_cost
                + meander
                + 0.01 * step_len
                + if hv < sea && !is_goal { 0.05 } else { 0.0 };
            let ng = cur.g + cost;
            let key = (vx, vz);
            if ng < g_score.get(&key).copied().unwrap_or(f64::INFINITY) - 1e-9 {
                g_score.insert(key, ng);
                came_from.insert(key, (cur.gx, cur.gz));
                let h = 0.5 * (((vx - ggx) as f64).hypot((vz - ggz) as f64));
                open.push(AStarNode {
                    f: ng + h,
                    g: ng,
                    gx: vx,
                    gz: vz,
                });
            }
        }
    }
    if !reached {
        return None;
    }
    let mut cells = Vec::new();
    let mut cur = goal;
    cells.push(cur);
    while cur != start {
        let Some(&prev) = came_from.get(&cur) else {
            return None;
        };
        cur = prev;
        cells.push(cur);
    }
    cells.reverse();
    let mut pts: Vec<(f64, f64)> = cells
        .into_iter()
        .map(|(gx, gz)| (gx as f64 * 8.0 + 4.0, gz as f64 * 8.0 + 4.0))
        .collect();
    if let Some(first) = pts.first_mut() {
        *first = orig[0];
    }
    if let Some(last) = pts.last_mut() {
        *last = orig[orig.len() - 1];
    }
    Some(pts)
}

fn route_chain_astar(cache: &mut S0CellCache<'_>, ch: &mut RawChain, meander_seed: u64) {
    let orig_m = ch.orig.len();
    if orig_m < 3 {
        return;
    }
    let orig_halfs = ch.halfs.clone();
    let orig_depths = ch.depths.clone();
    let Some(mut path) = astar_route(cache, &ch.orig, meander_seed) else {
        return;
    };

    // Рельефно-бережное сглаживание: принимаем сдвиг, только если не выше +1.5.
    for _ in 0..3 {
        let old = path.clone();
        for k in 1..path.len().saturating_sub(1) {
            let cand = (
                old[k].0 * 0.65 + 0.35 * 0.5 * (old[k - 1].0 + old[k + 1].0),
                old[k].1 * 0.65 + 0.35 * 0.5 * (old[k - 1].1 + old[k + 1].1),
            );
            let cur_h = cache.s0_at(old[k].0, old[k].1);
            if cache.s0_at(cand.0, cand.1) <= cur_h + 1.5 {
                path[k] = cand;
            } else {
                path[k] = old[k];
            }
        }
    }

    // Ресэмплирование каждые 6 блоков.
    let mut seg_len = Vec::with_capacity(path.len().saturating_sub(1));
    let mut total = 0.0;
    for w in path.windows(2) {
        let l = ((w[1].0 - w[0].0).powi(2) + (w[1].1 - w[0].1).powi(2)).sqrt();
        seg_len.push(l);
        total += l;
    }
    if total < 1e-6 {
        return;
    }
    let m = ((total / 6.0).round() as usize + 1).max(3);
    let mut new_orig = Vec::with_capacity(m);
    let mut new_halfs = Vec::with_capacity(m);
    let mut new_depths = Vec::with_capacity(m);
    let mut si = 0usize;
    let mut acc = 0.0;
    for i in 0..m {
        let s = total * i as f64 / (m - 1) as f64;
        while si + 1 < seg_len.len() && s > acc + seg_len[si] {
            acc += seg_len[si];
            si += 1;
        }
        let l = seg_len.get(si).copied().unwrap_or(0.0);
        let t = if l > 1e-9 {
            ((s - acc) / l).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let a = path[si];
        let b = path.get(si + 1).copied().unwrap_or(a);
        new_orig.push((lerp_f64(a.0, b.0, t), lerp_f64(a.1, b.1, t)));
        let f = i as f64 / (m - 1) as f64;
        let fi = f * (orig_m - 1) as f64;
        let lo = (fi.floor() as usize).min(orig_m - 1);
        let hi = (lo + 1).min(orig_m - 1);
        let ft = fi - lo as f64;
        new_halfs.push(lerp_f64(orig_halfs[lo], orig_halfs[hi], ft));
        new_depths.push(lerp_f64(orig_depths[lo], orig_depths[hi], ft));
    }
    ch.orig = new_orig;
    ch.halfs = new_halfs;
    ch.depths = new_depths;
}

/// Макро-цепочки рек (`plates_near` + `drainage_network`), пересекающие окно
/// `[x0..x0+n, z0..z0+n]` (с запасом 80 блоков).
fn collect_raw_chains(g: &Generator, x0: i32, z0: i32, n: usize) -> Vec<RawChain> {
    let l = g.params().block.l_blocks;
    let shift = g.spawn_shift();
    let to_world = |p: Vec2| -> (f64, f64) { ((p.x - shift.x) * l, (p.z - shift.z) * l) };
    let x0f = x0 as f64;
    let z0f = z0 as f64;
    let x1f = (x0 + n as i32) as f64;
    let z1f = (z0 + n as i32) as f64;

    let cxw = 0.5 * (x0f + x1f);
    let czw = 0.5 * (z0f + z1f);
    let half_diag = 0.5 * ((n as f64).powi(2) + (n as f64).powi(2)).sqrt();
    let radius_blocks = half_diag + 220.0;
    let radius_l = radius_blocks / l + max_query_radius_l(g.params()) + 1.0;
    let center_l = g.macro_point(cxw, czw);
    let mut plates = plates_near(center_l, radius_l, g.seed(), g.params());
    plates.sort_by_key(|p| p.id);

    let win_min_x = x0f - 80.0;
    let win_max_x = x1f + 80.0;
    let win_min_z = z0f - 80.0;
    let win_max_z = z1f + 80.0;

    let mut raw_chains: Vec<RawChain> = Vec::new();
    for plate in &plates {
        let Ok(net) = g.drainage_network(plate) else {
            continue;
        };
        let channels = net.channels();
        let reaches = channels.reaches();
        let mouth_nodes: HashSet<usize> = reaches.iter().map(|r| r.mouth_node).collect();
        for ri in 0..reaches.len() {
            let reach = &reaches[ri];
            if reach.kind != ReachKind::Channel {
                continue;
            }
            let segs = channels.reach_segments(ri);
            if segs.is_empty() {
                continue;
            }
            let mut raws: Vec<(f64, f64, f64, f64, f64, f64, f64, f64)> = Vec::new();
            let mut total_len = 0.0_f64;
            let (mut min_x, mut max_x) = (f64::INFINITY, f64::NEG_INFINITY);
            let (mut min_z, mut max_z) = (f64::INFINITY, f64::NEG_INFINITY);
            for seg in segs {
                let (ax, az) = to_world(seg.a.point);
                let (bx, bz) = to_world(seg.b.point);
                let len = ((bx - ax).powi(2) + (bz - az).powi(2)).sqrt();
                if len < 1e-6 {
                    continue;
                }
                let ha = (0.5 * seg.a.core_l * l).clamp(1.5, 16.0);
                let hb = (0.5 * seg.b.core_l * l).clamp(1.5, 16.0);
                let da = seg.a.depth_blocks.clamp(1.5, 4.5);
                let db = seg.b.depth_blocks.clamp(1.5, 4.5);
                min_x = min_x.min(ax).min(bx);
                max_x = max_x.max(ax).max(bx);
                min_z = min_z.min(az).min(bz);
                max_z = max_z.max(az).max(bz);
                total_len += len;
                raws.push((ax, az, bx, bz, ha, hb, da, db));
            }
            if total_len < 12.0 || raws.is_empty() {
                continue;
            }
            if max_x + 80.0 < win_min_x
                || min_x - 80.0 > win_max_x
                || max_z + 80.0 < win_min_z
                || min_z - 80.0 > win_max_z
            {
                continue;
            }
            let step = 6.0;
            let m = ((total_len / step).round() as usize + 1).max(3);
            let mut orig = Vec::with_capacity(m);
            let mut halfs = Vec::with_capacity(m);
            let mut depths = Vec::with_capacity(m);
            let mut seg_idx = 0usize;
            let mut seg_start = 0.0_f64;
            for i in 0..m {
                let s = total_len * i as f64 / (m - 1) as f64;
                while seg_idx + 1 < raws.len() {
                    let r = raws[seg_idx];
                    let len = ((r.2 - r.0).powi(2) + (r.3 - r.1).powi(2)).sqrt();
                    if s <= seg_start + len {
                        break;
                    }
                    seg_start += len;
                    seg_idx += 1;
                }
                let r = raws[seg_idx];
                let len = ((r.2 - r.0).powi(2) + (r.3 - r.1).powi(2)).sqrt();
                let t = if len > 1e-9 {
                    ((s - seg_start) / len).clamp(0.0, 1.0)
                } else {
                    0.0
                };
                orig.push((lerp_f64(r.0, r.2, t), lerp_f64(r.1, r.3, t)));
                halfs.push(lerp_f64(r.4, r.5, t));
                depths.push(lerp_f64(r.6, r.7, t));
            }
            raw_chains.push(RawChain {
                orig,
                halfs,
                depths,
                is_source: !mouth_nodes.contains(&reach.source_node),
                is_mouth: matches!(reach.end, ReachEnd::Sea | ReachEnd::Confluence),
            });
        }
    }
    raw_chains
}

/// Локальное поле `ver = elastic` для окна: русло + долина + односторонний 3D-шум.
struct ElasticField {
    ox: i32,
    oz: i32,
    w: usize,
    h: usize,
    offset: Vec<f32>,
    calm: Vec<f32>,
    neg_scale: Vec<f32>,
    floor_y: Vec<f32>,
    sy: Vec<f32>,
    cols: Vec<Option<WaterColumn>>,
    d_wet: Vec<f32>,
    valley_factor: bool,
    fx0: i32,
    fz0: i32,
    fnx: usize,
    fnz: usize,
    factor_grid: Vec<f32>,
}

impl ElasticField {
    fn new(ox: i32, oz: i32, w: usize, h: usize, valley_factor: bool) -> Self {
        Self {
            ox,
            oz,
            w,
            h,
            offset: vec![0.0; w * h],
            calm: vec![1.0; w * h],
            neg_scale: vec![1.0; w * h],
            floor_y: vec![f32::NAN; w * h],
            sy: vec![63.0; w * h],
            cols: vec![None; w * h],
            d_wet: vec![f32::INFINITY; w * h],
            valley_factor,
            fx0: 0,
            fz0: 0,
            fnx: 0,
            fnz: 0,
            factor_grid: Vec::new(),
        }
    }

    fn factor_at(&self, x: i32, z: i32) -> f32 {
        if self.factor_grid.is_empty() {
            return 0.0;
        }
        let ix = ((x - self.fx0) / 4).clamp(0, self.fnx as i32 - 1) as usize;
        let iz = ((z - self.fz0) / 4).clamp(0, self.fnz as i32 - 1) as usize;
        self.factor_grid[iz * self.fnx + ix]
    }

    fn idx(&self, x: i32, z: i32) -> Option<usize> {
        let ix = x - self.ox;
        let iz = z - self.oz;
        if ix < 0 || iz < 0 {
            return None;
        }
        let (ix, iz) = (ix as usize, iz as usize);
        if ix >= self.w || iz >= self.h {
            return None;
        }
        Some(iz * self.w + ix)
    }

    fn sy_at(&self, x: i32, z: i32) -> f32 {
        self.idx(x, z).map(|i| self.sy[i]).unwrap_or(63.0)
    }

    fn col_at(&self, x: i32, z: i32) -> Option<WaterColumn> {
        self.idx(x, z).and_then(|i| self.cols[i])
    }

    fn build_with_router(
        g: &Generator,
        seed: i64,
        x0: i32,
        z0: i32,
        n: usize,
        use_astar: bool,
        valley_factor: bool,
    ) -> Result<Self, String> {
        const PAD: i32 = 8;
        let ox = x0 - PAD;
        let oz = z0 - PAD;
        let w = n + PAD as usize * 2;
        let h = n + PAD as usize * 2;
        let mut f = Self::new(ox, oz, w, h, valley_factor);
        if valley_factor {
            f.fx0 = ox.div_euclid(4) * 4;
            f.fz0 = oz.div_euclid(4) * 4;
            let fx1 = (ox + w as i32 - 1).div_euclid(4) * 4 + 4;
            let fz1 = (oz + h as i32 - 1).div_euclid(4) * 4 + 4;
            f.fnx = ((fx1 - f.fx0) / 4 + 1) as usize;
            f.fnz = ((fz1 - f.fz0) / 4 + 1) as usize;
            f.factor_grid = Vec::with_capacity(f.fnx * f.fnz);
            for iz in 0..f.fnz {
                let z = f.fz0 + iz as i32 * 4;
                for ix in 0..f.fnx {
                    let x = f.fx0 + ix as i32 * 4;
                    f.factor_grid.push(base_factor_at(g, x, z));
                }
            }
        }
        let mut raw_chains = collect_raw_chains(g, x0, z0, n);

        // 3. Сетка `S0` (обязательна для высот суши и релаксации русла).
        if use_astar {
            let meander_seed = subseed(seed as u64, "water.river.astar");
            let mut cache = S0CellCache::new(g);
            for ch in &mut raw_chains {
                route_chain_astar(&mut cache, ch, meander_seed);
            }
        }
        let (mut bmin_x, mut bmax_x) = (ox as f64 - 8.0, (ox + w as i32) as f64 + 8.0);
        let (mut bmin_z, mut bmax_z) = (oz as f64 - 8.0, (oz + h as i32) as f64 + 8.0);
        for ch in &raw_chains {
            for &(px, pz) in &ch.orig {
                bmin_x = bmin_x.min(px - 90.0);
                bmax_x = bmax_x.max(px + 90.0);
                bmin_z = bmin_z.min(pz - 90.0);
                bmax_z = bmax_z.max(pz + 90.0);
            }
        }
        let s0 = S0Grid::build(g, bmin_x, bmax_x, bmin_z, bmax_z);

        // 2. Упругая релаксация линий вниз по склону и уровни воды.
        let mut segs: Vec<ElasticSeg> = Vec::new();
        for ch in &raw_chains {
            let m = ch.orig.len();
            let mut pts = ch.orig.clone();
            let mut halfs = ch.halfs.clone();
            let depths = ch.depths.clone();
            let mut levels = vec![63.0_f64; m];
            let step: f64 = 6.0;
            if !use_astar && m >= 3 {
                for _ in 0..12 {
                    for k in 1..m - 1 {
                        let (x, z) = pts[k];
                        let h1 = 8.0;
                        let mut gx = (s0.sample(x + h1, z) - s0.sample(x - h1, z)) / (2.0 * h1);
                        let mut gz = (s0.sample(x, z + h1) - s0.sample(x, z - h1)) / (2.0 * h1);
                        let h2 = 18.0;
                        gx += 0.5 * (s0.sample(x + h2, z) - s0.sample(x - h2, z)) / (2.0 * h2);
                        gz += 0.5 * (s0.sample(x, z + h2) - s0.sample(x, z - h2)) / (2.0 * h2);
                        let gn = (gx * gx + gz * gz).sqrt();
                        let mag = gn.min(0.8) * 4.5;
                        let down = (-gx / (gn + 0.15) * mag, -gz / (gn + 0.15) * mag);
                        let sx = 0.5 * (pts[k - 1].0 + pts[k + 1].0) - x;
                        let sz = 0.5 * (pts[k - 1].1 + pts[k + 1].1) - z;
                        let spring = (sx * 0.42, sz * 0.42);
                        let taper = (k.min(m - 1 - k) as f64 / 4.0).clamp(0.0, 1.0);
                        if taper <= 0.0 {
                            continue;
                        }
                        let max_shift = 48.0 * taper;
                        let (oxp, ozp) = ch.orig[k];
                        let mut cand = (
                            x + (down.0 + spring.0) * taper,
                            z + (down.1 + spring.1) * taper,
                        );
                        let (ddx, ddz) = (cand.0 - oxp, cand.1 - ozp);
                        let dist = (ddx * ddx + ddz * ddz).sqrt();
                        if dist > max_shift {
                            cand = (oxp + ddx / dist * max_shift, ozp + ddz / dist * max_shift);
                        }
                        let cur_h = s0.sample(x, z);
                        if s0.sample(cand.0, cand.1) <= cur_h + 1.2 {
                            pts[k] = cand;
                        } else {
                            let mut c2 = (x + spring.0 * 0.3 * taper, z + spring.1 * 0.3 * taper);
                            let (ddx, ddz) = (c2.0 - oxp, c2.1 - ozp);
                            let dist = (ddx * ddx + ddz * ddz).sqrt();
                            if dist > max_shift {
                                c2 = (oxp + ddx / dist * max_shift, ozp + ddz / dist * max_shift);
                            }
                            pts[k] = c2;
                        }
                    }
                }
                for _ in 0..2 {
                    let old = pts.clone();
                    for k in 1..m - 1 {
                        pts[k] = (
                            old[k].0 * 0.7 + 0.15 * (old[k - 1].0 + old[k + 1].0),
                            old[k].1 * 0.7 + 0.15 * (old[k - 1].1 + old[k + 1].1),
                        );
                    }
                }
            }

            // Монотонный уровень воды вдоль русла.
            for k in 0..m {
                let (x, z) = pts[k];
                let (tx, tz) = if k == 0 {
                    (pts[1].0 - x, pts[1].1 - z)
                } else if k + 1 == m {
                    (x - pts[k - 1].0, z - pts[k - 1].1)
                } else {
                    (pts[k + 1].0 - pts[k - 1].0, pts[k + 1].1 - pts[k - 1].1)
                };
                let tl = (tx * tx + tz * tz).sqrt().max(1e-6);
                let (nx, nz) = (-tz / tl, tx / tl);
                let hw = halfs[k];
                let c = s0.sample(x, z);
                let ls = s0.sample(x + nx * hw, z + nz * hw);
                let rs = s0.sample(x - nx * hw, z - nz * hw);
                levels[k] = (c.min(ls).min(rs) - 0.5).max(f64::from(SEA_LEVEL));
            }
            {
                let old = levels.clone();
                for k in 0..m {
                    let lo = k.saturating_sub(2);
                    let hi = (k + 2).min(m - 1);
                    let mut sum = 0.0;
                    let mut cnt = 0.0;
                    for v in &old[lo..=hi] {
                        sum += *v;
                        cnt += 1.0;
                    }
                    levels[k] = sum / cnt;
                }
            }
            if ch.is_source {
                for k in 0..m.min(5) {
                    let s = smoothstep01(k as f64 / 5.0);
                    halfs[k] *= 0.25 + 0.75 * s;
                }
            }
            for k in 1..m {
                levels[k] = levels[k].min(levels[k - 1]);
            }
            if ch.is_mouth && m >= 2 && levels[m - 1] < 64.0 {
                let ntail = (((24.0 / step).ceil() as usize) + 1).min(m);
                for j in 0..ntail {
                    let k = m - 1 - j;
                    let t = j as f64 / (ntail - 1).max(1) as f64;
                    levels[k] = 63.0 + (levels[k] - 63.0) * t;
                }
            }
            for k in 0..m - 1 {
                let a = pts[k];
                let b = pts[k + 1];
                let len = ((b.0 - a.0).powi(2) + (b.1 - a.1).powi(2)).sqrt();
                if len < 1e-6 {
                    continue;
                }
                let diff = (levels[k] - levels[k + 1]).abs();
                let slope = diff / len;
                segs.push(ElasticSeg {
                    ax: a.0,
                    az: a.1,
                    bx: b.0,
                    bz: b.1,
                    level_a: levels[k],
                    level_b: levels[k + 1],
                    half_a: halfs[k],
                    half_b: halfs[k + 1],
                    depth_a: depths[k],
                    depth_b: depths[k + 1],
                    slope,
                    guard_step: diff >= 0.7 || slope >= 0.08,
                    source_first: ch.is_source && k == 0,
                });
            }
        }

        // 4. Поля по блокам расширенного окна (включая сушу по умолчанию).
        for iz in 0..h {
            let wz = oz + iz as i32;
            for ix in 0..w {
                let wx = ox + ix as i32;
                let i = iz * w + ix;
                let sy0 = s0.sample(wx as f64, wz as f64);
                f.sy[i] = sy0 as f32;
                f.offset[i] = (((sy0 - 128.0) / 128.0) as f32).clamp(-4.0, 4.0);
            }
        }
        if segs.is_empty() {
            return Ok(f);
        }
        let mut buckets: HashMap<(i32, i32), Vec<usize>> = HashMap::new();
        const BUCKET: f64 = 16.0;
        const BMARGIN: f64 = 52.0;
        for (si, sg) in segs.iter().enumerate() {
            let bx0 = ((sg.ax.min(sg.bx) - BMARGIN) / BUCKET).floor() as i32;
            let bx1 = ((sg.ax.max(sg.bx) + BMARGIN) / BUCKET).floor() as i32;
            let bz0 = ((sg.az.min(sg.bz) - BMARGIN) / BUCKET).floor() as i32;
            let bz1 = ((sg.az.max(sg.bz) + BMARGIN) / BUCKET).floor() as i32;
            for bz in bz0..=bz1 {
                for bx in bx0..=bx1 {
                    buckets.entry((bx, bz)).or_default().push(si);
                }
            }
        }
        let edge_seed = subseed(seed as u64, "water.river.edge");
        let bed_seed = subseed(seed as u64, "water.river.bed");

        for iz in 0..h {
            let wz = oz + iz as i32;
            let pz = wz as f64;
            for ix in 0..w {
                let wx = ox + ix as i32;
                let px = wx as f64;
                let i = iz * w + ix;
                let bx = (px / BUCKET).floor() as i32;
                let bz = (pz / BUCKET).floor() as i32;
                let mut best: Option<(f64, usize, f64)> = None;
                for dbz in -2..=2 {
                    for dbx in -2..=2 {
                        let Some(list) = buckets.get(&(bx + dbx, bz + dbz)) else {
                            continue;
                        };
                        for &si in list {
                            let sg = &segs[si];
                            let dx = sg.bx - sg.ax;
                            let dz = sg.bz - sg.az;
                            let len2 = dx * dx + dz * dz;
                            if len2 < 1e-12 {
                                continue;
                            }
                            let t_raw = ((px - sg.ax) * dx + (pz - sg.az) * dz) / len2;
                            let t = t_raw.clamp(0.0, 1.0);
                            let qx = sg.ax + dx * t;
                            let qz = sg.az + dz * t;
                            let mut d = ((px - qx).powi(2) + (pz - qz).powi(2)).sqrt();
                            if sg.source_first && t_raw < 0.0 {
                                let behind = -t_raw * len2.sqrt();
                                if behind > 3.0 {
                                    continue;
                                }
                                let da = ((px - sg.ax).powi(2) + (pz - sg.az).powi(2)).sqrt();
                                d = da + behind * 4.0;
                            }
                            if best.is_none_or(|(bd, _, _)| d < bd) {
                                best = Some((d, si, t));
                            }
                        }
                    }
                }
                let Some((d_abs, si, t)) = best else {
                    continue;
                };
                let sg = &segs[si];
                let lvl = lerp_f64(sg.level_a, sg.level_b, t);
                let half_w = lerp_f64(sg.half_a, sg.half_b, t);
                let depth_b = lerp_f64(sg.depth_a, sg.depth_b, t);
                let amp = 1.4_f64.min(0.22 * half_w);
                let edge_n =
                    fbm2_unit(edge_seed, px / 16.0, pz / 16.0, 1.0, 2, 0.5).clamp(-1.0, 1.0);
                let edge_delta = amp * 0.5 * edge_n;
                let half_eff = (half_w + edge_delta).max(1.2);
                let bank_level = if sg.guard_step { lvl } else { lvl - 1.0 };
                if d_abs <= half_eff {
                    let shape = (1.0 - (d_abs / half_eff).powi(2)).max(0.35);
                    let bed_noise =
                        fbm2_unit(bed_seed, px / 12.0, pz / 12.0, 1.0, 2, 0.5).clamp(-1.0, 1.0);
                    let bed = (lvl - (depth_b * shape + bed_noise).clamp(1.0, 4.5)).min(lvl - 1.0);
                    let flow = if sg.slope >= 0.14 {
                        FlowClass::Rapid
                    } else if sg.slope >= 0.07 {
                        FlowClass::Riffle
                    } else {
                        FlowClass::Calm
                    };
                    let (bed_mat, shore_mat) = if flow == FlowClass::Calm {
                        (BedMaterial::Sand, BedMaterial::Sand)
                    } else {
                        (BedMaterial::Gravel, BedMaterial::Gravel)
                    };
                    f.offset[i] = (((bed - 128.0) / 128.0) as f32).clamp(-4.0, 4.0);
                    f.calm[i] = 0.0;
                    f.neg_scale[i] = 0.0;
                    f.floor_y[i] = f32::NAN;
                    f.sy[i] = bed as f32;
                    f.d_wet[i] = 0.0;
                    f.cols[i] = Some(WaterColumn {
                        level: lvl.round() as i32,
                        bed: bed.floor() as i32,
                        surface: bed.round() as i32,
                        kind: SurfaceKind::River,
                        body: WaterBody::River,
                        flow,
                        bed_mat,
                        shore_mat,
                        shore_level: bank_level.clamp(0.0, u16::MAX as f64) as u16,
                        ..WaterColumn::default()
                    });
                } else {
                    let d_wet = d_abs - half_eff;
                    if d_wet <= 40.0 {
                        f.d_wet[i] = d_wet as f32;
                    }
                    if d_wet > 26.0 {
                        continue;
                    }
                    let s0v = s0.sample(px, pz);
                    let sy = if d_wet <= 2.0 {
                        s0v.min(bank_level + 0.3 * d_wet).max(bank_level)
                    } else {
                        let slope_v = if lvl > 100.0 { 1.1 } else { 0.65 };
                        let valley_tgt = bank_level + slope_v * (d_wet - 2.0);
                        let wv = 1.0 - smoothstep01((d_wet - 2.0) / 18.0);
                        let blended = lerp_f64(s0v, valley_tgt, wv);
                        let mut cut = s0v.min(blended);
                        if d_wet <= 4.0 {
                            cut = cut.max(bank_level);
                        }
                        cut
                    };
                    let calm = if f.valley_factor {
                        smoothstep01((d_wet - 2.0) / 8.0)
                    } else {
                        smoothstep01((d_wet - 2.0) / 14.0)
                    };
                    let neg = smoothstep01((d_wet - 6.0) / 20.0);
                    f.offset[i] = (((sy - 128.0) / 128.0) as f32).clamp(-4.0, 4.0);
                    f.calm[i] = calm as f32;
                    f.neg_scale[i] = neg as f32;
                    f.floor_y[i] = if d_wet <= 3.0 {
                        bank_level as f32
                    } else {
                        f32::NAN
                    };
                    f.sy[i] = sy as f32;
                    if d_wet <= 3.0 {
                        let shore_mat = if sg.slope >= 0.07 {
                            BedMaterial::Gravel
                        } else {
                            BedMaterial::Sand
                        };
                        f.cols[i] = Some(WaterColumn {
                            level: WaterColumn::NONE,
                            bed: WaterColumn::NONE,
                            surface: sy.round() as i32,
                            kind: SurfaceKind::Land,
                            body: WaterBody::Land,
                            flow: FlowClass::Calm,
                            bed_mat: BedMaterial::None,
                            shore_mat,
                            shore_level: bank_level.clamp(0.0, u16::MAX as f64) as u16,
                            ..WaterColumn::default()
                        });
                    }
                }
            }
        }
        Ok(f)
    }
}

impl VolumeFieldsSource for ElasticField {
    fn factor_override(&self, x: i32, z: i32) -> Option<f32> {
        if !self.valley_factor {
            return None;
        }
        let base = self.factor_at(x, z);
        let d = self
            .idx(x, z)
            .map(|i| f64::from(self.d_wet[i]))
            .unwrap_or(f64::INFINITY);
        Some(valley_factor_boost(base, d))
    }

    fn offset_calm(&self, x: i32, z: i32) -> (f32, f32) {
        match self.idx(x, z) {
            Some(i) => (self.offset[i], self.calm[i]),
            None => (0.0, 1.0),
        }
    }

    fn noise3d_floor(&self, x: i32, z: i32) -> (f32, Option<f32>) {
        match self.idx(x, z) {
            Some(i) => {
                let fy = self.floor_y[i];
                (self.neg_scale[i], if fy.is_nan() { None } else { Some(fy) })
            }
            None => (1.0, None),
        }
    }
}

// ---------------------------------------------------------------------------
// Вариант 4: Priority-Flood + D8 flow accumulation
// ---------------------------------------------------------------------------

const PF_G: usize = 512;
const PF_STEP: i32 = 8;
const PF_HALF: i32 = 2048;
const PF_RIVER_ACC: f32 = 2200.0;
const PF_DIRS: [(i32, i32, bool); 8] = [
    (-1, 0, false),
    (1, 0, false),
    (0, -1, false),
    (0, 1, false),
    (-1, -1, true),
    (1, -1, true),
    (-1, 1, true),
    (1, 1, true),
];

struct PfBasin {
    cells: Vec<usize>,
    min_level: f64,
    max_acc: f32,
    max_depth: f64,
    pit_cell: usize,
    pit_h: f64,
    area: usize,
}

struct PfResult {
    parent: Vec<i32>,
    acc: Vec<f32>,
    basins: Vec<PfBasin>,
}

fn value_noise_2d(seed: u64, x: f64, z: f64) -> f64 {
    let ix = x.floor() as i64;
    let iz = z.floor() as i64;
    let fx = x - ix as f64;
    let fz = z - iz as f64;
    let u = fx * fx * (3.0 - 2.0 * fx);
    let v = fz * fz * (3.0 - 2.0 * fz);
    let h = |gx: i64, gz: i64| -> f64 {
        let bits = mix64(
            seed ^ (gx as u64).wrapping_mul(0x9e37_79b1_85eb_ca87)
                ^ (gz as u64).wrapping_mul(0xc2b2_ae3d_27d4_eb4f),
        );
        ((bits >> 11) as f64 / ((1_u64 << 53) as f64)) * 2.0 - 1.0
    };
    let n00 = h(ix, iz);
    let n10 = h(ix + 1, iz);
    let n01 = h(ix, iz + 1);
    let n11 = h(ix + 1, iz + 1);
    let nx0 = n00 + (n10 - n00) * u;
    let nx1 = n01 + (n11 - n01) * u;
    nx0 + (nx1 - nx0) * v
}

fn meander_cost_noise(seed: i64, wx: f64, wz: f64) -> f64 {
    let s0 = mix64((seed as u64) ^ 0x517c_c1b7_2722_0a95);
    let s1 = mix64((seed as u64) ^ 0x94d0_49bb_1331_11eb);
    let n0 = value_noise_2d(s0, wx / 140.0, wz / 140.0);
    let n1 = value_noise_2d(s1, wx / 55.0, wz / 55.0);
    (0.68 * n0 + 0.32 * n1).clamp(-1.0, 1.0)
}

fn run_priority_flood(h: &[f64], seed: i64, origin_x: i32, origin_z: i32) -> PfResult {
    let cells = PF_G * PF_G;
    let mut visited = vec![false; cells];
    let mut parent = vec![-1_i32; cells];
    let mut lake_level = vec![0.0_f64; cells];
    let mut heap: BinaryHeap<Reverse<(u64, usize)>> = BinaryHeap::new();
    let sea_bits = 63.0_f64.to_bits();
    for (i, &hi) in h.iter().enumerate() {
        if hi < 63.0 {
            visited[i] = true;
            lake_level[i] = 63.0;
            heap.push(Reverse((sea_bits, i)));
        }
    }
    for gz in 0..PF_G {
        for gx in 0..PF_G {
            if gx != 0 && gx != PF_G - 1 && gz != 0 && gz != PF_G - 1 {
                continue;
            }
            let i = gz * PF_G + gx;
            if visited[i] {
                continue;
            }
            let lvl = h[i].max(63.0);
            visited[i] = true;
            lake_level[i] = lvl;
            heap.push(Reverse((lvl.to_bits(), i)));
        }
    }

    let mut pop_order = Vec::with_capacity(cells);
    while let Some(Reverse((hbits, u))) = heap.pop() {
        let ord_h = f64::from_bits(hbits);
        pop_order.push(u);
        let ux = (u % PF_G) as i32;
        let uz = (u / PF_G) as i32;
        for &(dx, dz, diag) in &PF_DIRS {
            let nx = ux + dx;
            let nz = uz + dz;
            if nx < 0 || nz < 0 || nx >= PF_G as i32 || nz >= PF_G as i32 {
                continue;
            }
            let v = nz as usize * PF_G + nx as usize;
            if visited[v] {
                continue;
            }
            visited[v] = true;
            parent[v] = u as i32;
            lake_level[v] = h[v].max(lake_level[u]);
            let base_eps = if diag {
                1.0e-5 * std::f64::consts::SQRT_2
            } else {
                1.0e-5
            };
            let next_ord = if h[v] < ord_h {
                let vx = f64::from(origin_x + nx * PF_STEP + 4);
                let vz = f64::from(origin_z + nz * PF_STEP + 4);
                let n = meander_cost_noise(seed, vx, vz);
                let eps = base_eps * (1.0 + 0.45 * (0.5 + 0.5 * n));
                ord_h + eps
            } else {
                h[v]
            };
            heap.push(Reverse((next_ord.to_bits(), v)));
        }
    }

    let mut acc = vec![1.0_f32; cells];
    for &u in pop_order.iter().rev() {
        let p = parent[u];
        if p >= 0 {
            acc[p as usize] += acc[u];
        }
    }

    let mut basins = Vec::new();
    let mut seen = vec![false; cells];
    let mut queue: VecDeque<usize> = VecDeque::new();
    for start in 0..cells {
        if seen[start] || h[start] < 63.0 || lake_level[start] <= h[start] + 0.35 {
            continue;
        }
        let mut comp_cells: Vec<usize> = Vec::new();
        queue.clear();
        seen[start] = true;
        queue.push_back(start);
        let mut max_acc = 0.0_f32;
        let mut max_depth = 0.0_f64;
        let mut min_level = f64::INFINITY;
        let mut pit_cell = start;
        let mut pit_h = h[start];
        while let Some(c) = queue.pop_front() {
            comp_cells.push(c);
            max_acc = max_acc.max(acc[c]);
            max_depth = max_depth.max(lake_level[c] - h[c]);
            min_level = min_level.min(lake_level[c]);
            if h[c] < pit_h {
                pit_h = h[c];
                pit_cell = c;
            }
            let cx = (c % PF_G) as i32;
            let cz = (c / PF_G) as i32;
            for &(dx, dz) in &[(1_i32, 0_i32), (-1, 0), (0, 1), (0, -1)] {
                let nx = cx + dx;
                let nz = cz + dz;
                if nx < 0 || nz < 0 || nx >= PF_G as i32 || nz >= PF_G as i32 {
                    continue;
                }
                let ni = nz as usize * PF_G + nx as usize;
                if seen[ni] || h[ni] < 63.0 || lake_level[ni] <= h[ni] + 0.35 {
                    continue;
                }
                seen[ni] = true;
                queue.push_back(ni);
            }
        }
        basins.push(PfBasin {
            area: comp_cells.len(),
            cells: comp_cells,
            min_level,
            max_acc,
            max_depth,
            pit_cell,
            pit_h,
        });
    }
    PfResult {
        parent,
        acc,
        basins,
    }
}

fn breach_target_path(
    work_h: &[f64],
    basin: &PfBasin,
    max_allowed_barrier: f64,
    in_comp: &[bool],
    seed: i64,
    origin_x: i32,
    origin_z: i32,
) -> Option<Vec<usize>> {
    let mut best: HashMap<usize, (f64, f64)> = HashMap::new();
    let mut came: HashMap<usize, usize> = HashMap::new();
    let mut heap: BinaryHeap<Reverse<(u64, u64, u32, usize)>> = BinaryHeap::new();
    for &c in &basin.cells {
        let cx = (c % PF_G) as i32;
        let cz = (c / PF_G) as i32;
        let mut boundary = false;
        for &(dx, dz) in &[(1_i32, 0_i32), (-1, 0), (0, 1), (0, -1)] {
            let nx = cx + dx;
            let nz = cz + dz;
            if nx < 0 || nz < 0 || nx >= PF_G as i32 || nz >= PF_G as i32 {
                continue;
            }
            let ni = nz as usize * PF_G + nx as usize;
            if !in_comp[ni] {
                boundary = true;
                break;
            }
        }
        if boundary {
            best.insert(c, (0.0, 0.0));
            heap.push(Reverse((0.0_f64.to_bits(), 0.0_f64.to_bits(), 0, c)));
        }
    }
    if heap.is_empty() {
        return None;
    }

    let mut expanded = 0_u32;
    let mut target = None;
    while let Some(Reverse((barrier_bits, cost_bits, depth, idx))) = heap.pop() {
        let barrier = f64::from_bits(barrier_bits);
        let cost = f64::from_bits(cost_bits);
        let Some(&(best_barrier, best_cost)) = best.get(&idx) else {
            continue;
        };
        if best_barrier.to_bits() != barrier_bits || best_cost.to_bits() != cost_bits {
            continue;
        }
        if expanded >= 4000 {
            break;
        }
        expanded += 1;
        if !in_comp[idx] {
            let h = work_h[idx];
            let x = (idx % PF_G) as i32;
            let z = (idx / PF_G) as i32;
            let border = x == 0 || z == 0 || x == PF_G as i32 - 1 || z == PF_G as i32 - 1;
            if h < 63.0
                || h <= basin.pit_h + 0.5
                || h <= basin.min_level - 2.5
                || (border && h <= basin.min_level)
            {
                target = Some(idx);
                break;
            }
        }
        if depth >= 35 {
            continue;
        }
        let cx = (idx % PF_G) as i32;
        let cz = (idx / PF_G) as i32;
        for &(dx, dz, diag) in &PF_DIRS {
            let nx = cx + dx;
            let nz = cz + dz;
            if nx < 0 || nz < 0 || nx >= PF_G as i32 || nz >= PF_G as i32 {
                continue;
            }
            let ni = nz as usize * PF_G + nx as usize;
            if in_comp[ni] {
                continue;
            }
            let hv = work_h[ni];
            let excess = (hv - basin.min_level).max(0.0);
            if excess > max_allowed_barrier {
                continue;
            }
            let nb = barrier.max(excess);
            let vx = f64::from(origin_x + nx * PF_STEP + 4);
            let vz = f64::from(origin_z + nz * PF_STEP + 4);
            let n = meander_cost_noise(seed, vx, vz);
            let step_len = if diag { std::f64::consts::SQRT_2 } else { 1.0 };
            let nc = cost + step_len * (1.0 + 1.15 * (0.5 + 0.5 * n));
            let nd = depth + 1;
            let better = match best.get(&ni) {
                None => true,
                Some(&(ob, oc)) => nb < ob || (nb == ob && nc < oc),
            };
            if better {
                best.insert(ni, (nb, nc));
                came.insert(ni, idx);
                heap.push(Reverse((nb.to_bits(), nc.to_bits(), nd, ni)));
            }
        }
    }

    let target = target?;
    let mut outer = Vec::new();
    let mut cur = target;
    loop {
        outer.push(cur);
        if let Some(&prev) = came.get(&cur) {
            cur = prev;
        } else {
            break;
        }
    }
    outer.reverse();
    let rim_cell = *outer.first()?;
    if !in_comp[rim_cell] {
        return None;
    }

    let start = basin.pit_cell;
    let pit_h = basin.pit_h;
    let mut in_dist: HashMap<usize, f64> = HashMap::new();
    let mut in_parent: HashMap<usize, usize> = HashMap::new();
    let mut in_heap: BinaryHeap<Reverse<(u64, usize)>> = BinaryHeap::new();
    in_dist.insert(start, 0.0);
    in_parent.insert(start, start);
    in_heap.push(Reverse((0.0_f64.to_bits(), start)));
    let mut found = start == rim_cell;
    while !found {
        let Some(Reverse((c_bits, c))) = in_heap.pop() else {
            break;
        };
        let cur_cost = f64::from_bits(c_bits);
        if in_dist.get(&c).copied().is_some_and(|bc| cur_cost > bc) {
            continue;
        }
        if c == rim_cell {
            found = true;
            break;
        }
        let cx = (c % PF_G) as i32;
        let cz = (c / PF_G) as i32;
        for dz in -1_i32..=1 {
            for dx in -1_i32..=1 {
                if dx == 0 && dz == 0 {
                    continue;
                }
                let nx = cx + dx;
                let nz = cz + dz;
                if nx < 0 || nz < 0 || nx >= PF_G as i32 || nz >= PF_G as i32 {
                    continue;
                }
                let ni = nz as usize * PF_G + nx as usize;
                if !in_comp[ni] {
                    continue;
                }
                let step_len = if dx != 0 && dz != 0 {
                    std::f64::consts::SQRT_2
                } else {
                    1.0
                };
                let vx = f64::from(origin_x + nx * PF_STEP + 4);
                let vz = f64::from(origin_z + nz * PF_STEP + 4);
                let n = meander_cost_noise(seed, vx, vz);
                let step_cost = step_len
                    * (1.0 + 0.65 * (0.5 + 0.5 * n) + 0.35 * (work_h[ni] - pit_h).max(0.0));
                let nc = cur_cost + step_cost;
                if in_dist.get(&ni).is_none_or(|&oc| nc < oc) {
                    in_dist.insert(ni, nc);
                    in_parent.insert(ni, c);
                    in_heap.push(Reverse((nc.to_bits(), ni)));
                }
            }
        }
    }
    if !found {
        return None;
    }
    let mut inside = Vec::new();
    let mut cur = rim_cell;
    loop {
        inside.push(cur);
        if cur == start {
            break;
        }
        cur = *in_parent.get(&cur)?;
    }
    inside.reverse();
    inside.extend_from_slice(&outer[1..]);
    Some(inside)
}

fn apply_breach_path(
    work_h: &mut [f64],
    path: &[usize],
    pit_h: f64,
    seed: i64,
    origin_x: i32,
    origin_z: i32,
) {
    if path.len() < 2 {
        return;
    }
    let l = (path.len() - 1) as f64;
    let base_h = pit_h.max(63.0);
    let target_h = work_h[*path.last().expect("non-empty")].max(63.2);
    for (k, &cell) in path.iter().enumerate() {
        let t = k as f64 / l;
        let grade_h = base_h + (target_h - base_h) * t;
        work_h[cell] = work_h[cell].min(grade_h);
        let cx = (cell % PF_G) as i32;
        let cz = (cell / PF_G) as i32;
        for dz in -6_i32..=6 {
            for dx in -6_i32..=6 {
                if dx == 0 && dz == 0 {
                    continue;
                }
                let r2 = dx * dx + dz * dz;
                if r2 > 36 {
                    continue;
                }
                let r = f64::from(r2).sqrt();
                let nx = cx + dx;
                let nz = cz + dz;
                if nx < 0 || nz < 0 || nx >= PF_G as i32 || nz >= PF_G as i32 {
                    continue;
                }
                let ni = nz as usize * PF_G + nx as usize;
                let vx = f64::from(origin_x + nx * PF_STEP + 4);
                let vz = f64::from(origin_z + nz * PF_STEP + 4);
                let n = meander_cost_noise(seed, vx, vz);
                let eff_rad = 5.4 + 1.2 * n;
                let t_nb = smoothstep01(r / eff_rad);
                let cur = work_h[ni];
                work_h[ni] = cur.min(grade_h + (cur - grade_h) * t_nb);
            }
        }
    }
}

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LakeKind14 {
    Swamp = 1,
    Oxbow = 2,
    AlpineCirque = 3,
    Lagoon = 4,
    TectonicFjord = 5,
    Proglacial = 6,
    Playa = 7,
    LandslideDam = 8,
    Travertine = 9,
    Oasis = 10,
    Thermokarst = 11,
    Cenote = 12,
    Meteorite = 13,
    Subglacial = 14,
}

impl LakeKind14 {
    fn from_u8(v: u8) -> Option<Self> {
        Some(match v {
            1 => Self::Swamp,
            2 => Self::Oxbow,
            3 => Self::AlpineCirque,
            4 => Self::Lagoon,
            5 => Self::TectonicFjord,
            6 => Self::Proglacial,
            7 => Self::Playa,
            8 => Self::LandslideDam,
            9 => Self::Travertine,
            10 => Self::Oasis,
            11 => Self::Thermokarst,
            12 => Self::Cenote,
            13 => Self::Meteorite,
            14 => Self::Subglacial,
            _ => return None,
        })
    }

    fn code(self) -> u8 {
        self as u8
    }

    fn code_str(self) -> &'static str {
        match self {
            Self::Swamp => "swamp",
            Self::Oxbow => "oxbow",
            Self::AlpineCirque => "alpine_cirque",
            Self::Lagoon => "lagoon",
            Self::TectonicFjord => "tectonic_fjord",
            Self::Proglacial => "proglacial",
            Self::Playa => "playa",
            Self::LandslideDam => "landslide_dam",
            Self::Travertine => "travertine",
            Self::Oasis => "oasis",
            Self::Thermokarst => "thermokarst",
            Self::Cenote => "cenote",
            Self::Meteorite => "meteorite",
            Self::Subglacial => "subglacial",
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Swamp => "Болотное",
            Self::Oxbow => "Старица",
            Self::AlpineCirque => "Альпийское каровое",
            Self::Lagoon => "Лагуна",
            Self::TectonicFjord => "Тектоническое / фьордовое",
            Self::Proglacial => "Приледниковое",
            Self::Playa => "Пересыхающее",
            Self::LandslideDam => "Завальное",
            Self::Travertine => "Травертиновое",
            Self::Oasis => "Оазис",
            Self::Thermokarst => "Термокарстовое",
            Self::Cenote => "Сенот",
            Self::Meteorite => "Метеоритное",
            Self::Subglacial => "Подлёдное",
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct LakePool {
    cx: f64,
    cz: f64,
    radius: f64,
    water_y: f64,
    depth: f64,
}

#[derive(Clone, Debug)]
struct LakeInstance {
    kind: LakeKind14,
    cx: f64,
    cz: f64,
    radius: f64,
    water_y: f64,
    depth: f64,
    flow_through: bool,
    angle: f64,
    aspect: f64,
    inner_r: f64,
    special: bool,
    pools: Vec<LakePool>,
    cut: Option<(f64, f64, f64)>,
}

fn mix64(mut z: u64) -> u64 {
    z = z.wrapping_add(0x9e37_79b9_7f4a_7c15);
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

fn lake_rand(seed: u64, salt: &str, a: i64, b: i64) -> f64 {
    let h = mix64(
        subseed(seed, salt)
            ^ (a as u64).wrapping_mul(0x9e37_79b1_85eb_ca87)
            ^ (b as u64).wrapping_mul(0xc2b2_ae3d_27d4_eb4f),
    );
    (h >> 11) as f64 / ((1_u64 << 53) as f64)
}

fn warped_radius_salts(s0: u64, s1: u64, wx: f64, wz: f64, base_r: f64, warp_frac: f64) -> f64 {
    let base_r = base_r.max(1.0);
    let n0 = value_noise_2d(s0, wx / (base_r * 1.1), wz / (base_r * 1.1));
    let n1 = value_noise_2d(s1, wx / (base_r * 0.42), wz / (base_r * 0.42));
    let n = (0.65 * n0 + 0.35 * n1).clamp(-1.0, 1.0);
    (base_r * (1.0 + warp_frac * n)).max(1.0)
}

fn warped_radius(seed: u64, tag: &str, wx: f64, wz: f64, base_r: f64, warp_frac: f64) -> f64 {
    let base_seed = subseed(seed, tag);
    let s0 = mix64(base_seed ^ 0x517c_c1b7_2722_0a95);
    let s1 = mix64(base_seed ^ 0x94d0_49bb_1331_11eb);
    warped_radius_salts(s0, s1, wx, wz, base_r, warp_frac)
}

fn lake_climate(g: &Generator, x: f64, z: f64) -> (f64, f64) {
    g.climate_sample(x, z)
        .map(|c| (c.temperature.t_c, c.precip.ratio))
        .unwrap_or((10.0, 1.0))
}

fn macro_h_at(raw_h: &[f64], origin_x: i32, origin_z: i32, wx: f64, wz: f64) -> f64 {
    let fx = ((wx - f64::from(origin_x) - 4.0) / f64::from(PF_STEP)).clamp(0.0, (PF_G - 1) as f64);
    let fz = ((wz - f64::from(origin_z) - 4.0) / f64::from(PF_STEP)).clamp(0.0, (PF_G - 1) as f64);
    let x0 = fx.floor() as usize;
    let z0 = fz.floor() as usize;
    let x1 = (x0 + 1).min(PF_G - 1);
    let z1 = (z0 + 1).min(PF_G - 1);
    let tx = fx - x0 as f64;
    let tz = fz - z0 as f64;
    let a = raw_h[z0 * PF_G + x0];
    let b = raw_h[z0 * PF_G + x1];
    let c = raw_h[z1 * PF_G + x0];
    let d = raw_h[z1 * PF_G + x1];
    a + (b - a) * tx + (c - a) * tz + (a - b - c + d) * tx * tz
}

fn macro_min_max_h(
    raw_h: &[f64],
    origin_x: i32,
    origin_z: i32,
    cx: f64,
    cz: f64,
    radius: f64,
) -> (f64, f64) {
    let c = macro_h_at(raw_h, origin_x, origin_z, cx, cz);
    let mut lo = c;
    let mut hi = c;
    for &f in &[0.5_f64, 1.0] {
        for k in 0..8 {
            let a = std::f64::consts::TAU * k as f64 / 8.0;
            let h = macro_h_at(
                raw_h,
                origin_x,
                origin_z,
                cx + a.cos() * radius * f,
                cz + a.sin() * radius * f,
            );
            lo = lo.min(h);
            hi = hi.max(h);
        }
    }
    (lo, hi)
}

fn macro_river_near(
    work_h: &[f64],
    acc: &[f32],
    origin_x: i32,
    origin_z: i32,
    wx: f64,
    wz: f64,
    radius_cells: i32,
) -> bool {
    let gx = ((wx - f64::from(origin_x) - 4.0) / f64::from(PF_STEP)).round() as i32;
    let gz = ((wz - f64::from(origin_z) - 4.0) / f64::from(PF_STEP)).round() as i32;
    for dz in -radius_cells..=radius_cells {
        for dx in -radius_cells..=radius_cells {
            let nx = gx + dx;
            let nz = gz + dz;
            if nx < 0 || nz < 0 || nx >= PF_G as i32 || nz >= PF_G as i32 {
                continue;
            }
            let ni = nz as usize * PF_G + nx as usize;
            if work_h[ni] >= 63.0 && acc[ni] >= PF_RIVER_ACC {
                return true;
            }
        }
    }
    false
}

fn lake_rot(inst: &LakeInstance, wx: f64, wz: f64) -> (f64, f64) {
    let dx = wx - inst.cx;
    let dz = wz - inst.cz;
    let c = inst.angle.cos();
    let s = inst.angle.sin();
    (dx * c + dz * s, -dx * s + dz * c)
}

fn lake_norm(inst: &LakeInstance, wx: f64, wz: f64) -> f64 {
    let (lx, lz) = lake_rot(inst, wx, wz);
    let major = inst.radius.max(1.0);
    let minor = (inst.radius * inst.aspect).max(1.0);
    ((lx / major).powi(2) + (lz / minor).powi(2)).sqrt()
}

fn lake_in_cut(inst: &LakeInstance, wx: f64, wz: f64) -> bool {
    let Some((cx, cz, r)) = inst.cut else {
        return false;
    };
    (wx - cx).powi(2) + (wz - cz).powi(2) <= r * r
}

fn lake_too_close(lakes: &[LakeInstance], cx: f64, cz: f64, radius: f64) -> bool {
    lakes.iter().any(|l| {
        let reach = l
            .pools
            .iter()
            .map(|p| (p.cx - l.cx).hypot(p.cz - l.cz) + p.radius)
            .fold(l.radius.max(1.0), f64::max);
        (l.cx - cx).hypot(l.cz - cz) < reach + radius.max(1.0) + 24.0
    })
}

fn lake_kind_materials(kind: LakeKind14) -> (BedMaterial, BedMaterial) {
    match kind {
        LakeKind14::Swamp => (BedMaterial::Mud, BedMaterial::Mud),
        LakeKind14::AlpineCirque => (BedMaterial::Gravel, BedMaterial::None),
        LakeKind14::Lagoon => (BedMaterial::Sand, BedMaterial::Sand),
        LakeKind14::TectonicFjord => (BedMaterial::Cobble, BedMaterial::None),
        LakeKind14::Proglacial => (BedMaterial::Gravel, BedMaterial::None),
        LakeKind14::Playa => (BedMaterial::Clay, BedMaterial::Sand),
        LakeKind14::LandslideDam => (BedMaterial::Cobble, BedMaterial::None),
        LakeKind14::Travertine => (BedMaterial::Clay, BedMaterial::None),
        LakeKind14::Oasis => (BedMaterial::Sand, BedMaterial::Sand),
        LakeKind14::Thermokarst => (BedMaterial::Mud, BedMaterial::None),
        LakeKind14::Cenote => (BedMaterial::Tuff, BedMaterial::None),
        LakeKind14::Meteorite => (BedMaterial::Sand, BedMaterial::None),
        LakeKind14::Subglacial => (BedMaterial::Gravel, BedMaterial::None),
        LakeKind14::Oxbow => (BedMaterial::Mud, BedMaterial::Mud),
    }
}

fn lake_kind_body(kind: LakeKind14) -> WaterBody {
    match kind {
        LakeKind14::Swamp => WaterBody::Swamp,
        LakeKind14::Oxbow => WaterBody::Oxbow,
        LakeKind14::AlpineCirque => WaterBody::Tarn,
        LakeKind14::Lagoon => WaterBody::InlandSea,
        LakeKind14::TectonicFjord => WaterBody::RiftLake,
        LakeKind14::Proglacial => WaterBody::GlacialLake,
        LakeKind14::Playa | LakeKind14::LandslideDam | LakeKind14::Travertine => WaterBody::Lake,
        LakeKind14::Oasis => WaterBody::Lake,
        LakeKind14::Thermokarst => WaterBody::Thermokarst,
        LakeKind14::Cenote | LakeKind14::Meteorite => WaterBody::Lake,
        LakeKind14::Subglacial => WaterBody::GlacialPond,
    }
}

fn basin_near_ocean(raw_h: &[f64], cells: &[usize], radius_cells: i32) -> bool {
    for &c in cells {
        let gx = (c % PF_G) as i32;
        let gz = (c / PF_G) as i32;
        for dz in -radius_cells..=radius_cells {
            let nz = gz + dz;
            if nz < 0 || nz >= PF_G as i32 {
                continue;
            }
            for dx in -radius_cells..=radius_cells {
                let nx = gx + dx;
                if nx < 0 || nx >= PF_G as i32 {
                    continue;
                }
                if raw_h[nz as usize * PF_G + nx as usize] < 63.0 {
                    return true;
                }
            }
        }
    }
    false
}

fn macro_ocean_near(
    raw_h: &[f64],
    origin_x: i32,
    origin_z: i32,
    wx: f64,
    wz: f64,
    radius_cells: i32,
) -> bool {
    let gx = ((wx - f64::from(origin_x) - 4.0) / f64::from(PF_STEP)).round() as i32;
    let gz = ((wz - f64::from(origin_z) - 4.0) / f64::from(PF_STEP)).round() as i32;
    for dz in -radius_cells..=radius_cells {
        let nz = gz + dz;
        if nz < 0 || nz >= PF_G as i32 {
            continue;
        }
        for dx in -radius_cells..=radius_cells {
            let nx = gx + dx;
            if nx < 0 || nx >= PF_G as i32 {
                continue;
            }
            if raw_h[nz as usize * PF_G + nx as usize] < 63.0 {
                return true;
            }
        }
    }
    false
}

fn basin_land_perimeter_frac(raw_h: &[f64], cells: &[usize]) -> f64 {
    let in_set: std::collections::HashSet<usize> = cells.iter().copied().collect();
    let mut land = 0_usize;
    let mut ocean = 0_usize;
    for &c in cells {
        let gx = (c % PF_G) as i32;
        let gz = (c / PF_G) as i32;
        for &(dx, dz) in &[(1_i32, 0_i32), (-1, 0), (0, 1), (0, -1)] {
            let nx = gx + dx;
            let nz = gz + dz;
            if nx < 0 || nz < 0 || nx >= PF_G as i32 || nz >= PF_G as i32 {
                continue;
            }
            let ni = nz as usize * PF_G + nx as usize;
            if in_set.contains(&ni) {
                continue;
            }
            if raw_h[ni] >= 63.0 {
                land += 1;
            } else {
                ocean += 1;
            }
        }
    }
    let total = land + ocean;
    if total == 0 {
        0.0
    } else {
        land as f64 / total as f64
    }
}

fn macro_ring_median_h(
    raw_h: &[f64],
    origin_x: i32,
    origin_z: i32,
    cx: f64,
    cz: f64,
    radius: f64,
) -> f64 {
    let mut samples = [0.0_f64; 16];
    for (k, s) in samples.iter_mut().enumerate() {
        let a = std::f64::consts::TAU * k as f64 / 16.0;
        *s = macro_h_at(
            raw_h,
            origin_x,
            origin_z,
            cx + a.cos() * radius,
            cz + a.sin() * radius,
        );
    }
    samples.sort_by(|a, b| a.total_cmp(b));
    0.5 * (samples[7] + samples[8])
}

fn classify_natural_lake(
    g: &Generator,
    seed: u64,
    origin_x: i32,
    origin_z: i32,
    raw_h: &[f64],
    work_h: &[f64],
    acc: &[f32],
    basin: &PfBasin,
    bi: usize,
) -> Option<(LakeKind14, f64, f64, f64, f64, bool)> {
    let mut sx = 0.0;
    let mut sz = 0.0;
    for &c in &basin.cells {
        let gx = (c % PF_G) as f64;
        let gz = (c / PF_G) as f64;
        sx += f64::from(origin_x) + gx * f64::from(PF_STEP) + 4.0;
        sz += f64::from(origin_z) + gz * f64::from(PF_STEP) + 4.0;
    }
    let nc = basin.cells.len().max(1) as f64;
    let cx = sx / nc;
    let cz = sz / nc;

    let mut mxx = 0.0;
    let mut mzz = 0.0;
    let mut mxz = 0.0;
    for &c in &basin.cells {
        let gx = (c % PF_G) as f64;
        let gz = (c / PF_G) as f64;
        let dx = f64::from(origin_x) + gx * f64::from(PF_STEP) + 4.0 - cx;
        let dz = f64::from(origin_z) + gz * f64::from(PF_STEP) + 4.0 - cz;
        mxx += dx * dx;
        mzz += dz * dz;
        mxz += dx * dz;
    }
    mxx /= nc;
    mzz /= nc;
    mxz /= nc;
    let tr = mxx + mzz;
    let det = mxx * mzz - mxz * mxz;
    let disc = (tr * tr - 4.0 * det).max(0.0).sqrt();
    let l1 = (tr + disc) * 0.5;
    let l2 = (tr - disc) * 0.5;
    let elong = (l1 / l2.max(1.0)).sqrt().clamp(1.0, 3.2);
    let angle = 0.5 * (2.0 * mxz).atan2(mxx - mzz);
    let r_eq = (basin.area as f64 / std::f64::consts::PI).sqrt() * f64::from(PF_STEP);
    let radius = (r_eq * elong.sqrt()).max(6.0);
    let aspect = 1.0 / elong;

    let (t_c, arid) = lake_climate(g, cx, cz);
    let t_eff = t_c - (basin.min_level - 64.0).max(0.0) * 0.065;

    let ocean_near = basin_near_ocean(raw_h, &basin.cells, 5);
    let land_perim = if ocean_near && basin.min_level <= 65.0 {
        basin_land_perimeter_frac(raw_h, &basin.cells)
    } else {
        0.0
    };
    let is_real_lagoon =
        basin.min_level <= 65.0 && basin.area >= 16 && ocean_near && land_perim >= 0.30;
    let is_major_natural = basin.max_acc >= 1600.0 && basin.area >= 14 && basin.max_depth >= 3.0;
    let is_alpine = basin.min_level >= 108.0 && basin.area >= 8 && basin.max_depth >= 4.0;
    let is_desert = t_c >= 20.0 && arid >= 2.0 && basin.area >= 5 && basin.max_depth >= 1.5;
    if !(is_major_natural || is_alpine || is_desert || is_real_lagoon) {
        return None;
    }

    let major_river = basin.max_acc >= 1200.0;
    let river_near = macro_river_near(work_h, acc, origin_x, origin_z, cx, cz, 3);

    let kind = if is_real_lagoon {
        LakeKind14::Lagoon
    } else if t_eff <= -1.0 {
        LakeKind14::Proglacial
    } else if basin.min_level >= 100.0 {
        LakeKind14::AlpineCirque
    } else if arid >= 1.7 && t_c >= 14.0 && basin.max_depth <= 3.0 && !major_river {
        LakeKind14::Playa
    } else if arid >= 2.0 && t_c >= 18.0 && basin.area <= 35 {
        LakeKind14::Oasis
    } else if basin.min_level <= 84.0
        && basin.area <= 45
        && elong >= 1.35
        && (basin.max_acc >= PF_RIVER_ACC || river_near)
    {
        LakeKind14::Oxbow
    } else if (78.0..=128.0).contains(&basin.min_level)
        && basin.area >= 6
        && basin.max_depth >= 2.5
        && (basin.max_acc >= 700.0 || (river_near && basin.max_acc >= PF_RIVER_ACC))
    {
        LakeKind14::LandslideDam
    } else if (68.0..=112.0).contains(&basin.min_level)
        && (4..=25).contains(&basin.area)
        && (1.5..=4.5).contains(&basin.max_depth)
        && (basin.max_acc >= 600.0 || river_near)
    {
        LakeKind14::Travertine
    } else if (basin.area >= 50 && elong >= 1.7) || basin.max_depth >= 10.0 {
        LakeKind14::TectonicFjord
    } else if basin.min_level <= 74.0 && ((arid <= 0.85 && t_c >= 5.0) || basin.max_depth <= 3.5) {
        LakeKind14::Swamp
    } else if arid >= 1.7 && t_c >= 14.0 {
        LakeKind14::Playa
    } else if t_eff <= -1.0 {
        LakeKind14::Proglacial
    } else if basin.min_level <= 84.0 {
        LakeKind14::Swamp
    } else if elong >= 1.4 || basin.max_depth >= 6.0 {
        LakeKind14::TectonicFjord
    } else {
        LakeKind14::Swamp
    };

    let r = lake_rand(seed, "lake.depth", bi as i64, kind.code() as i64);
    let (lo, hi) = match kind {
        LakeKind14::Swamp => (1.2, 2.5),
        LakeKind14::Oxbow => (1.5, 2.5),
        LakeKind14::AlpineCirque => (4.0, 9.0),
        LakeKind14::Lagoon => (1.5, 3.0),
        LakeKind14::TectonicFjord => (8.0, 16.0),
        LakeKind14::Proglacial => (3.0, 6.0),
        LakeKind14::Playa => (0.8, 1.0),
        LakeKind14::LandslideDam => (3.0, 6.0),
        LakeKind14::Travertine => (1.5, 2.5),
        LakeKind14::Oasis => (2.0, 3.5),
        _ => (1.5, 3.0),
    };
    let depth = lo + (hi - lo) * r;
    let flow = matches!(
        kind,
        LakeKind14::AlpineCirque
            | LakeKind14::Proglacial
            | LakeKind14::LandslideDam
            | LakeKind14::Travertine
    ) || (matches!(kind, LakeKind14::TectonicFjord | LakeKind14::Lagoon)
        && (river_near || major_river));
    Some((kind, radius, aspect, angle, depth, flow))
}

fn place_river_lakes(
    seed: u64,
    origin_x: i32,
    origin_z: i32,
    raw_h: &[f64],
    work_h: &[f64],
    smooth_chains: &[PFloodSmoothChain],
    lakes: &mut Vec<LakeInstance>,
) {
    let mut oxbow = 0_usize;
    let mut landslide = 0_usize;
    let mut travertine = 0_usize;
    let mut oxbow_pts: Vec<(f64, f64)> = Vec::new();
    let mut landslide_pts: Vec<(f64, f64)> = Vec::new();
    let mut travertine_pts: Vec<(f64, f64)> = Vec::new();
    let far_from = |pts: &[(f64, f64)], x: f64, z: f64, min_d: f64| -> bool {
        let min_d2 = min_d * min_d;
        pts.iter()
            .all(|&(px, pz)| (px - x).powi(2) + (pz - z).powi(2) >= min_d2)
    };
    for (ci, ch) in smooth_chains.iter().enumerate() {
        if ch.pts.len() < 3 {
            continue;
        }
        for k in 1..ch.pts.len() - 1 {
            let p_cur = ch.pts[k];
            let wx = p_cur.x;
            let wz = p_cur.z;
            let h = macro_h_at(work_h, origin_x, origin_z, wx, wz);
            if h < 63.0 {
                continue;
            }
            let mut dx = ch.pts[k + 1].x - ch.pts[k - 1].x;
            let mut dz = ch.pts[k + 1].z - ch.pts[k - 1].z;
            let dl = (dx * dx + dz * dz).sqrt();
            if dl < 1e-6 {
                dx = 1.0;
                dz = 0.0;
            } else {
                dx /= dl;
                dz /= dl;
            }
            let nx = -dz;
            let nz = dx;
            let rk_a = ci as i64;
            let rk_b = k as i64;

            if oxbow < 5 && h <= 84.0 && p_cur.acc >= 3200.0 && far_from(&oxbow_pts, wx, wz, 650.0)
            {
                let r = lake_rand(seed, "lake.oxbow", rk_a, rk_b);
                if r < 0.005 {
                    let r2 = lake_rand(seed, "lake.oxbow.b", rk_a, rk_b);
                    let r3 = lake_rand(seed, "lake.oxbow.c", rk_a, rk_b);
                    let side = if r2 < 0.5 { -1.0 } else { 1.0 };
                    let off = 14.0 + 8.0 * r3;
                    let cx = wx + side * nx * off;
                    let cz = wz + side * nz * off;
                    let radius = 14.0 + 8.0 * lake_rand(seed, "lake.oxbow.d", rk_a, rk_b);
                    let aspect = 0.35 + 0.15 * lake_rand(seed, "lake.oxbow.e", rk_a, rk_b);
                    let (lo, hi) =
                        macro_min_max_h(raw_h, origin_x, origin_z, cx, cz, radius * aspect + 6.0);
                    if hi - lo <= 5.0
                        && far_from(&oxbow_pts, cx, cz, 650.0)
                        && !lake_too_close(lakes, cx, cz, radius)
                    {
                        let water_y =
                            (macro_min_max_h(raw_h, origin_x, origin_z, cx, cz, radius * aspect).0
                                - 0.5)
                                .floor();
                        let cut_cx = cx - side * nx * (radius * 0.55);
                        let cut_cz = cz - side * nz * (radius * 0.55);
                        lakes.push(LakeInstance {
                            kind: LakeKind14::Oxbow,
                            cx,
                            cz,
                            radius,
                            water_y: water_y.min(h.floor() - 1.0).max(63.0),
                            depth: 1.5 + 1.0 * lake_rand(seed, "lake.oxbow.f", rk_a, rk_b),
                            flow_through: false,
                            angle: dz.atan2(dx),
                            aspect,
                            inner_r: 0.0,
                            special: true,
                            pools: Vec::new(),
                            cut: Some((cut_cx, cut_cz, radius * 0.55)),
                        });
                        oxbow_pts.push((cx, cz));
                        oxbow += 1;
                    }
                }
            }

            if landslide < 2
                && (78.0..=128.0).contains(&h)
                && far_from(&landslide_pts, wx, wz, 1600.0)
            {
                let r = lake_rand(seed, "lake.landslide", rk_a, rk_b);
                if r < 0.0025 {
                    let radius = 12.0 + 8.0 * lake_rand(seed, "lake.landslide.b", rk_a, rk_b);
                    let aspect = 0.7 + 0.3 * lake_rand(seed, "lake.landslide.c", rk_a, rk_b);
                    let (lo, hi) = macro_min_max_h(raw_h, origin_x, origin_z, wx, wz, radius);
                    if hi - lo <= 9.0 && !lake_too_close(lakes, wx, wz, radius) {
                        let water_y =
                            (macro_min_max_h(raw_h, origin_x, origin_z, wx, wz, radius * 0.5).0
                                - 0.4)
                                .floor()
                                .min(h.floor());
                        lakes.push(LakeInstance {
                            kind: LakeKind14::LandslideDam,
                            cx: wx,
                            cz: wz,
                            radius,
                            water_y,
                            depth: 3.0 + 3.0 * lake_rand(seed, "lake.landslide.d", rk_a, rk_b),
                            flow_through: true,
                            angle: dz.atan2(dx),
                            aspect,
                            inner_r: 0.0,
                            special: true,
                            pools: Vec::new(),
                            cut: None,
                        });
                        landslide_pts.push((wx, wz));
                        landslide += 1;
                    }
                }
            }

            if travertine < 2
                && (68.0..=112.0).contains(&h)
                && far_from(&travertine_pts, wx, wz, 1600.0)
            {
                let r = lake_rand(seed, "lake.travertine", rk_a, rk_b);
                if r < 0.0025 {
                    let mut pools = Vec::new();
                    let mut ok = true;
                    let mut prev_y = f64::INFINITY;
                    let mut cur_idx = k;
                    let mut cum_step = 0.0_f64;
                    for m in 0..4 {
                        if m > 0 {
                            let target_dist = 10.0
                                + 3.0 * lake_rand(seed, "lake.travertine.sp", rk_a * 4 + m, rk_b);
                            let mut found_next = false;
                            while cur_idx + 1 < ch.pts.len() {
                                let a = ch.pts[cur_idx];
                                let b = ch.pts[cur_idx + 1];
                                cum_step += (b.x - a.x).hypot(b.z - a.z);
                                cur_idx += 1;
                                if cum_step >= target_dist {
                                    cum_step = 0.0;
                                    found_next = true;
                                    break;
                                }
                            }
                            if !found_next {
                                ok = false;
                                break;
                            }
                        }
                        let pcx = ch.pts[cur_idx].x;
                        let pcz = ch.pts[cur_idx].z;
                        let pr =
                            6.5 + 4.0 * lake_rand(seed, "lake.travertine.r", rk_a * 4 + m, rk_b);
                        let (plo, phi) = macro_min_max_h(raw_h, origin_x, origin_z, pcx, pcz, pr);
                        if phi - plo > 7.5 || plo < 63.5 {
                            ok = false;
                            break;
                        }
                        let mut wy = (plo - 0.3).floor();
                        if m > 0 {
                            let drop = 1.5
                                + 1.0 * lake_rand(seed, "lake.travertine.dr", rk_a * 4 + m, rk_b);
                            wy = wy.min((prev_y - drop).floor());
                        }
                        if wy < 63.0 {
                            ok = false;
                            break;
                        }
                        prev_y = wy;
                        pools.push(LakePool {
                            cx: pcx,
                            cz: pcz,
                            radius: pr,
                            water_y: wy,
                            depth: 1.2
                                + 1.0 * lake_rand(seed, "lake.travertine.d", rk_a * 4 + m, rk_b),
                        });
                    }
                    if ok && pools.len() == 4 {
                        let first = pools[0];
                        let last = *pools.last().expect("non-empty");
                        let cx = first.cx;
                        let cz = first.cz;
                        let radius = (last.cx - cx).hypot(last.cz - cz) + last.radius + 6.0;
                        if !lake_too_close(lakes, cx, cz, radius) {
                            lakes.push(LakeInstance {
                                kind: LakeKind14::Travertine,
                                cx,
                                cz,
                                radius,
                                water_y: first.water_y,
                                depth: first.depth,
                                flow_through: true,
                                angle: dz.atan2(dx),
                                aspect: 1.0,
                                inner_r: 0.0,
                                special: true,
                                pools,
                                cut: None,
                            });
                            travertine_pts.push((cx, cz));
                            travertine += 1;
                        }
                    }
                }
            }
        }
    }
}

fn place_flat_lakes(
    g: &Generator,
    seed: u64,
    origin_x: i32,
    origin_z: i32,
    raw_h: &[f64],
    work_h: &[f64],
    acc: &[f32],
    lakes: &mut Vec<LakeInstance>,
) {
    let mut best_thermo: HashMap<(i32, i32), (f64, i64, i64, f64, f64, f64)> = HashMap::new();
    let mut best_cenote: HashMap<(i32, i32), (f64, i64, i64, f64, f64, f64)> = HashMap::new();
    let mut best_subglacial: HashMap<(i32, i32), (f64, i64, i64, f64, f64, f64)> = HashMap::new();
    let mut best_meteor: HashMap<(i32, i32), (f64, i64, i64, f64, f64, f64, usize)> =
        HashMap::new();

    for gz in 8..(PF_G - 8) {
        let wgz = origin_z.div_euclid(PF_STEP) + gz as i32;
        if wgz.rem_euclid(8) != 0 {
            continue;
        }
        let wgz64 = i64::from(wgz);
        let wz_i = wgz * PF_STEP + 4;
        let wz = f64::from(wz_i);
        for gx in 8..(PF_G - 8) {
            let wgx = origin_x.div_euclid(PF_STEP) + gx as i32;
            if wgx.rem_euclid(8) != 0 {
                continue;
            }
            let i = gz * PF_G + gx;
            let h = raw_h[i];
            if h < 63.0 {
                continue;
            }
            let wgx64 = i64::from(wgx);
            let wx_i = wgx * PF_STEP + 4;
            let wx = f64::from(wx_i);

            let th_cell = (wx_i.div_euclid(2048), wz_i.div_euclid(2048));
            let ce_cell = (wx_i.div_euclid(2560), wz_i.div_euclid(2560));
            let sg_cell = (wx_i.div_euclid(5120), wz_i.div_euclid(5120));
            let me_cell = (wx_i.div_euclid(6144), wz_i.div_euclid(6144));

            let in_cell_margin = |cell_size: i64| -> bool {
                let margin = cell_size / 5;
                let lx = i64::from(wx_i).rem_euclid(cell_size);
                let lz = i64::from(wz_i).rem_euclid(cell_size);
                lx >= margin && lx < cell_size - margin && lz >= margin && lz < cell_size - margin
            };

            let r_th = lake_rand(seed, "lake.thermo.rank", wgx64, wgz64);
            let r_ce = lake_rand(seed, "lake.cenote.rank", wgx64, wgz64);
            let r_sg = lake_rand(seed, "lake.subglacial.rank", wgx64, wgz64);
            let r_me = lake_rand(seed, "lake.meteor.rank", wgx64, wgz64);

            let want_th = in_cell_margin(2048)
                && r_th < 0.32
                && h <= 92.0
                && best_thermo.get(&th_cell).is_none_or(|b| r_th < b.0);
            let want_ce = in_cell_margin(2560)
                && r_ce < 0.32
                && (70.0..=105.0).contains(&h)
                && best_cenote.get(&ce_cell).is_none_or(|b| r_ce < b.0);
            let want_sg = in_cell_margin(5120)
                && r_sg < 0.30
                && h >= 76.0
                && best_subglacial.get(&sg_cell).is_none_or(|b| r_sg < b.0);
            let want_me = in_cell_margin(6144)
                && r_me < 0.25
                && (65.0..=98.0).contains(&h)
                && best_meteor.get(&me_cell).is_none_or(|b| r_me < b.0);

            if !(want_th || want_ce || want_sg || want_me) {
                continue;
            }

            let (t_c, arid) = if want_th || want_ce || want_sg {
                lake_climate(g, wx, wz)
            } else {
                (10.0, 1.0)
            };
            let t_eff = t_c - (h - 64.0).max(0.0) * 0.065;

            if want_th && t_eff <= -1.2 {
                let (lo, hi) = macro_min_max_h(raw_h, origin_x, origin_z, wx, wz, 80.0);
                if hi - lo <= 6.0
                    && !macro_river_near(work_h, acc, origin_x, origin_z, wx, wz, 6)
                    && !lake_too_close(lakes, wx, wz, 55.0)
                {
                    best_thermo.insert(th_cell, (r_th, wgx64, wgz64, wx, wz, h));
                }
            }

            if want_ce && t_c >= 10.0 && arid <= 1.35 {
                let (lo, hi) = macro_min_max_h(raw_h, origin_x, origin_z, wx, wz, 16.0);
                if hi - lo <= 6.0
                    && !macro_river_near(work_h, acc, origin_x, origin_z, wx, wz, 7)
                    && !macro_ocean_near(raw_h, origin_x, origin_z, wx, wz, 8)
                    && !lake_too_close(lakes, wx, wz, 22.0)
                {
                    best_cenote.insert(ce_cell, (r_ce, wgx64, wgz64, wx, wz, lo));
                }
            }

            if want_sg && t_eff <= -1.5 {
                let (lo, hi) = macro_min_max_h(raw_h, origin_x, origin_z, wx, wz, 28.0);
                if hi - lo <= 10.0 && !lake_too_close(lakes, wx, wz, 34.0) {
                    best_subglacial.insert(sg_cell, (r_sg, wgx64, wgz64, wx, wz, lo));
                }
            }

            if want_me {
                let (lo, hi) = macro_min_max_h(raw_h, origin_x, origin_z, wx, wz, 45.0);
                if hi - lo <= 11.0
                    && !macro_ocean_near(raw_h, origin_x, origin_z, wx, wz, 10)
                    && !lake_too_close(lakes, wx, wz, 44.0)
                {
                    best_meteor.insert(me_cell, (r_me, wgx64, wgz64, wx, wz, lo, i));
                }
            }
        }
    }

    let mut th_keys: Vec<(i32, i32)> = best_thermo.keys().copied().collect();
    th_keys.sort();
    for key in th_keys {
        let (_, wgx64, wgz64, wx, wz, h) = best_thermo[&key];
        if lake_too_close(lakes, wx, wz, 55.0) {
            continue;
        }
        let count = 14 + (lake_rand(seed, "lake.thermo.n", wgx64, wgz64) * 9.0) as usize;
        let mut pools = Vec::with_capacity(count.min(22));
        for k in 0..count.min(22) {
            let kk = k as i64;
            let a =
                std::f64::consts::TAU * lake_rand(seed, "lake.thermo.a", wgx64 * 32 + kk, wgz64);
            let rr =
                8.0 + 42.0 * lake_rand(seed, "lake.thermo.dist", wgx64 * 32 + kk, wgz64).sqrt();
            let pcx = wx + a.cos() * rr;
            let pcz = wz + a.sin() * rr;
            if macro_river_near(work_h, acc, origin_x, origin_z, pcx, pcz, 3) {
                continue;
            }
            let pr = 4.0 + 6.0 * lake_rand(seed, "lake.thermo.r", wgx64 * 32 + kk, wgz64);
            let local_h = macro_h_at(raw_h, origin_x, origin_z, pcx, pcz);
            pools.push(LakePool {
                cx: pcx,
                cz: pcz,
                radius: pr,
                water_y: (local_h - 0.5).floor(),
                depth: 1.5 + 1.3 * lake_rand(seed, "lake.thermo.dp", wgx64 * 32 + kk, wgz64),
            });
        }
        if pools.is_empty() {
            continue;
        }
        lakes.push(LakeInstance {
            kind: LakeKind14::Thermokarst,
            cx: wx,
            cz: wz,
            radius: 55.0,
            water_y: (h - 1.0).floor(),
            depth: 2.0,
            flow_through: false,
            angle: 0.0,
            aspect: 1.0,
            inner_r: 0.0,
            special: true,
            pools,
            cut: None,
        });
    }

    let mut ce_keys: Vec<(i32, i32)> = best_cenote.keys().copied().collect();
    ce_keys.sort();
    for key in ce_keys {
        let (_, wgx64, wgz64, wx, wz, lo) = best_cenote[&key];
        if lake_too_close(lakes, wx, wz, 22.0) {
            continue;
        }
        let radius = 9.0 + 4.0 * lake_rand(seed, "lake.cenote.r", wgx64, wgz64);
        let water_y = (lo - 10.0).max(52.0).floor();
        let depth = 7.0 + 2.0 * lake_rand(seed, "lake.cenote.dp", wgx64, wgz64);
        lakes.push(LakeInstance {
            kind: LakeKind14::Cenote,
            cx: wx,
            cz: wz,
            radius,
            water_y,
            depth,
            flow_through: false,
            angle: 0.0,
            aspect: 1.0,
            inner_r: 0.0,
            special: true,
            pools: Vec::new(),
            cut: None,
        });
    }

    let mut sg_keys: Vec<(i32, i32)> = best_subglacial.keys().copied().collect();
    sg_keys.sort();
    for key in sg_keys {
        let (_, wgx64, wgz64, wx, wz, lo) = best_subglacial[&key];
        if lake_too_close(lakes, wx, wz, 34.0) {
            continue;
        }
        let radius = 22.0 + 8.0 * lake_rand(seed, "lake.subglacial.r", wgx64, wgz64);
        let water_y = (lo - 7.0).max(58.0).floor();
        lakes.push(LakeInstance {
            kind: LakeKind14::Subglacial,
            cx: wx,
            cz: wz,
            radius,
            water_y,
            depth: 7.0,
            flow_through: false,
            angle: 0.0,
            aspect: 1.0,
            inner_r: 0.0,
            special: true,
            pools: Vec::new(),
            cut: None,
        });
    }

    let mut me_keys: Vec<(i32, i32)> = best_meteor.keys().copied().collect();
    me_keys.sort();
    for key in me_keys {
        let (_, wgx64, wgz64, wx, wz, _lo, i) = best_meteor[&key];
        if lake_too_close(lakes, wx, wz, 44.0) {
            continue;
        }
        let radius = 30.0 + 10.0 * lake_rand(seed, "lake.meteor.r", wgx64, wgz64);
        let inner_r = 10.0 + 4.0 * lake_rand(seed, "lake.meteor.i", wgx64, wgz64);
        let median_rim_h = macro_ring_median_h(raw_h, origin_x, origin_z, wx, wz, radius);
        let water_y = (median_rim_h - 1.0).floor();
        let flow =
            macro_river_near(work_h, acc, origin_x, origin_z, wx, wz, 6) || acc[i] >= PF_RIVER_ACC;
        lakes.push(LakeInstance {
            kind: LakeKind14::Meteorite,
            cx: wx,
            cz: wz,
            radius,
            water_y,
            depth: 5.0 + 1.5 * lake_rand(seed, "lake.meteor.dp", wgx64, wgz64),
            flow_through: flow,
            angle: 0.0,
            aspect: 1.0,
            inner_r,
            special: true,
            pools: Vec::new(),
            cut: None,
        });
    }
}

struct PFloodSmoothChain {
    pts: Vec<PfaPoint>,
    pinned: Vec<bool>,
    min_x: f64,
    max_x: f64,
    min_z: f64,
    max_z: f64,
    from_lake: bool,
    src_w: Option<f64>,
    ends_ocean: bool,
}

fn smooth_pflood_chain(
    seed: i64,
    origin_x: i32,
    origin_z: i32,
    work_h: &[f64],
    raw_pts: Vec<PfaPoint>,
    raw_pinned: Vec<bool>,
) -> (Vec<PfaPoint>, Vec<bool>) {
    if raw_pts.len() < 3 {
        return (raw_pts, raw_pinned);
    }

    let h_at = |x: f64, z: f64| macro_h_at(work_h, origin_x, origin_z, x, z);

    // 1. 16 passes height-constrained Laplacian smoothing (pinning endpoints and junctions).
    let mut coords: Vec<(f64, f64)> = raw_pts.iter().map(|p| (p.x, p.z)).collect();
    let orig_h: Vec<f64> = coords.iter().map(|&(x, z)| h_at(x, z)).collect();
    for _ in 0..16 {
        let old = coords.clone();
        for k in 1..old.len() - 1 {
            if raw_pinned[k] {
                continue;
            }
            let cx = 0.5 * old[k].0 + 0.25 * (old[k - 1].0 + old[k + 1].0);
            let cz = 0.5 * old[k].1 + 0.25 * (old[k - 1].1 + old[k + 1].1);
            if h_at(cx, cz) <= orig_h[k] + 1.6 {
                coords[k] = (cx, cz);
            }
        }
    }

    // 2. 1 pass Chaikin subdivision (with height constraint) keeping pinned vertices exact.
    let mut sub_pts: Vec<PfaPoint> = Vec::with_capacity(coords.len() * 2);
    let mut sub_pin: Vec<bool> = Vec::with_capacity(coords.len() * 2);
    let push_unique =
        |out_p: &mut Vec<PfaPoint>, out_pin: &mut Vec<bool>, pt: PfaPoint, pin: bool| {
            if let Some(last) = out_p.last_mut() {
                if (last.x - pt.x).abs() <= 1e-6 && (last.z - pt.z).abs() <= 1e-6 {
                    if pin {
                        *out_pin.last_mut().expect("non-empty") = true;
                    }
                    return;
                }
            }
            out_p.push(pt);
            out_pin.push(pin);
        };

    push_unique(
        &mut sub_pts,
        &mut sub_pin,
        PfaPoint {
            x: coords[0].0,
            z: coords[0].1,
            acc: raw_pts[0].acc,
        },
        true,
    );
    for i in 0..coords.len() - 1 {
        let a = coords[i];
        let b = coords[i + 1];
        let acc_a = raw_pts[i].acc;
        let acc_b = raw_pts[i + 1].acc;
        let oh_a = orig_h[i];
        let oh_b = orig_h[i + 1];
        let pa = raw_pinned[i];
        let pb = raw_pinned[i + 1];

        if pa && pb {
            push_unique(
                &mut sub_pts,
                &mut sub_pin,
                PfaPoint {
                    x: b.0,
                    z: b.1,
                    acc: acc_b,
                },
                true,
            );
        } else if pa {
            let mx = 0.5 * (a.0 + b.0);
            let mz = 0.5 * (a.1 + b.1);
            let oh_m = 0.5 * (oh_a + oh_b);
            if h_at(mx, mz) <= oh_m + 1.6 {
                push_unique(
                    &mut sub_pts,
                    &mut sub_pin,
                    PfaPoint {
                        x: mx,
                        z: mz,
                        acc: 0.5 * (acc_a + acc_b),
                    },
                    false,
                );
            }
        } else if pb {
            let qx = 0.75 * a.0 + 0.25 * b.0;
            let qz = 0.75 * a.1 + 0.25 * b.1;
            let oh_q = 0.75 * oh_a + 0.25 * oh_b;
            let q = if h_at(qx, qz) <= oh_q + 1.6 {
                (qx, qz)
            } else {
                a
            };
            push_unique(
                &mut sub_pts,
                &mut sub_pin,
                PfaPoint {
                    x: q.0,
                    z: q.1,
                    acc: 0.75 * acc_a + 0.25 * acc_b,
                },
                false,
            );
            push_unique(
                &mut sub_pts,
                &mut sub_pin,
                PfaPoint {
                    x: b.0,
                    z: b.1,
                    acc: acc_b,
                },
                true,
            );
        } else {
            let qx = 0.75 * a.0 + 0.25 * b.0;
            let qz = 0.75 * a.1 + 0.25 * b.1;
            let oh_q = 0.75 * oh_a + 0.25 * oh_b;
            let q = if h_at(qx, qz) <= oh_q + 1.6 {
                (qx, qz)
            } else {
                a
            };
            push_unique(
                &mut sub_pts,
                &mut sub_pin,
                PfaPoint {
                    x: q.0,
                    z: q.1,
                    acc: 0.75 * acc_a + 0.25 * acc_b,
                },
                false,
            );

            let rx = 0.25 * a.0 + 0.75 * b.0;
            let rz = 0.25 * a.1 + 0.75 * b.1;
            let oh_r = 0.25 * oh_a + 0.75 * oh_b;
            let r = if h_at(rx, rz) <= oh_r + 1.6 {
                (rx, rz)
            } else {
                b
            };
            push_unique(
                &mut sub_pts,
                &mut sub_pin,
                PfaPoint {
                    x: r.0,
                    z: r.1,
                    acc: 0.25 * acc_a + 0.75 * acc_b,
                },
                false,
            );
        }
    }
    let last_raw = *raw_pts.last().expect("non-empty");
    let last_coord = *coords.last().expect("non-empty");
    push_unique(
        &mut sub_pts,
        &mut sub_pin,
        PfaPoint {
            x: last_coord.0,
            z: last_coord.1,
            acc: last_raw.acc,
        },
        true,
    );

    // Resample each span between pinned vertices at 6.0 blocks so junctions stay exact.
    let mut pts: Vec<PfaPoint> = Vec::with_capacity(sub_pts.len());
    let mut pinned: Vec<bool> = Vec::with_capacity(sub_pts.len());
    let mut span_start = 0_usize;
    for i in 1..sub_pts.len() {
        if sub_pin[i] || i + 1 == sub_pts.len() {
            let res = pfa_resample(&sub_pts[span_start..=i], 6.0);
            for (j, rp) in res.into_iter().enumerate() {
                if span_start > 0 && j == 0 {
                    continue;
                }
                let is_pin = span_start == 0 && j == 0;
                pts.push(rp);
                pinned.push(is_pin);
            }
            if let Some(last_pin) = pinned.last_mut() {
                *last_pin = sub_pin[i] || i + 1 == sub_pts.len();
            }
            span_start = i;
        }
    }
    if pts.len() < 3 {
        return (pts, pinned);
    }

    // 3. Organic meander on gentle flat plains + 4 final smoothing passes.
    let mut cum = vec![0.0_f64; pts.len()];
    for k in 1..pts.len() {
        cum[k] = cum[k - 1] + (pts[k].x - pts[k - 1].x).hypot(pts[k].z - pts[k - 1].z);
    }
    let res_orig_h: Vec<f64> = pts.iter().map(|p| h_at(p.x, p.z)).collect();

    let mut pin_dist_f = vec![f64::INFINITY; pts.len()];
    let mut pin_dist_b = vec![f64::INFINITY; pts.len()];
    for k in 0..pts.len() {
        if pinned[k] {
            pin_dist_f[k] = 0.0;
        } else if k > 0 {
            pin_dist_f[k] = pin_dist_f[k - 1] + (cum[k] - cum[k - 1]);
        }
    }
    for k in (0..pts.len()).rev() {
        if pinned[k] {
            pin_dist_b[k] = 0.0;
        } else if k + 1 < pts.len() {
            pin_dist_b[k] = pin_dist_b[k + 1] + (cum[k + 1] - cum[k]);
        }
    }

    let meander_seed = mix64((seed as u64) ^ 0xd6e8_feb8_6659_fd93);
    let orig_pts = pts.clone();
    for k in 1..pts.len() - 1 {
        if pinned[k] {
            continue;
        }
        let tx = orig_pts[k + 1].x - orig_pts[k - 1].x;
        let tz = orig_pts[k + 1].z - orig_pts[k - 1].z;
        let tl = tx.hypot(tz);
        if tl < 1e-6 {
            continue;
        }
        let nx = -tz / tl;
        let nz = tx / tl;

        let lo = k.saturating_sub(2);
        let hi = (k + 2).min(pts.len() - 1);
        let arc = (cum[hi] - cum[lo]).max(1.0);
        let slope = (res_orig_h[lo] - res_orig_h[hi]).abs() / arc;
        if slope >= 0.025 {
            continue;
        }
        let h_c = res_orig_h[k];
        let h_l = h_at(orig_pts[k].x + nx * 16.0, orig_pts[k].z + nz * 16.0);
        let h_r = h_at(orig_pts[k].x - nx * 16.0, orig_pts[k].z - nz * 16.0);
        if h_l > h_c + 2.2 || h_r > h_c + 2.2 {
            continue;
        }

        let pin_taper = smoothstep01(pin_dist_f[k].min(pin_dist_b[k]) / 36.0);
        let slope_taper = 1.0 - smoothstep01((slope - 0.017) / 0.008);
        let size_t = ((orig_pts[k].acc - f64::from(PF_RIVER_ACC)) / 2400.0).clamp(0.0, 1.0);
        let amp = 5.0 + 7.0 * size_t;
        let n = value_noise_2d(meander_seed, orig_pts[k].x / 120.0, orig_pts[k].z / 120.0);
        let off = amp * n * pin_taper * slope_taper;
        let cx = orig_pts[k].x + nx * off;
        let cz = orig_pts[k].z + nz * off;
        if h_at(cx, cz) <= h_c + 1.5 {
            pts[k].x = cx;
            pts[k].z = cz;
        } else {
            let hx = orig_pts[k].x + nx * (0.5 * off);
            let hz = orig_pts[k].z + nz * (0.5 * off);
            if h_at(hx, hz) <= h_c + 1.5 {
                pts[k].x = hx;
                pts[k].z = hz;
            }
        }
    }

    for _ in 0..4 {
        let old = pts.clone();
        for k in 1..old.len() - 1 {
            if pinned[k] {
                continue;
            }
            let cx = 0.5 * old[k].x + 0.25 * (old[k - 1].x + old[k + 1].x);
            let cz = 0.5 * old[k].z + 0.25 * (old[k - 1].z + old[k + 1].z);
            if h_at(cx, cz) <= res_orig_h[k] + 1.6 {
                pts[k].x = cx;
                pts[k].z = cz;
            }
        }
    }

    (pts, pinned)
}

fn build_pflood_smooth_chains(
    seed: i64,
    origin_x: i32,
    origin_z: i32,
    work_h: &[f64],
    parent: &[i32],
    acc: &[f32],
    lake_active: &[bool],
    lake_w: &[f64],
) -> Vec<PFloodSmoothChain> {
    let center = |idx: usize| -> (f64, f64) {
        let gx = idx % PF_G;
        let gz = idx / PF_G;
        (
            f64::from(origin_x + gx as i32 * PF_STEP + 4),
            f64::from(origin_z + gz as i32 * PF_STEP + 4),
        )
    };
    let cells = PF_G * PF_G;
    let river: Vec<bool> = (0..cells)
        .map(|i| work_h[i] >= 63.0 && !lake_active[i] && acc[i] >= PF_RIVER_ACC)
        .collect();
    let mut upcnt = vec![0_u8; cells];
    let mut from_lake = vec![false; cells];
    for v in 0..cells {
        let p = parent[v];
        if p < 0 {
            continue;
        }
        let pu = p as usize;
        if !river[pu] {
            continue;
        }
        if river[v] {
            upcnt[pu] = upcnt[pu].saturating_add(1);
        }
        if lake_active[v] {
            from_lake[pu] = true;
        }
    }
    let mut starts: Vec<usize> = Vec::new();
    for i in 0..cells {
        if river[i] && (from_lake[i] || upcnt[i] == 0) {
            starts.push(i);
        }
    }
    // Sort starts by descending mouth flow accumulation so main stems are smoothed first
    // and tributaries snap cleanly onto their smoothed coordinates.
    let mouth_acc = |start: usize| -> f32 {
        let mut cur = start;
        let mut best = acc[cur];
        for _ in 0..cells {
            let p = parent[cur];
            if p < 0 {
                break;
            }
            let pu = p as usize;
            if !river[pu] {
                break;
            }
            cur = pu;
            best = best.max(acc[cur]);
        }
        best
    };
    let mut start_keys: Vec<(usize, f32, bool)> = starts
        .into_iter()
        .map(|s| (s, mouth_acc(s), from_lake[s]))
        .collect();
    start_keys.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| b.2.cmp(&a.2)));

    let mut covered = vec![false; cells];
    let mut snapped_pos: Vec<Option<(f64, f64)>> = vec![None; cells];
    let mut out = Vec::new();
    for (start, _, _) in start_keys {
        if covered[start] {
            continue;
        }
        let (src_lake_cell, src_w) = if from_lake[start] {
            let sx = (start % PF_G) as i32;
            let sz = (start / PF_G) as i32;
            let mut best: Option<(f64, usize)> = None;
            for &(dx, dz, _) in &PF_DIRS {
                let nx = sx + dx;
                let nz = sz + dz;
                if nx < 0 || nz < 0 || nx >= PF_G as i32 || nz >= PF_G as i32 {
                    continue;
                }
                let v = nz as usize * PF_G + nx as usize;
                if lake_active[v] && parent[v] == start as i32 {
                    let wl = lake_w[v];
                    if best.is_none_or(|(bw, _)| wl < bw) {
                        best = Some((wl, v));
                    }
                }
            }
            match best {
                Some((wl, cell)) => (Some(cell), Some(wl)),
                None => (None, None),
            }
        } else {
            (None, None)
        };

        let mut chain: Vec<PfaPoint> = Vec::new();
        let mut raw_cells: Vec<Option<usize>> = Vec::new();
        if let Some(sc) = src_lake_cell {
            let (lx, lz) = center(sc);
            chain.push(PfaPoint {
                x: lx,
                z: lz,
                acc: f64::from(acc[sc]),
            });
            raw_cells.push(None);
        }
        let mut ends_ocean = false;
        let mut cur = start;
        loop {
            if covered[cur] {
                let (tx, tz) = snapped_pos[cur].unwrap_or_else(|| center(cur));
                if chain
                    .last()
                    .is_none_or(|p| (p.x - tx).abs() > 1e-6 || (p.z - tz).abs() > 1e-6)
                {
                    chain.push(PfaPoint {
                        x: tx,
                        z: tz,
                        acc: f64::from(acc[cur]),
                    });
                    raw_cells.push(None);
                } else if let Some(last) = chain.last_mut() {
                    last.x = tx;
                    last.z = tz;
                }
                break;
            }
            covered[cur] = true;
            let (cx, cz) = center(cur);
            chain.push(PfaPoint {
                x: cx,
                z: cz,
                acc: f64::from(acc[cur]),
            });
            raw_cells.push(Some(cur));
            let p = parent[cur];
            if p < 0 {
                break;
            }
            let pu = p as usize;
            if river[pu] {
                cur = pu;
                continue;
            }
            if work_h[pu] < 63.0 {
                ends_ocean = true;
            }
            let (tx, tz) = center(pu);
            let last_acc = chain.last().map(|q| q.acc).unwrap_or(1.0);
            if chain
                .last()
                .is_none_or(|q| (q.x - tx).abs() > 1e-6 || (q.z - tz).abs() > 1e-6)
            {
                chain.push(PfaPoint {
                    x: tx,
                    z: tz,
                    acc: last_acc,
                });
                raw_cells.push(None);
            }
            break;
        }
        if chain.len() < 2 {
            continue;
        }
        // Only pin the two endpoints so main stems & breach paths curve freely without straight breaks.
        let mut chain_pin = vec![false; chain.len()];
        chain_pin[0] = true;
        if let Some(lp) = chain_pin.last_mut() {
            *lp = true;
        }

        let orig_pts: Vec<(f64, f64)> = chain.iter().map(|p| (p.x, p.z)).collect();
        let (pts, pinned) = smooth_pflood_chain(seed, origin_x, origin_z, work_h, chain, chain_pin);
        if pts.len() < 2 {
            continue;
        }
        // Drop short blunt river spurs (< 110 blocks) unless linking a lake or reaching the ocean.
        let total_len: f64 = pts
            .windows(2)
            .map(|seg| (seg[1].x - seg[0].x).hypot(seg[1].z - seg[0].z))
            .sum();
        if total_len < 110.0 && !from_lake[start] && !ends_ocean {
            continue;
        }
        // Record smoothed anchor position for every owned river cell so tributaries join seamlessly.
        for (ri, cell_opt) in raw_cells.iter().enumerate() {
            let Some(cell) = *cell_opt else {
                continue;
            };
            let (ox, oz) = orig_pts[ri];
            let mut best_d2 = f64::INFINITY;
            let mut best_q = (pts[0].x, pts[0].z);
            for seg in pts.windows(2) {
                let dx = seg[1].x - seg[0].x;
                let dz = seg[1].z - seg[0].z;
                let len2 = dx * dx + dz * dz;
                let t = if len2 > 1e-12 {
                    (((ox - seg[0].x) * dx + (oz - seg[0].z) * dz) / len2).clamp(0.0, 1.0)
                } else {
                    0.0
                };
                let qx = seg[0].x + dx * t;
                let qz = seg[0].z + dz * t;
                let d2 = (ox - qx).powi(2) + (oz - qz).powi(2);
                if d2 < best_d2 {
                    best_d2 = d2;
                    best_q = (qx, qz);
                }
            }
            snapped_pos[cell] = Some(best_q);
        }
        let mut min_x = f64::INFINITY;
        let mut max_x = f64::NEG_INFINITY;
        let mut min_z = f64::INFINITY;
        let mut max_z = f64::NEG_INFINITY;
        for p in &pts {
            min_x = min_x.min(p.x);
            max_x = max_x.max(p.x);
            min_z = min_z.min(p.z);
            max_z = max_z.max(p.z);
        }
        out.push(PFloodSmoothChain {
            pts,
            pinned,
            min_x,
            max_x,
            min_z,
            max_z,
            from_lake: from_lake[start],
            src_w,
            ends_ocean,
        });
    }
    out
}

struct PFloodMacro {
    seed: u64,
    origin_x: i32,
    origin_z: i32,
    raw_h: Vec<f64>,
    work_h: Vec<f64>,
    lake_active: Vec<bool>,
    lake_w: Vec<f64>,
    lake_kind: Vec<u8>,
    lake_depth: Vec<f32>,
    lake_flow: Vec<bool>,
    smooth_chains: Vec<PFloodSmoothChain>,
    lakes: Vec<LakeInstance>,
}

impl PFloodMacro {
    fn build(g: &Generator, snap_x: i32, snap_z: i32, breach: bool) -> Self {
        let origin_x = snap_x - PF_HALF;
        let origin_z = snap_z - PF_HALF;
        let seed_i64 = g.seed() as i64;
        let cells = PF_G * PF_G;
        let mut raw_h = vec![63.0_f64; cells];
        for gz in 0..PF_G {
            let wz = origin_z + gz as i32 * PF_STEP + 4;
            for gx in 0..PF_G {
                let wx = origin_x + gx as i32 * PF_STEP + 4;
                let h = g
                    .dry_surface_at(f64::from(wx), f64::from(wz))
                    .ok()
                    .flatten()
                    .unwrap_or(63.0);
                raw_h[gz * PF_G + gx] = h;
            }
        }

        let mut work_h = raw_h.clone();
        let result = if breach {
            let mut in_comp = vec![false; cells];
            for _ in 0..2 {
                let pass = run_priority_flood(&work_h, seed_i64, origin_x, origin_z);
                let mut order: Vec<usize> = (0..pass.basins.len()).collect();
                order.sort_by(|&a, &b| {
                    pass.basins[b]
                        .min_level
                        .total_cmp(&pass.basins[a].min_level)
                });
                for bi in order {
                    let basin = &pass.basins[bi];
                    if basin.min_level > 95.0 {
                        continue;
                    }
                    // Preserve coastal lagoons near the ocean instead of breaching them away.
                    if basin.min_level <= 65.5
                        && basin.area >= 16
                        && basin.area <= 250
                        && basin_near_ocean(&raw_h, &basin.cells, 5)
                    {
                        continue;
                    }
                    let candidate =
                        basin.max_depth <= 7.5 || (basin.area >= 180 && basin.max_depth <= 14.0);
                    if !candidate {
                        continue;
                    }
                    let max_allowed_barrier = if basin.area >= 180 { 10.0 } else { 6.5 };
                    for &c in &basin.cells {
                        in_comp[c] = true;
                    }
                    let path = breach_target_path(
                        &work_h,
                        basin,
                        max_allowed_barrier,
                        &in_comp,
                        seed_i64,
                        origin_x,
                        origin_z,
                    );
                    for &c in &basin.cells {
                        in_comp[c] = false;
                    }
                    if let Some(path) = path {
                        apply_breach_path(
                            &mut work_h,
                            &path,
                            basin.pit_h,
                            seed_i64,
                            origin_x,
                            origin_z,
                        );
                    }
                }
            }
            // 2 passes of 3x3 Gaussian smoothing over the breach delta field to remove hard valley lips.
            let mut delta: Vec<f64> = (0..cells)
                .map(|i| (work_h[i] - raw_h[i]).min(0.0))
                .collect();
            let mut next_delta = vec![0.0_f64; cells];
            for _ in 0..2 {
                for gz in 0..PF_G {
                    let zm = gz.saturating_sub(1) * PF_G;
                    let z0 = gz * PF_G;
                    let zp = (gz + 1).min(PF_G - 1) * PF_G;
                    for gx in 0..PF_G {
                        let xm = gx.saturating_sub(1);
                        let xp = (gx + 1).min(PF_G - 1);
                        let sum = 4.0 * delta[z0 + gx]
                            + 2.0
                                * (delta[z0 + xm]
                                    + delta[z0 + xp]
                                    + delta[zm + gx]
                                    + delta[zp + gx])
                            + (delta[zm + xm] + delta[zm + xp] + delta[zp + xm] + delta[zp + xp]);
                        next_delta[z0 + gx] = sum / 16.0;
                    }
                }
                std::mem::swap(&mut delta, &mut next_delta);
            }
            for i in 0..cells {
                work_h[i] = raw_h[i] + delta[i].min(0.0);
            }
            run_priority_flood(&work_h, seed_i64, origin_x, origin_z)
        } else {
            run_priority_flood(&work_h, seed_i64, origin_x, origin_z)
        };

        let mut lake_active = vec![false; cells];
        let mut lake_w = vec![0.0_f64; cells];
        let mut lake_kind = vec![0_u8; cells];
        let mut lake_depth = vec![0.0_f32; cells];
        let mut lake_flow = vec![false; cells];
        let mut lakes = Vec::new();
        // Collect natural lake candidates, sort by area * max_depth descending, and deduplicate
        // small clusters within 320 blocks of an already accepted lake of the same kind.
        let mut candidates = Vec::new();
        for (bi, basin) in result.basins.iter().enumerate() {
            let Some((kind, radius, aspect, angle, depth, flow)) = classify_natural_lake(
                g,
                g.seed(),
                origin_x,
                origin_z,
                &raw_h,
                &work_h,
                &result.acc,
                basin,
                bi,
            ) else {
                continue;
            };
            let mut cx = 0.0;
            let mut cz = 0.0;
            for &c in &basin.cells {
                cx += f64::from(origin_x + (c % PF_G) as i32 * PF_STEP + 4);
                cz += f64::from(origin_z + (c / PF_G) as i32 * PF_STEP + 4);
            }
            let inv = 1.0 / basin.cells.len().max(1) as f64;
            cx *= inv;
            cz *= inv;
            let score = basin.area as f64 * basin.max_depth;
            candidates.push((bi, kind, cx, cz, radius, aspect, angle, depth, flow, score));
        }
        candidates.sort_by(|a, b| b.9.total_cmp(&a.9));
        let mut accepted_natural: Vec<(LakeKind14, f64, f64)> = Vec::new();
        for (bi, kind, cx, cz, radius, aspect, angle, depth, flow, _score) in candidates {
            let basin = &result.basins[bi];
            if basin.area < 40
                && accepted_natural
                    .iter()
                    .any(|&(ak, ax, az)| ak == kind && (cx - ax).hypot(cz - az) < 320.0)
            {
                continue;
            }
            let w = basin.min_level.floor().max(63.0);
            for &c in &basin.cells {
                lake_active[c] = true;
                lake_w[c] = w;
                lake_kind[c] = kind.code();
                lake_depth[c] = depth as f32;
                lake_flow[c] = flow;
            }
            accepted_natural.push((kind, cx, cz));
            lakes.push(LakeInstance {
                kind,
                cx,
                cz,
                radius,
                water_y: w,
                depth,
                flow_through: flow,
                angle,
                aspect,
                inner_r: 0.0,
                special: false,
                pools: Vec::new(),
                cut: None,
            });
        }
        let smooth_chains = build_pflood_smooth_chains(
            seed_i64,
            origin_x,
            origin_z,
            &work_h,
            &result.parent,
            &result.acc,
            &lake_active,
            &lake_w,
        );
        place_river_lakes(
            g.seed(),
            origin_x,
            origin_z,
            &raw_h,
            &work_h,
            &smooth_chains,
            &mut lakes,
        );
        place_flat_lakes(
            g,
            g.seed(),
            origin_x,
            origin_z,
            &raw_h,
            &work_h,
            &result.acc,
            &mut lakes,
        );

        Self {
            seed: g.seed(),
            origin_x,
            origin_z,
            raw_h,
            work_h,
            lake_active,
            lake_w,
            lake_kind,
            lake_depth,
            lake_flow,
            smooth_chains,
            lakes,
        }
    }

    fn breach_delta_bilinear(&self, wx: f64, wz: f64) -> f64 {
        let fx = ((wx - f64::from(self.origin_x) - 4.0) / f64::from(PF_STEP))
            .clamp(0.0, (PF_G - 1) as f64);
        let fz = ((wz - f64::from(self.origin_z) - 4.0) / f64::from(PF_STEP))
            .clamp(0.0, (PF_G - 1) as f64);
        let x0 = fx.floor() as usize;
        let z0 = fz.floor() as usize;
        let x1 = (x0 + 1).min(PF_G - 1);
        let z1 = (z0 + 1).min(PF_G - 1);
        let tx = fx - x0 as f64;
        let tz = fz - z0 as f64;
        let d_at = |gx: usize, gz: usize| -> f64 {
            let i = gz * PF_G + gx;
            (self.work_h[i] - self.raw_h[i]).min(0.0)
        };
        let d00 = d_at(x0, z0);
        let d10 = d_at(x1, z0);
        let d01 = d_at(x0, z1);
        let d11 = d_at(x1, z1);
        let d0 = d00 + (d10 - d00) * tx;
        let d1 = d01 + (d11 - d01) * tx;
        (d0 + (d1 - d0) * tz).min(0.0)
    }
}

struct PFloodField {
    ox: i32,
    oz: i32,
    w: usize,
    h: usize,
    sy: Vec<f32>,
    cols: Vec<Option<WaterColumn>>,
    offset: Vec<f32>,
    calm: Vec<f32>,
    neg_scale: Vec<f32>,
    floor_y: Vec<f32>,
    d_wet: Vec<f32>,
    valley_factor: bool,
    fx0: i32,
    fz0: i32,
    fnx: usize,
    fnz: usize,
    factor_grid: Vec<f32>,
    lakes: Vec<LakeInstance>,
}

#[derive(Clone, Copy)]
struct PfaPoint {
    x: f64,
    z: f64,
    acc: f64,
}

struct PfaSeg {
    ax: f64,
    az: f64,
    bx: f64,
    bz: f64,
    level_a: f64,
    level_b: f64,
    hw_a: f64,
    hw_b: f64,
    depth_a: f64,
    depth_b: f64,
    flow: FlowClass,
}

fn river_hw(acc: f64) -> f64 {
    let excess = (acc - f64::from(PF_RIVER_ACC)).max(0.0);
    (1.5 + 0.24 * excess.powf(0.36)).clamp(1.5, 9.5)
}

fn river_depth(acc: f64) -> f64 {
    let excess = (acc - f64::from(PF_RIVER_ACC)).max(0.0);
    (1.6 + 0.18 * excess.powf(0.28)).clamp(1.6, 4.5)
}

fn river_w_top(level: f64) -> i32 {
    if level <= 63.0 {
        62
    } else {
        (level.floor() as i32).max(62)
    }
}

fn pfa_seg_dist(ax: f64, az: f64, bx: f64, bz: f64, px: f64, pz: f64) -> (f64, f64) {
    let dx = bx - ax;
    let dz = bz - az;
    let len2 = dx * dx + dz * dz;
    if len2 < 1e-12 {
        return (((px - ax).powi(2) + (pz - az).powi(2)).sqrt(), 0.0);
    }
    let t = (((px - ax) * dx + (pz - az) * dz) / len2).clamp(0.0, 1.0);
    let qx = ax + dx * t;
    let qz = az + dz * t;
    (((px - qx).powi(2) + (pz - qz).powi(2)).sqrt(), t)
}

fn pfa_resample(pts: &[PfaPoint], step: f64) -> Vec<PfaPoint> {
    if pts.len() < 2 {
        return pts.to_vec();
    }
    let mut out = Vec::new();
    out.push(pts[0]);
    let mut accum = 0.0_f64;
    let mut target = step;
    for i in 1..pts.len() {
        let a = pts[i - 1];
        let b = pts[i];
        let dx = b.x - a.x;
        let dz = b.z - a.z;
        let seg_len = (dx * dx + dz * dz).sqrt();
        if seg_len < 1e-9 {
            continue;
        }
        while target <= accum + seg_len + 1e-9 {
            let t = ((target - accum) / seg_len).clamp(0.0, 1.0);
            out.push(PfaPoint {
                x: a.x + dx * t,
                z: a.z + dz * t,
                acc: a.acc + (b.acc - a.acc) * t,
            });
            target += step;
        }
        accum += seg_len;
    }
    let last = *pts.last().expect("non-empty");
    if out
        .last()
        .is_none_or(|p| (p.x - last.x).abs() > 1e-6 || (p.z - last.z).abs() > 1e-6)
    {
        out.push(last);
    }
    out
}

fn shore_micro_h(seed: u64, wx: f64, wz: f64) -> f64 {
    let s0 = mix64(seed ^ 0x517c_c1b7_2722_0a95);
    let s1 = mix64(seed ^ 0x94d0_49bb_1331_11eb);
    let s2 = mix64(seed ^ 0x9e37_79b9_7f4a_7c15);
    let n0 = value_noise_2d(s0, wx / 28.0, wz / 28.0);
    let n1 = value_noise_2d(s1, wx / 12.0, wz / 12.0);
    let n2 = value_noise_2d(s2, wx / 5.0, wz / 5.0);
    (0.55 * n0 + 0.30 * n1 + 0.15 * n2).clamp(-1.0, 1.0)
}

impl PFloodField {
    fn new(ox: i32, oz: i32, w: usize, h: usize, valley_factor: bool) -> Self {
        Self {
            ox,
            oz,
            w,
            h,
            sy: vec![63.0; w * h],
            cols: vec![None; w * h],
            offset: vec![0.0; w * h],
            calm: vec![1.0; w * h],
            neg_scale: vec![1.0; w * h],
            floor_y: vec![f32::NAN; w * h],
            d_wet: vec![f32::INFINITY; w * h],
            valley_factor,
            fx0: 0,
            fz0: 0,
            fnx: 0,
            fnz: 0,
            factor_grid: Vec::new(),
            lakes: Vec::new(),
        }
    }

    fn idx(&self, x: i32, z: i32) -> Option<usize> {
        let ix = x - self.ox;
        let iz = z - self.oz;
        if ix < 0 || iz < 0 {
            return None;
        }
        let (ix, iz) = (ix as usize, iz as usize);
        if ix >= self.w || iz >= self.h {
            return None;
        }
        Some(iz * self.w + ix)
    }

    fn sy_at(&self, x: i32, z: i32) -> f32 {
        self.idx(x, z).map(|i| self.sy[i]).unwrap_or(63.0)
    }

    fn col_at(&self, x: i32, z: i32) -> Option<WaterColumn> {
        self.idx(x, z).and_then(|i| self.cols[i])
    }

    fn factor_at(&self, x: i32, z: i32) -> f32 {
        if self.factor_grid.is_empty() {
            return 0.0;
        }
        let ix = ((x - self.fx0) / 4).clamp(0, self.fnx as i32 - 1) as usize;
        let iz = ((z - self.fz0) / 4).clamp(0, self.fnz as i32 - 1) as usize;
        self.factor_grid[iz * self.fnx + ix]
    }

    fn build(
        g: &Generator,
        m: &PFloodMacro,
        seed: i64,
        x0: i32,
        z0: i32,
        n: usize,
        valley_factor: bool,
    ) -> Self {
        const PAD: i32 = 8;
        let ox = x0 - PAD;
        let oz = z0 - PAD;
        let w = n + PAD as usize * 2;
        let h = n + PAD as usize * 2;
        let mut f = Self::new(ox, oz, w, h, valley_factor);
        let s0 = S0Grid::build(
            g,
            f64::from(ox) - 16.0,
            f64::from(ox + w as i32) + 16.0,
            f64::from(oz) - 16.0,
            f64::from(oz + h as i32) + 16.0,
        );
        // Check whether any active lake macro cell can influence this chunk (+/- 3 cells).
        let mgx_min = ((ox - m.origin_x).div_euclid(PF_STEP) - 3).clamp(0, PF_G as i32 - 1);
        let mgx_max =
            ((ox + w as i32 - m.origin_x).div_euclid(PF_STEP) + 3).clamp(0, PF_G as i32 - 1);
        let mgz_min = ((oz - m.origin_z).div_euclid(PF_STEP) - 3).clamp(0, PF_G as i32 - 1);
        let mgz_max =
            ((oz + h as i32 - m.origin_z).div_euclid(PF_STEP) + 3).clamp(0, PF_G as i32 - 1);
        let mut any_lake_near = false;
        'lk: for mz in mgz_min..=mgz_max {
            for mx in mgx_min..=mgx_max {
                if m.lake_active[mz as usize * PF_G + mx as usize] {
                    any_lake_near = true;
                    break 'lk;
                }
            }
        }
        let shore_seed = subseed(seed as u64, "lake.shore.micro");
        let mut base = vec![0.0_f32; w * h];
        for iz in 0..h {
            let wz = oz + iz as i32;
            let mgz = (wz - m.origin_z).div_euclid(PF_STEP);
            for ix in 0..w {
                let wx = ox + ix as i32;
                let mut h0 = s0.sample(f64::from(wx), f64::from(wz))
                    + m.breach_delta_bilinear(f64::from(wx), f64::from(wz));
                if any_lake_near {
                    let mgx = (wx - m.origin_x).div_euclid(PF_STEP);
                    let mut best_band = 0.0_f64;
                    for dz in -3_i32..=3 {
                        let nz = mgz + dz;
                        if nz < 0 || nz >= PF_G as i32 {
                            continue;
                        }
                        for dx in -3_i32..=3 {
                            let nx = mgx + dx;
                            if nx < 0 || nx >= PF_G as i32 {
                                continue;
                            }
                            let mi = nz as usize * PF_G + nx as usize;
                            if !m.lake_active[mi] {
                                continue;
                            }
                            let cx = f64::from(m.origin_x + nx * PF_STEP + 4);
                            let cz = f64::from(m.origin_z + nz * PF_STEP + 4);
                            let dist_b = (f64::from(wx) - cx).hypot(f64::from(wz) - cz);
                            if dist_b >= 22.0 {
                                continue;
                            }
                            let diff = (h0 - m.lake_w[mi]).abs();
                            if diff < 8.0 {
                                let r_falloff = smoothstep01(1.0 - dist_b / 22.0);
                                let h_falloff = (1.0 - diff / 8.0).clamp(0.0, 1.0);
                                let band = h_falloff * h_falloff * r_falloff;
                                if band > best_band {
                                    best_band = band;
                                }
                            }
                        }
                    }
                    if best_band > 0.0 {
                        h0 += 1.45
                            * best_band
                            * shore_micro_h(shore_seed, f64::from(wx), f64::from(wz));
                    }
                }
                let i = iz * w + ix;
                base[i] = h0 as f32;
                f.sy[i] = h0 as f32;
            }
        }

        // Natural lakes: 1-block BFS flood-fill from active macro cells to the real shoreline
        // contour (no 8x8 grid clipping or 90-degree edges).
        let wh = w * h;
        let mut lake_mi = vec![usize::MAX; wh];
        let mut lake_w_px = vec![0.0_f64; wh];
        let mut flood_steps = vec![u8::MAX; wh];
        let mut flood_q: VecDeque<usize> = VecDeque::new();
        for iz in 0..h {
            let wz = oz + iz as i32;
            let mgz = (wz - m.origin_z).div_euclid(PF_STEP);
            if mgz < 0 || mgz >= PF_G as i32 {
                continue;
            }
            for ix in 0..w {
                let wx = ox + ix as i32;
                let mgx = (wx - m.origin_x).div_euclid(PF_STEP);
                if mgx < 0 || mgx >= PF_G as i32 {
                    continue;
                }
                let mi = mgz as usize * PF_G + mgx as usize;
                if !m.lake_active[mi] {
                    continue;
                }
                let i = iz * w + ix;
                if f64::from(base[i]) < m.lake_w[mi] + 0.15 {
                    lake_mi[i] = mi;
                    lake_w_px[i] = m.lake_w[mi];
                    flood_steps[i] = 0;
                    flood_q.push_back(i);
                }
            }
        }
        while let Some(i) = flood_q.pop_front() {
            let steps = flood_steps[i];
            if steps >= 20 {
                continue;
            }
            let mi = lake_mi[i];
            let wl = lake_w_px[i];
            let ix = i % w;
            let iz = i / w;
            for &(dx, dz) in &[(1_i32, 0_i32), (-1, 0), (0, 1), (0, -1)] {
                let nx = ix as i32 + dx;
                let nz = iz as i32 + dz;
                if nx < 0 || nz < 0 || nx >= w as i32 || nz >= h as i32 {
                    continue;
                }
                let ni = nz as usize * w + nx as usize;
                if lake_mi[ni] == usize::MAX && f64::from(base[ni]) < wl + 0.15 {
                    lake_mi[ni] = mi;
                    lake_w_px[ni] = wl;
                    flood_steps[ni] = steps + 1;
                    flood_q.push_back(ni);
                }
            }
        }

        // Inward BFS distance from the dry shoreline (capped at 16 blocks) so beds slope gently.
        let mut in_shore_dist = vec![u8::MAX; wh];
        let mut shore_q: VecDeque<usize> = VecDeque::new();
        for iz in 0..h {
            for ix in 0..w {
                let i = iz * w + ix;
                if lake_mi[i] != usize::MAX {
                    continue;
                }
                let mut touches_wet = false;
                for &(dx, dz) in &[(1_i32, 0_i32), (-1, 0), (0, 1), (0, -1)] {
                    let nx = ix as i32 + dx;
                    let nz = iz as i32 + dz;
                    if nx < 0 || nz < 0 || nx >= w as i32 || nz >= h as i32 {
                        continue;
                    }
                    if lake_mi[nz as usize * w + nx as usize] != usize::MAX {
                        touches_wet = true;
                        break;
                    }
                }
                if touches_wet {
                    in_shore_dist[i] = 0;
                    shore_q.push_back(i);
                }
            }
        }
        while let Some(i) = shore_q.pop_front() {
            let d = in_shore_dist[i];
            if d >= 40 {
                continue;
            }
            let ix = i % w;
            let iz = i / w;
            for &(dx, dz) in &[(1_i32, 0_i32), (-1, 0), (0, 1), (0, -1)] {
                let nx = ix as i32 + dx;
                let nz = iz as i32 + dz;
                if nx < 0 || nz < 0 || nx >= w as i32 || nz >= h as i32 {
                    continue;
                }
                let ni = nz as usize * w + nx as usize;
                if lake_mi[ni] != usize::MAX && in_shore_dist[ni] == u8::MAX {
                    in_shore_dist[ni] = d + 1;
                    shore_q.push_back(ni);
                }
            }
        }

        let s0_sw = mix64(subseed(seed as u64, "swamp.hummock.0"));
        let s1_sw = mix64(subseed(seed as u64, "swamp.hummock.1"));
        let s_bed0 = mix64(subseed(seed as u64, "lake.bed.0"));
        let s_bed1 = mix64(subseed(seed as u64, "lake.bed.1"));
        let s_bed2 = mix64(subseed(seed as u64, "lake.bed.2"));
        for iz in 0..h {
            let wz = oz + iz as i32;
            for ix in 0..w {
                let i = iz * w + ix;
                let mi = lake_mi[i];
                if mi == usize::MAX {
                    continue;
                }
                let wx = ox + ix as i32;
                let w_level = lake_w_px[i];
                let sy0 = f64::from(base[i]);
                let Some(kind) = LakeKind14::from_u8(m.lake_kind[mi]) else {
                    continue;
                };
                let depth = f64::from(m.lake_depth[mi]).max(0.8);
                let w_top = w_level.floor() as i32;
                let start = sy0.min(w_level - 0.15);
                let target = w_level - depth;
                let div = if matches!(kind, LakeKind14::TectonicFjord | LakeKind14::AlpineCirque) {
                    16.0
                } else {
                    24.0
                };
                let in_d = f64::from(in_shore_dist[i]);
                let shore_t = smoothstep01((in_d - 1.0) / div).powf(1.4);
                let eff_blend = 0.45 * shore_t;
                let mut bed = start - (start - target).max(0.0) * eff_blend;
                let bed_n = (0.55
                    * value_noise_2d(s_bed0, f64::from(wx) / 44.0, f64::from(wz) / 44.0)
                    + 0.30 * value_noise_2d(s_bed1, f64::from(wx) / 18.0, f64::from(wz) / 18.0)
                    + 0.15 * value_noise_2d(s_bed2, f64::from(wx) / 8.0, f64::from(wz) / 8.0))
                .clamp(-1.0, 1.0);
                let undul_w = smoothstep01((in_d - 1.5) / 10.0);
                bed += undul_w * (0.35 * depth + 1.6) * bed_n;
                bed = bed.min(w_level - 0.35);
                // Organic mossy/muddy swamp hummock islands (smooth 2-octave noise, no checkerboard).
                if kind == LakeKind14::Swamp && !m.lake_flow[mi] {
                    let n0 = value_noise_2d(s0_sw, f64::from(wx) / 16.0, f64::from(wz) / 16.0);
                    let n1 = value_noise_2d(s1_sw, f64::from(wx) / 7.0, f64::from(wz) / 7.0);
                    let sw_n = 0.70 * n0 + 0.30 * n1;
                    if sw_n > 0.42 {
                        let h_hum = w_level + (sw_n - 0.42) * 2.2;
                        f.sy[i] = h_hum.min(w_level + 1.0) as f32;
                        continue;
                    } else if sw_n > 0.25 {
                        bed = bed.max(w_level - 0.9);
                    }
                }
                f.sy[i] = bed as f32;
                let bed_i = bed.round() as i32;
                let (bed_mat, shore_mat) = lake_kind_materials(kind);
                let flow = if m.lake_flow[mi] {
                    FlowClass::Riffle
                } else {
                    FlowClass::Calm
                };
                f.cols[i] = Some(WaterColumn {
                    level: w_top + 1,
                    bed: bed_i,
                    surface: bed_i,
                    kind: SurfaceKind::Lake,
                    body: lake_kind_body(kind),
                    flow,
                    bed_mat,
                    shore_mat,
                    shore_level: w_top.clamp(0, u16::MAX as i32) as u16,
                    ..WaterColumn::default()
                });
            }
        }

        let s0_max_x = s0.x0 + (s0.nx as f64 - 1.0) * s0.step;
        let s0_max_z = s0.z0 + (s0.nz as f64 - 1.0) * s0.step;
        let s0_at = |x: f64, z: f64| -> f64 {
            let h = if x >= s0.x0 && x <= s0_max_x && z >= s0.z0 && z <= s0_max_z {
                s0.sample(x, z)
            } else {
                g.dry_surface_at(x, z).ok().flatten().unwrap_or(63.0)
            };
            h + m.breach_delta_bilinear(x, z)
        };

        let mut segs: Vec<PfaSeg> = Vec::new();
        let near_x0 = f64::from(ox) - 48.0;
        let near_x1 = f64::from(ox + w as i32) + 48.0;
        let near_z0 = f64::from(oz) - 48.0;
        let near_z1 = f64::from(oz + h as i32) + 48.0;

        for ch in &m.smooth_chains {
            if ch.pts.len() < 2
                || ch.max_x < near_x0
                || ch.min_x > near_x1
                || ch.max_z < near_z0
                || ch.min_z > near_z1
            {
                continue;
            }

            let mut pts = ch.pts.clone();
            let mut hws: Vec<f64> = pts.iter().map(|p| river_hw(p.acc)).collect();
            if !ch.from_lake {
                for (k, hw) in hws.iter_mut().enumerate() {
                    *hw *= 0.35 + 0.65 * smoothstep01(k as f64 / 4.0);
                }
            }

            // Steep-slope talweg snap only (max +-3 blocks); keep flat-plain splines smooth.
            let mut snapped = vec![false; pts.len()];
            let mut any_snapped = false;
            for k in 1..pts.len().saturating_sub(1) {
                if ch.pinned.get(k).copied().unwrap_or(false) {
                    continue;
                }
                let tx = pts[k + 1].x - pts[k - 1].x;
                let tz = pts[k + 1].z - pts[k - 1].z;
                let tl = (tx * tx + tz * tz).sqrt();
                if tl < 1e-9 {
                    continue;
                }
                let nx = -tz / tl;
                let nz = tx / tl;
                let (x, z) = (pts[k].x, pts[k].z);
                let hw = hws[k];
                let ls = s0_at(x + nx * hw, z + nz * hw);
                let rs = s0_at(x - nx * hw, z - nz * hw);
                let cross_diff = ls.max(rs) - ls.min(rs);
                let along_slope =
                    (s0_at(pts[k - 1].x, pts[k - 1].z) - s0_at(pts[k + 1].x, pts[k + 1].z)).abs()
                        / tl.max(1.0);
                if cross_diff < 2.5 && along_slope < 0.035 {
                    continue;
                }
                let mut best_off = 0.0_f64;
                let mut best_score = s0_at(x, z);
                for step_off in -3..=3 {
                    let off = step_off as f64;
                    let score = s0_at(x + nx * off, z + nz * off) + 0.04 * off.abs();
                    if score < best_score {
                        best_score = score;
                        best_off = off;
                    }
                }
                if best_off.abs() > 0.0 {
                    pts[k].x = x + nx * best_off;
                    pts[k].z = z + nz * best_off;
                    snapped[k] = true;
                    any_snapped = true;
                }
            }
            if any_snapped && pts.len() > 2 {
                let prev = pts.clone();
                for k in 1..prev.len() - 1 {
                    if !snapped[k] {
                        continue;
                    }
                    pts[k].x = 0.7 * prev[k].x + 0.15 * prev[k - 1].x + 0.15 * prev[k + 1].x;
                    pts[k].z = 0.7 * prev[k].z + 0.15 * prev[k - 1].z + 0.15 * prev[k + 1].z;
                }
            }

            let mut levels: Vec<f64> = Vec::with_capacity(pts.len());
            for k in 0..pts.len() {
                let (ax, az, bx, bz) = if k == 0 {
                    (pts[0].x, pts[0].z, pts[1].x, pts[1].z)
                } else if k + 1 == pts.len() {
                    (pts[k - 1].x, pts[k - 1].z, pts[k].x, pts[k].z)
                } else {
                    (pts[k - 1].x, pts[k - 1].z, pts[k + 1].x, pts[k + 1].z)
                };
                let tx = bx - ax;
                let tz = bz - az;
                let tl = (tx * tx + tz * tz).sqrt();
                let (x, z) = (pts[k].x, pts[k].z);
                let raw_lvl = if tl < 1e-9 {
                    s0_at(x, z).max(63.0)
                } else {
                    let nx = -tz / tl;
                    let nz = tx / tl;
                    let hw = hws[k];
                    let c = s0_at(x, z);
                    let ls = s0_at(x + nx * hw, z + nz * hw);
                    let rs = s0_at(x - nx * hw, z - nz * hw);
                    c.min(ls).min(rs).max(63.0)
                };
                levels.push(raw_lvl);
            }
            if let Some(w_src) = ch.src_w {
                levels[0] = w_src.max(63.0);
            }
            for k in 1..levels.len() {
                levels[k] = levels[k].min(levels[k - 1]);
            }
            if ch.ends_ocean {
                let mut cum = vec![0.0_f64; pts.len()];
                for k in 1..pts.len() {
                    let dx = pts[k].x - pts[k - 1].x;
                    let dz = pts[k].z - pts[k - 1].z;
                    cum[k] = cum[k - 1] + (dx * dx + dz * dz).sqrt();
                }
                let total = cum[pts.len() - 1];
                if total > 0.0 {
                    for k in 0..pts.len() {
                        let from_end = total - cum[k];
                        if from_end <= 24.0 {
                            let t = (1.0 - from_end / 24.0).clamp(0.0, 1.0);
                            levels[k] = lerp_f64(levels[k], 63.0, smoothstep01(t));
                        }
                    }
                    let last = pts.len() - 1;
                    levels[last] = 63.0;
                }
            }

            let depths: Vec<f64> = pts.iter().map(|p| river_depth(p.acc)).collect();
            for k in 0..pts.len() - 1 {
                let dx = pts[k + 1].x - pts[k].x;
                let dz = pts[k + 1].z - pts[k].z;
                let len = (dx * dx + dz * dz).sqrt();
                if len < 1e-6 {
                    continue;
                }
                let slope = (levels[k] - levels[k + 1]).max(0.0) / len;
                let flow = if slope >= 0.25 {
                    FlowClass::Cascade
                } else if slope >= 0.08 {
                    FlowClass::Rapid
                } else {
                    FlowClass::Calm
                };
                segs.push(PfaSeg {
                    ax: pts[k].x,
                    az: pts[k].z,
                    bx: pts[k + 1].x,
                    bz: pts[k + 1].z,
                    level_a: levels[k],
                    level_b: levels[k + 1],
                    hw_a: hws[k],
                    hw_b: hws[k + 1],
                    depth_a: depths[k],
                    depth_b: depths[k + 1],
                    flow,
                });
            }
        }

        let edge_seed = subseed(seed as u64, "water.pflood.edge");
        let mut buckets: HashMap<(i32, i32), Vec<usize>> = HashMap::new();
        const BUCKET: f64 = 16.0;
        for (si, s) in segs.iter().enumerate() {
            let margin = s.hw_a.max(s.hw_b) + 6.0;
            let bx0 = ((s.ax.min(s.bx) - margin) / BUCKET).floor() as i32;
            let bx1 = ((s.ax.max(s.bx) + margin) / BUCKET).floor() as i32;
            let bz0 = ((s.az.min(s.bz) - margin) / BUCKET).floor() as i32;
            let bz1 = ((s.az.max(s.bz) + margin) / BUCKET).floor() as i32;
            for bz in bz0..=bz1 {
                for bx in bx0..=bx1 {
                    buckets.entry((bx, bz)).or_default().push(si);
                }
            }
        }
        for iz in 0..h {
            let wz = oz + iz as i32;
            let bz = (f64::from(wz) / BUCKET).floor() as i32;
            for ix in 0..w {
                let wx = ox + ix as i32;
                let bx = (f64::from(wx) / BUCKET).floor() as i32;
                let Some(list) = buckets.get(&(bx, bz)) else {
                    continue;
                };
                let i = iz * w + ix;
                if f.cols[i].is_some() {
                    continue;
                }
                let base_sy = f64::from(base[i]);
                let edge_n = fbm2_unit(
                    edge_seed,
                    f64::from(wx) / 16.0,
                    f64::from(wz) / 16.0,
                    1.0,
                    2,
                    0.5,
                )
                .clamp(-1.0, 1.0);
                let mut best_wet: Option<(f64, i32, FlowClass)> = None;
                let mut dry_raise = base_sy;
                let mut dry_cut = base_sy;
                for &si in list {
                    let s = &segs[si];
                    let (d_abs, t) =
                        pfa_seg_dist(s.ax, s.az, s.bx, s.bz, f64::from(wx), f64::from(wz));
                    let hw = lerp_f64(s.hw_a, s.hw_b, t);
                    let amp = 1.4_f64.min(0.22 * hw);
                    let half_eff = (hw + amp * 0.5 * edge_n).max(1.2);
                    let d_wet = d_abs - half_eff;
                    let lvl = lerp_f64(s.level_a, s.level_b, t);
                    let w_top = river_w_top(lvl);
                    let wt = f64::from(w_top);
                    if d_wet <= 0.0 {
                        let depth = lerp_f64(s.depth_a, s.depth_b, t);
                        let shape = (1.0 - (d_abs / half_eff).powi(2)).max(0.35);
                        let bed = (wt - depth * shape).min(wt - 1.0);
                        let sy = base_sy.min(bed);
                        if best_wet.is_none_or(|(bsy, _, _)| sy < bsy) {
                            best_wet = Some((sy, w_top, s.flow));
                        }
                    } else if d_wet <= 2.0 && base_sy < wt {
                        dry_raise = dry_raise.max(wt);
                    } else if d_wet <= 4.0 && base_sy > wt + 1.5 {
                        let t2 = smoothstep01(d_wet / 4.0);
                        let target = lerp_f64(wt + 0.5, base_sy, t2);
                        dry_cut = dry_cut.min(base_sy.min(target));
                    }
                }
                if let Some((sy, w_top, flow)) = best_wet {
                    let bed_i = sy.round() as i32;
                    f.sy[i] = sy as f32;
                    let (bed_mat, shore_mat) = if flow == FlowClass::Calm {
                        (BedMaterial::Sand, BedMaterial::Sand)
                    } else {
                        (BedMaterial::Gravel, BedMaterial::Gravel)
                    };
                    f.cols[i] = Some(WaterColumn {
                        level: w_top + 1,
                        bed: bed_i,
                        surface: bed_i,
                        kind: SurfaceKind::River,
                        body: WaterBody::River,
                        flow,
                        bed_mat,
                        shore_mat,
                        shore_level: w_top.clamp(0, u16::MAX as i32) as u16,
                        ..WaterColumn::default()
                    });
                } else {
                    let dry_cand = if dry_raise > base_sy {
                        dry_raise
                    } else {
                        dry_cut
                    };
                    if (dry_cand - base_sy).abs() > 1e-9 {
                        f.sy[i] = dry_cand as f32;
                    }
                }
            }
        }

        let mut bank_wt1: Vec<Option<i32>> = vec![None; w * h];
        for iz in 0..h {
            for ix in 0..w {
                let i = iz * w + ix;
                if f.cols[i].is_some_and(|c| c.level != WaterColumn::NONE) {
                    continue;
                }
                let mut max_wt: Option<i32> = None;
                for dz in -1_i32..=1 {
                    for dx in -1_i32..=1 {
                        if dx == 0 && dz == 0 {
                            continue;
                        }
                        let nx = ix as i32 + dx;
                        let nz = iz as i32 + dz;
                        if nx < 0 || nz < 0 || nx >= w as i32 || nz >= h as i32 {
                            continue;
                        }
                        let ni = nz as usize * w + nx as usize;
                        let Some(c) = f.cols[ni] else {
                            continue;
                        };
                        if c.level == WaterColumn::NONE {
                            continue;
                        }
                        let wt = c.level - 1;
                        max_wt = Some(max_wt.map_or(wt, |v| v.max(wt)));
                    }
                }
                if let Some(wt) = max_wt {
                    bank_wt1[i] = Some(wt);
                    f.sy[i] = f.sy[i].max(wt as f32);
                }
            }
        }

        let mut dist = vec![u16::MAX; w * h];
        let mut near_top = vec![0_i32; w * h];
        let mut queue: VecDeque<usize> = VecDeque::new();
        for i in 0..w * h {
            if let Some(c) = f.cols[i] {
                if c.level != WaterColumn::NONE {
                    dist[i] = 0;
                    near_top[i] = c.level - 1;
                    queue.push_back(i);
                }
            }
        }
        while let Some(i) = queue.pop_front() {
            let d = dist[i];
            let ix = i % w;
            let iz = i / w;
            for dz in -1_i32..=1 {
                for dx in -1_i32..=1 {
                    if dx == 0 && dz == 0 {
                        continue;
                    }
                    let nx = ix as i32 + dx;
                    let nz = iz as i32 + dz;
                    if nx < 0 || nz < 0 || nx >= w as i32 || nz >= h as i32 {
                        continue;
                    }
                    let ni = nz as usize * w + nx as usize;
                    if dist[ni] != u16::MAX {
                        continue;
                    }
                    dist[ni] = d.saturating_add(1);
                    near_top[ni] = near_top[i];
                    queue.push_back(ni);
                }
            }
        }
        // Use the maximum neighboring water top (not first-popped BFS parent) on steep bends.
        for i in 0..w * h {
            if dist[i] == 1 {
                near_top[i] = bank_wt1[i].unwrap_or(near_top[i]);
            }
        }
        for iz in 0..h {
            for ix in 0..w {
                let i = iz * w + ix;
                if dist[i] != 2 {
                    continue;
                }
                let mut best = near_top[i];
                for dz in -1_i32..=1 {
                    for dx in -1_i32..=1 {
                        if dx == 0 && dz == 0 {
                            continue;
                        }
                        let nx = ix as i32 + dx;
                        let nz = iz as i32 + dz;
                        if nx < 0 || nz < 0 || nx >= w as i32 || nz >= h as i32 {
                            continue;
                        }
                        let ni = nz as usize * w + nx as usize;
                        if dist[ni] == 1 {
                            best = best.max(near_top[ni]);
                        }
                    }
                }
                near_top[i] = best;
            }
        }
        for i in 0..w * h {
            let sy = f64::from(f.sy[i]);
            f.offset[i] = (((sy - 128.0) / 128.0) as f32).clamp(-4.0, 4.0);
            if dist[i] == u16::MAX {
                f.d_wet[i] = f32::INFINITY;
                f.calm[i] = 1.0;
                f.neg_scale[i] = 1.0;
                f.floor_y[i] = f32::NAN;
            } else {
                let d = f64::from(dist[i]);
                f.d_wet[i] = dist[i] as f32;
                if dist[i] == 0 {
                    let is_nat_lake = lake_mi[i] != usize::MAX
                        && f.cols[i].is_some_and(|c| c.kind == SurfaceKind::Lake);
                    if is_nat_lake {
                        let in_d = f64::from(in_shore_dist[i]);
                        let deep_t = smoothstep01((in_d - 1.0) / 10.0);
                        f.calm[i] = (0.20 + 0.60 * deep_t) as f32;
                        f.neg_scale[i] = (0.15 + 0.70 * deep_t) as f32;
                        f.floor_y[i] = f32::NAN;
                    } else {
                        f.calm[i] = 0.0;
                        f.neg_scale[i] = 0.0;
                        f.floor_y[i] = f32::NAN;
                    }
                } else {
                    f.calm[i] = (0.20 + 0.80 * smoothstep01((d - 1.0) / 9.0)) as f32;
                    f.neg_scale[i] = if dist[i] == 1 {
                        0.0
                    } else {
                        smoothstep01((d - 1.5) / 10.0) as f32
                    };
                    f.floor_y[i] = if dist[i] <= 2 {
                        near_top[i] as f32
                    } else {
                        f32::NAN
                    };
                }
            }
        }
        // Keep 3D noise calm inside warped Cenote wells (r * 1.32 + 2).
        for inst in &m.lakes {
            if inst.kind != LakeKind14::Cenote {
                continue;
            }
            let rr = inst.radius * 1.32 + 2.0;
            let rr2 = rr * rr;
            let ix0 = ((inst.cx - rr).floor() as i32 - ox).max(0);
            let ix1 = ((inst.cx + rr).ceil() as i32 - ox).min(w as i32 - 1);
            let iz0 = ((inst.cz - rr).floor() as i32 - oz).max(0);
            let iz1 = ((inst.cz + rr).ceil() as i32 - oz).min(h as i32 - 1);
            for iz in iz0..=iz1 {
                let wz = f64::from(oz + iz);
                for ix in ix0..=ix1 {
                    let wx = f64::from(ox + ix);
                    if (wx - inst.cx).powi(2) + (wz - inst.cz).powi(2) <= rr2 {
                        let i = iz as usize * w + ix as usize;
                        f.calm[i] = 0.0;
                        f.neg_scale[i] = 0.0;
                    }
                }
            }
        }
        if valley_factor {
            f.fx0 = ox.div_euclid(4) * 4;
            f.fz0 = oz.div_euclid(4) * 4;
            let fx1 = (ox + w as i32 - 1).div_euclid(4) * 4 + 4;
            let fz1 = (oz + h as i32 - 1).div_euclid(4) * 4 + 4;
            f.fnx = ((fx1 - f.fx0) / 4 + 1) as usize;
            f.fnz = ((fz1 - f.fz0) / 4 + 1) as usize;
            f.factor_grid = Vec::with_capacity(f.fnx * f.fnz);
            for iz in 0..f.fnz {
                let z = f.fz0 + iz as i32 * 4;
                for ix in 0..f.fnx {
                    let x = f.fx0 + ix as i32 * 4;
                    f.factor_grid.push(base_factor_at(g, x, z));
                }
            }
        }
        f.lakes = m.lakes.clone();
        f
    }
}

impl VolumeFieldsSource for PFloodField {
    fn factor_override(&self, x: i32, z: i32) -> Option<f32> {
        if !self.valley_factor {
            return None;
        }
        let base = self.factor_at(x, z);
        let d = self
            .idx(x, z)
            .map(|i| f64::from(self.d_wet[i]))
            .unwrap_or(f64::INFINITY);
        Some(valley_factor_boost(base, d))
    }

    fn offset_calm(&self, x: i32, z: i32) -> (f32, f32) {
        match self.idx(x, z) {
            Some(i) => (self.offset[i], self.calm[i]),
            None => (0.0, 1.0),
        }
    }

    fn noise3d_floor(&self, x: i32, z: i32) -> (f32, Option<f32>) {
        match self.idx(x, z) {
            Some(i) => {
                let fy = self.floor_y[i];
                (self.neg_scale[i], if fy.is_nan() { None } else { Some(fy) })
            }
            None => (1.0, None),
        }
    }
}

// ---------------------------------------------------------------------------
// Воксельная сетка + меш видимых граней
// ---------------------------------------------------------------------------

/// Цвета в атласе лежат в текстурах; здесь только вода (RGB + альфа ~0.72).
const WATER_COLORS: [[u8; 4]; 10] = [
    [0, 0, 0, 0],
    [0, 0, 0, 0],
    [0, 0, 0, 0],
    [0, 0, 0, 0],
    [0, 0, 0, 0],
    [0, 0, 0, 0],
    [0, 0, 0, 0],
    [110, 170, 235, 184], // 7 WaterRiver
    [40, 80, 160, 184],   // 8 WaterDeep
    [150, 230, 240, 184], // 9 WaterRapid
];

/// Тайл атласа для грани блока: `face` 0 = +Y, 1 = -Y, 2..5 = боковые.
fn tile_for(t: u8, face: usize) -> u8 {
    match t {
        1 => {
            if face == 0 {
                0
            } else if face == 1 {
                2
            } else {
                1
            }
        }
        2 => 2,
        3 => 4,
        4 => 6,
        5 => {
            if face == 0 {
                12
            } else if face == 1 {
                2
            } else {
                13
            }
        }
        6 => 8,
        7 | 8 | 9 => 16,
        10 => 17,
        11 => 18,
        12 => 19,
        13 => 20,
        14 => 3,
        15 => 5,
        16 => 9,
        17 => 10,
        18 => 11,
        19 => 14,
        20 => 15,
        21 => 7,
        _ => 4,
    }
}

fn face_shade(face: usize) -> f32 {
    [1.0, 0.55, 0.86, 0.78, 0.90, 0.72][face]
}

/// 6 граней: нормаль, тангенсы и 4 угла (в координатах блока 0..1).
/// Порядок: +Y, -Y, +X, -X, +Z, -Z.
const FACES: [([i32; 3], [i32; 3], [i32; 3], [[i32; 3]; 4]); 6] = [
    (
        [0, 1, 0],
        [1, 0, 0],
        [0, 0, 1],
        [[0, 1, 0], [1, 1, 0], [1, 1, 1], [0, 1, 1]],
    ),
    (
        [0, -1, 0],
        [1, 0, 0],
        [0, 0, 1],
        [[0, 0, 0], [0, 0, 1], [1, 0, 1], [1, 0, 0]],
    ),
    (
        [1, 0, 0],
        [0, 0, 1],
        [0, 1, 0],
        [[1, 0, 0], [1, 0, 1], [1, 1, 1], [1, 1, 0]],
    ),
    (
        [-1, 0, 0],
        [0, 0, 1],
        [0, 1, 0],
        [[0, 0, 0], [0, 0, 1], [0, 1, 1], [0, 1, 0]],
    ),
    (
        [0, 0, 1],
        [1, 0, 0],
        [0, 1, 0],
        [[0, 0, 1], [1, 0, 1], [1, 1, 1], [0, 1, 1]],
    ),
    (
        [0, 0, -1],
        [1, 0, 0],
        [0, 1, 0],
        [[0, 0, 0], [1, 0, 0], [1, 1, 0], [0, 1, 0]],
    ),
];

struct VoxelGrid {
    nx: usize,
    nz: usize,
    y_min: i32,
    y_max: i32,
    data: Vec<u8>,
}

impl VoxelGrid {
    fn ny(&self) -> usize {
        (self.y_max - self.y_min + 1) as usize
    }

    #[inline]
    fn get(&self, lx: i32, y: i32, lz: i32) -> u8 {
        if y < self.y_min {
            return 3; // ниже диапазона — считаем сплошным камнем (нет дна)
        }
        if y > self.y_max {
            return 0;
        }
        if lx < 0 || lz < 0 || lx as usize >= self.nx || lz as usize >= self.nz {
            return 0; // стены-диорамы по краям
        }
        let idx = ((lz as usize * self.nx + lx as usize) * self.ny()) as usize
            + (y - self.y_min) as usize;
        self.data[idx]
    }
}

fn is_water_v(t: u8) -> bool {
    (7..=9).contains(&t)
}

fn is_solid_v(t: u8) -> bool {
    t != 0 && !is_water_v(t)
}

fn block_hash(x: i32, y: i32, z: i32) -> u32 {
    let mut h = (x as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15)
        ^ (y as u64).wrapping_mul(0xC2B2_AE3D_27D4_EB4F)
        ^ (z as u64).wrapping_mul(0x1656_67B1_9E37_79F9);
    h ^= h >> 29;
    h = h.wrapping_mul(0xBF58_476D_1CE4_E5B9);
    h ^= h >> 32;
    (h >> 58) as u32 // 0..=63
}

struct MeshOut {
    opaque: Vec<u8>,
    water: Vec<u8>,
    opaque_quads: u32,
    water_quads: u32,
}

fn push_vert(out: &mut Vec<u8>, x: f32, y: f32, z: f32, rgb: [u8; 4], uv: [u8; 2], tile: u8) {
    out.extend_from_slice(&x.to_le_bytes());
    out.extend_from_slice(&y.to_le_bytes());
    out.extend_from_slice(&z.to_le_bytes());
    out.extend_from_slice(&rgb);
    out.extend_from_slice(&uv);
    out.extend_from_slice(&tile.to_le_bytes());
    out.push(0);
}

fn build_mesh(grid: &VoxelGrid, x0: i32, z0: i32, grass_tint: &[[u8; 3]]) -> MeshOut {
    let mut opaque = Vec::with_capacity(1 << 21);
    let mut water = Vec::with_capacity(1 << 16);
    let mut opaque_quads = 0_u32;
    let mut water_quads = 0_u32;
    let mut ao_buf = [0.0_f32; 4];
    for gz in 0..grid.nz as i32 {
        for gx in 0..grid.nx as i32 {
            let wx = x0 + gx;
            let wz = z0 + gz;
            let tint = grass_tint[(gz * grid.nx as i32 + gx) as usize];
            for y in grid.y_min..=grid.y_max {
                let t = grid.get(gx, y, gz);
                if t == 0 {
                    continue;
                }
                let water_block = is_water_v(t);
                for (face, &(n, t1, t2, corners)) in FACES.iter().enumerate() {
                    let nx = gx + n[0];
                    let ny = y + n[1];
                    let nz = gz + n[2];
                    let nb = grid.get(nx, ny, nz);
                    let visible = if water_block {
                        nb == 0
                    } else {
                        nb == 0 || is_water_v(nb)
                    };
                    if !visible {
                        continue;
                    }
                    // AO по 4 углам (только для твёрдых блоков).
                    if !water_block {
                        for (ci, &c) in corners.iter().enumerate() {
                            let s1 = 2 * component(c, t1) - 1;
                            let s2 = 2 * component(c, t2) - 1;
                            let side1 = is_solid_v(grid.get(
                                nx + s1 * t1[0],
                                ny + s1 * t1[1],
                                nz + s1 * t1[2],
                            ));
                            let side2 = is_solid_v(grid.get(
                                nx + s2 * t2[0],
                                ny + s2 * t2[1],
                                nz + s2 * t2[2],
                            ));
                            let corner = is_solid_v(grid.get(
                                nx + s1 * t1[0] + s2 * t2[0],
                                ny + s1 * t1[1] + s2 * t2[1],
                                nz + s1 * t1[2] + s2 * t2[2],
                            ));
                            let count = if side1 && side2 {
                                3
                            } else {
                                u8::from(side1) + u8::from(side2) + u8::from(corner)
                            };
                            ao_buf[ci] = 1.0 - 0.2 * count as f32;
                        }
                    } else {
                        ao_buf = [1.0; 4];
                    }
                    let shade = face_shade(face);
                    let noise = 0.97 + 0.06 * block_hash(wx + n[0], y, wz + n[2]) as f32 / 63.0;
                    let tile = tile_for(t, face);
                    let out = if water_block { &mut water } else { &mut opaque };
                    for (ci, &c) in corners.iter().enumerate() {
                        let light = shade * noise * ao_buf[ci];
                        // UV: на боковых гранях v = 0 — верхнее ребро блока.
                        let (u, v) = if n[1] != 0 {
                            (c[0], c[2])
                        } else if n[0] != 0 {
                            (c[2], 1 - c[1])
                        } else {
                            (c[0], 1 - c[1])
                        };
                        let rgb = if water_block {
                            let base = WATER_COLORS[t as usize];
                            [
                                (base[0] as f32 * shade).clamp(0.0, 255.0) as u8,
                                (base[1] as f32 * shade).clamp(0.0, 255.0) as u8,
                                (base[2] as f32 * shade).clamp(0.0, 255.0) as u8,
                                base[3],
                            ]
                        } else if t == 1 && face == 0 {
                            // Климатический оттенок травы (только верхняя грань).
                            [
                                (light * f32::from(tint[0])).clamp(0.0, 255.0) as u8,
                                (light * f32::from(tint[1])).clamp(0.0, 255.0) as u8,
                                (light * f32::from(tint[2])).clamp(0.0, 255.0) as u8,
                                255,
                            ]
                        } else {
                            let l = (light * 255.0).clamp(0.0, 255.0) as u8;
                            [l, l, l, 255]
                        };
                        push_vert(
                            out,
                            (wx + c[0]) as f32,
                            (y + c[1]) as f32,
                            (wz + c[2]) as f32,
                            rgb,
                            [u as u8, v as u8],
                            tile,
                        );
                    }
                    if water_block {
                        water_quads += 1;
                    } else {
                        opaque_quads += 1;
                    }
                }
            }
        }
    }
    MeshOut {
        opaque,
        water,
        opaque_quads,
        water_quads,
    }
}

fn append_diff_mesh(
    mesh: &mut MeshOut,
    n: usize,
    x0: i32,
    z0: i32,
    y_min: i32,
    y_max: i32,
    solid: &[u8],
    dry: &[u8],
) {
    let ny = (y_max - y_min + 1) as usize;
    let solid_at = |lx: i32, y: i32, lz: i32| -> u8 {
        if y < y_min {
            return 1;
        }
        if y > y_max {
            return 0;
        }
        if lx < 0 || lz < 0 || lx as usize >= n || lz as usize >= n {
            return 0;
        }
        solid[((lz as usize * n + lx as usize) * ny) + (y - y_min) as usize]
    };
    let dry_at = |lx: i32, y: i32, lz: i32| -> u8 {
        if y < y_min || y > y_max {
            return 0;
        }
        if lx < 0 || lz < 0 || lx as usize >= n || lz as usize >= n {
            return 0;
        }
        dry[((lz as usize * n + lx as usize) * ny) + (y - y_min) as usize]
    };
    for gz in 0..n as i32 {
        for gx in 0..n as i32 {
            let wx = x0 + gx;
            let wz = z0 + gz;
            for y in y_min..=y_max {
                let i = ((gz as usize * n + gx as usize) * ny) + (y - y_min) as usize;
                let is_cut = solid[i] == 0 && dry[i] == 1;
                let is_fill = solid[i] == 1 && dry[i] == 0;
                if !is_cut && !is_fill {
                    continue;
                }
                for (face, &(nrm, _t1, _t2, corners)) in FACES.iter().enumerate() {
                    let nx = gx + nrm[0];
                    let ny_ = y + nrm[1];
                    let nz = gz + nrm[2];
                    let nb_solid = solid_at(nx, ny_, nz);
                    let nb_dry = dry_at(nx, ny_, nz);
                    let nb_same = if is_cut {
                        nb_solid == 0 && nb_dry == 1
                    } else {
                        nb_solid == 1 && nb_dry == 0
                    };
                    if nb_same || nb_solid != 0 {
                        continue;
                    }
                    let shade = face_shade(face);
                    let (base_rgb, tile, shift) = if is_cut {
                        ([255.0, 50.0, 50.0], 16_u8, 0.0_f32)
                    } else {
                        ([255.0, 220.0, 30.0], 18_u8, 0.02_f32)
                    };
                    let rgb = [
                        (base_rgb[0] * shade).clamp(0.0, 255.0) as u8,
                        (base_rgb[1] * shade).clamp(0.0, 255.0) as u8,
                        (base_rgb[2] * shade).clamp(0.0, 255.0) as u8,
                        if is_cut { 100 } else { 130 },
                    ];
                    let sx = nrm[0] as f32 * shift;
                    let sy = nrm[1] as f32 * shift;
                    let sz = nrm[2] as f32 * shift;
                    for &c in corners.iter() {
                        let (u, v) = if nrm[1] != 0 {
                            (c[0], c[2])
                        } else if nrm[0] != 0 {
                            (c[2], 1 - c[1])
                        } else {
                            (c[0], 1 - c[1])
                        };
                        push_vert(
                            &mut mesh.water,
                            (wx + c[0]) as f32 + sx,
                            (y + c[1]) as f32 + sy,
                            (wz + c[2]) as f32 + sz,
                            rgb,
                            [u as u8, v as u8],
                            tile,
                        );
                    }
                    mesh.water_quads += 1;
                }
            }
        }
    }
}

fn component(corner: [i32; 3], axis: [i32; 3]) -> i32 {
    let mut v = 0;
    for i in 0..3 {
        if axis[i] != 0 {
            v = corner[i];
        }
    }
    v
}

// ---------------------------------------------------------------------------
// Построение куска мира
// ---------------------------------------------------------------------------

fn special_lake_column(inst: &LakeInstance, water_top: i32, bed: i32) -> WaterColumn {
    let (bed_mat, shore_mat) = lake_kind_materials(inst.kind);
    WaterColumn {
        level: water_top + 1,
        bed,
        surface: bed,
        kind: SurfaceKind::Lake,
        body: lake_kind_body(inst.kind),
        flow: if inst.flow_through {
            FlowClass::Riffle
        } else {
            FlowClass::Calm
        },
        bed_mat,
        shore_mat,
        shore_level: water_top.clamp(0, u16::MAX as i32) as u16,
        ..WaterColumn::default()
    }
}

fn solid_column_top(solid: &[u8], base: usize, y_min: i32, y_max: i32) -> i32 {
    for y in (y_min..=y_max).rev() {
        if solid[base + (y - y_min) as usize] != 0 {
            return y;
        }
    }
    y_min - 1
}

#[allow(clippy::too_many_arguments)]
fn write_lake_column(
    solid: &mut [u8],
    water: &mut [u8],
    col_ctx: &mut [Option<WaterColumn>],
    n: usize,
    ny: usize,
    y_min: i32,
    y_max: i32,
    gx: usize,
    gz: usize,
    top: i32,
    bed: i32,
    water_top: i32,
    ctx: Option<WaterColumn>,
) {
    let ci = gz * n + gx;
    let base = ci * ny;
    col_ctx[ci] = ctx;
    let top = top.clamp(y_min - 1, y_max);
    let bed = bed.clamp(y_min - 1, top);
    let wet = ctx.is_some();
    for y in y_min..=y_max {
        let i = base + (y - y_min) as usize;
        solid[i] = u8::from(y <= bed);
        water[i] = if wet && y > bed && y <= water_top && y <= top {
            8
        } else {
            0
        };
    }
}

#[allow(clippy::too_many_arguments)]
fn apply_special_lakes(
    seed: u64,
    lakes: &[LakeInstance],
    x0: i32,
    z0: i32,
    n: usize,
    ny: usize,
    y_min: i32,
    y_max: i32,
    solid: &mut [u8],
    water: &mut [u8],
    col_ctx: &mut [Option<WaterColumn>],
) {
    let ol_base = subseed(seed, "lake.warp.ol");
    let ol_s0 = mix64(ol_base ^ 0x517c_c1b7_2722_0a95);
    let ol_s1 = mix64(ol_base ^ 0x94d0_49bb_1331_11eb);
    let tr_base = subseed(seed, "lake.warp.tr");
    let tr_s0 = mix64(tr_base ^ 0x517c_c1b7_2722_0a95);
    let tr_s1 = mix64(tr_base ^ 0x94d0_49bb_1331_11eb);
    let th_base = subseed(seed, "lake.warp.th");
    let th_s0 = mix64(th_base ^ 0x517c_c1b7_2722_0a95);
    let th_s1 = mix64(th_base ^ 0x94d0_49bb_1331_11eb);
    let me_out_base = subseed(seed, "lake.warp.me.out");
    let me_out_s0 = mix64(me_out_base ^ 0x517c_c1b7_2722_0a95);
    let me_out_s1 = mix64(me_out_base ^ 0x94d0_49bb_1331_11eb);
    let me_in_base = subseed(seed, "lake.warp.me.in");
    let me_in_s0 = mix64(me_in_base ^ 0x517c_c1b7_2722_0a95);
    let me_in_s1 = mix64(me_in_base ^ 0x94d0_49bb_1331_11eb);
    let ce_base = subseed(seed, "cenote.edge");
    let ce_s0 = mix64(ce_base ^ 0x517c_c1b7_2722_0a95);
    let ce_s1 = mix64(ce_base ^ 0x94d0_49bb_1331_11eb);
    let sg_base = subseed(seed, "lake.warp.sg");
    let sg_s0 = mix64(sg_base ^ 0x517c_c1b7_2722_0a95);
    let sg_s1 = mix64(sg_base ^ 0x94d0_49bb_1331_11eb);

    for inst in lakes {
        if !inst.special {
            continue;
        }
        let reach = match inst.kind {
            LakeKind14::Meteorite => inst.radius * 1.15 + 15.0,
            LakeKind14::Cenote => inst.radius * 1.32 + 3.5,
            LakeKind14::Subglacial => inst.radius * 1.24 + 2.0,
            LakeKind14::Travertine => {
                let mut r = inst.radius + 6.0;
                for p in &inst.pools {
                    r = r.max((p.cx - inst.cx).hypot(p.cz - inst.cz) + p.radius * 1.32 + 6.0);
                }
                r
            }
            LakeKind14::Thermokarst => {
                let mut r = inst.radius + 4.0;
                for p in &inst.pools {
                    r = r.max((p.cx - inst.cx).hypot(p.cz - inst.cz) + p.radius * 1.34 + 4.0);
                }
                r
            }
            _ => inst.radius * 1.22 + 3.0,
        };
        let min_x = (inst.cx - reach).floor() as i32;
        let max_x = (inst.cx + reach).ceil() as i32;
        let min_z = (inst.cz - reach).floor() as i32;
        let max_z = (inst.cz + reach).ceil() as i32;
        let gx0 = (min_x - x0).max(0);
        let gx1 = (max_x - x0).min(n as i32 - 1);
        let gz0 = (min_z - z0).max(0);
        let gz1 = (max_z - z0).min(n as i32 - 1);
        if gx0 > gx1 || gz0 > gz1 {
            continue;
        }
        let wy = inst.water_y.floor() as i32;
        for gz in gz0..=gz1 {
            for gx in gx0..=gx1 {
                let wx = f64::from(x0 + gx);
                let wz = f64::from(z0 + gz);
                let gu = gx as usize;
                let gv = gz as usize;
                let ci = gv * n + gu;
                let base = ci * ny;
                let top_now = solid_column_top(solid, base, y_min, y_max);
                let base_sy = f64::from(top_now);
                match inst.kind {
                    LakeKind14::Oxbow | LakeKind14::LandslideDam => {
                        let r_warp = warped_radius_salts(ol_s0, ol_s1, wx, wz, inst.radius, 0.16);
                        let u = lake_norm(inst, wx, wz) * (inst.radius / r_warp.max(1.0));
                        if u > 1.0 || (inst.kind == LakeKind14::Oxbow && lake_in_cut(inst, wx, wz))
                        {
                            continue;
                        }
                        let edge_t = smoothstep01((1.0 - u) / 0.25);
                        let target_bed = inst.water_y - 0.7 - (inst.depth - 0.7).max(0.0) * edge_t;
                        let bed = lerp_f64(base_sy, target_bed, 0.60)
                            .min(inst.water_y - 0.6)
                            .round() as i32;
                        let ctx = Some(special_lake_column(inst, wy, bed));
                        write_lake_column(
                            solid, water, col_ctx, n, ny, y_min, y_max, gu, gv, wy, bed, wy, ctx,
                        );
                    }
                    LakeKind14::Travertine => {
                        let mut best_in: Option<(f64, f64, f64, &LakePool)> = None;
                        let mut best_bank: Option<(f64, &LakePool)> = None;
                        for p in &inst.pools {
                            let d = (wx - p.cx).hypot(wz - p.cz);
                            let r_eff = warped_radius_salts(tr_s0, tr_s1, wx, wz, p.radius, 0.25);
                            if d <= r_eff {
                                let u = d / r_eff.max(1.0);
                                if best_in.is_none_or(|(bu, _, _, _)| u < bu) {
                                    best_in = Some((u, d, r_eff, p));
                                }
                            } else if d <= r_eff + 5.0 {
                                let bd = d - r_eff;
                                if best_bank.is_none_or(|(bb, _)| bd < bb) {
                                    best_bank = Some((bd, p));
                                }
                            }
                        }
                        if let Some((_, d, r_eff, p)) = best_in {
                            let pwy = p.water_y.floor() as i32;
                            let edge_d = (r_eff - d).max(0.0);
                            let slope_t = smoothstep01(edge_d / 2.5);
                            let target_bed = p.water_y - 0.7 - (p.depth - 0.7).max(0.0) * slope_t;
                            let bed = lerp_f64(base_sy, target_bed, 0.60)
                                .min(p.water_y - 0.6)
                                .round() as i32;
                            let ctx = Some(special_lake_column(inst, pwy, bed));
                            write_lake_column(
                                solid, water, col_ctx, n, ny, y_min, y_max, gu, gv, pwy, bed, pwy,
                                ctx,
                            );
                        } else if let Some((bd, p)) = best_bank {
                            if col_ctx[ci].is_none() {
                                let t = smoothstep01(bd / 5.0);
                                let bank_target =
                                    p.water_y + 0.5 + (base_sy - (p.water_y + 0.5)) * t;
                                let new_top = lerp_f64(base_sy, bank_target, 0.60)
                                    .round()
                                    .clamp(y_min as f64, y_max as f64)
                                    as i32;
                                if new_top != top_now {
                                    write_lake_column(
                                        solid,
                                        water,
                                        col_ctx,
                                        n,
                                        ny,
                                        y_min,
                                        y_max,
                                        gu,
                                        gv,
                                        new_top,
                                        new_top,
                                        y_min - 1,
                                        None,
                                    );
                                }
                            }
                        }
                    }
                    LakeKind14::Thermokarst => {
                        let mut best_in: Option<(f64, f64, f64, &LakePool)> = None;
                        let mut best_bank: Option<(f64, &LakePool)> = None;
                        for p in &inst.pools {
                            let d = (wx - p.cx).hypot(wz - p.cz);
                            let r_eff = warped_radius_salts(th_s0, th_s1, wx, wz, p.radius, 0.28);
                            if d <= r_eff {
                                let u = d / r_eff.max(1.0);
                                if best_in.is_none_or(|(bu, _, _, _)| u < bu) {
                                    best_in = Some((u, d, r_eff, p));
                                }
                            } else if d <= r_eff + 3.0 {
                                let bd = d - r_eff;
                                if best_bank.is_none_or(|(bb, _)| bd < bb) {
                                    best_bank = Some((bd, p));
                                }
                            }
                        }
                        if let Some((_, d, r_eff, p)) = best_in {
                            let pwy = p.water_y.floor() as i32;
                            let edge_d = (r_eff - d).max(0.0);
                            let slope_t = smoothstep01(edge_d / 2.8);
                            let target_bed = p.water_y - 0.7 - (p.depth - 0.7).max(0.0) * slope_t;
                            let bed = lerp_f64(base_sy, target_bed, 0.60)
                                .min(p.water_y - 0.6)
                                .round() as i32;
                            let ctx = Some(special_lake_column(inst, pwy, bed));
                            write_lake_column(
                                solid, water, col_ctx, n, ny, y_min, y_max, gu, gv, pwy, bed, pwy,
                                ctx,
                            );
                        } else if let Some((bd, p)) = best_bank {
                            if col_ctx[ci].is_none() {
                                let w = 0.60 * (1.0 - smoothstep01(bd / 3.0));
                                let new_top = lerp_f64(base_sy, p.water_y + 0.4, w)
                                    .round()
                                    .clamp(y_min as f64, y_max as f64)
                                    as i32;
                                if new_top != top_now {
                                    write_lake_column(
                                        solid,
                                        water,
                                        col_ctx,
                                        n,
                                        ny,
                                        y_min,
                                        y_max,
                                        gu,
                                        gv,
                                        new_top,
                                        new_top,
                                        y_min - 1,
                                        None,
                                    );
                                }
                            }
                        }
                    }
                    LakeKind14::Meteorite => {
                        let d = (wx - inst.cx).hypot(wz - inst.cz);
                        let r_out =
                            warped_radius_salts(me_out_s0, me_out_s1, wx, wz, inst.radius, 0.10);
                        let r_in =
                            warped_radius_salts(me_in_s0, me_in_s1, wx, wz, inst.inner_r, 0.14);
                        if d <= r_in {
                            let t = (1.0 - d / r_in.max(1.0)).clamp(0.0, 1.0);
                            let target = inst.water_y + 0.5 + 3.2 * smoothstep01(t);
                            let h_new = lerp_f64(base_sy, target, 0.65);
                            if h_new <= inst.water_y + 0.15 {
                                let bed = (wy - 1).max(y_min);
                                let ctx = Some(special_lake_column(inst, wy, bed));
                                write_lake_column(
                                    solid, water, col_ctx, n, ny, y_min, y_max, gu, gv, wy, bed,
                                    wy, ctx,
                                );
                            } else {
                                let top = h_new.round().clamp(y_min as f64, y_max as f64) as i32;
                                write_lake_column(
                                    solid,
                                    water,
                                    col_ctx,
                                    n,
                                    ny,
                                    y_min,
                                    y_max,
                                    gu,
                                    gv,
                                    top,
                                    top,
                                    wy - 1,
                                    None,
                                );
                            }
                        } else if d < r_out {
                            let edge_d = (d - r_in).min(r_out - d).max(0.0);
                            let slope_t = smoothstep01(edge_d / 5.0);
                            let target_bed =
                                inst.water_y - 0.9 - (inst.depth - 0.9).max(0.0) * slope_t;
                            let bed = lerp_f64(base_sy, target_bed, 0.65)
                                .min(inst.water_y - 0.6)
                                .round() as i32;
                            let ctx = Some(special_lake_column(inst, wy, bed));
                            write_lake_column(
                                solid, water, col_ctx, n, ny, y_min, y_max, gu, gv, wy, bed, wy,
                                ctx,
                            );
                        } else if d <= r_out + 14.0 {
                            let rim_target = if d <= r_out + 5.0 {
                                let u = ((d - r_out) / 5.0).clamp(0.0, 1.0);
                                inst.water_y + 0.3 + 3.0 * smoothstep01(u)
                            } else {
                                let u = (1.0 - (d - (r_out + 5.0)) / 9.0).clamp(0.0, 1.0);
                                base_sy + 3.0 * smoothstep01(u)
                            };
                            let top = lerp_f64(base_sy, rim_target, 0.65)
                                .round()
                                .clamp(y_min as f64, y_max as f64)
                                as i32;
                            write_lake_column(
                                solid,
                                water,
                                col_ctx,
                                n,
                                ny,
                                y_min,
                                y_max,
                                gu,
                                gv,
                                top,
                                top,
                                wy - 1,
                                None,
                            );
                        }
                    }
                    LakeKind14::Cenote => {
                        let d = (wx - inst.cx).hypot(wz - inst.cz);
                        let r_eff = warped_radius_salts(ce_s0, ce_s1, wx, wz, inst.radius, 0.26);
                        let jitter =
                            ((block_hash(x0 + gx, 37, z0 + gz) as f64 / 63.0) * 2.0 - 1.0) * 0.9;
                        let r_top = (r_eff + jitter).max(1.5);
                        if d <= r_eff || d <= r_top {
                            let bed = (wy - inst.depth.round().max(1.0) as i32).clamp(y_min, y_max);
                            let rim_band = (top_now - 3).max(bed + 1);
                            if d <= r_eff {
                                col_ctx[ci] = Some(special_lake_column(inst, wy, bed));
                            }
                            for y in y_min..=y_max {
                                let i = base + (y - y_min) as usize;
                                let open = if y >= rim_band {
                                    d <= r_top
                                } else {
                                    d <= r_eff
                                };
                                if !open {
                                    continue;
                                }
                                if y <= bed {
                                    solid[i] = 1;
                                    water[i] = 0;
                                } else {
                                    solid[i] = 0;
                                    water[i] = if y <= wy && d <= r_eff { 8 } else { 0 };
                                }
                            }
                        }
                    }
                    LakeKind14::Subglacial => {
                        let d = (wx - inst.cx).hypot(wz - inst.cz);
                        let r_eff = warped_radius_salts(sg_s0, sg_s1, wx, wz, inst.radius, 0.18);
                        if d <= r_eff {
                            let ceil_y = wy.clamp(y_min + 2, y_max - 2);
                            if top_now >= ceil_y + 2 {
                                let u = (d / r_eff.max(1.0)).clamp(0.0, 1.0);
                                let cav_h =
                                    (inst.depth * (1.0 - 0.5 * u * u)).round().max(2.0) as i32;
                                let floor_y = (ceil_y - cav_h).max(y_min);
                                for y in (floor_y + 1)..=top_now {
                                    let i = base + (y - y_min) as usize;
                                    if y <= ceil_y {
                                        solid[i] = 0;
                                        water[i] = 8;
                                    } else {
                                        solid[i] = 1;
                                        water[i] = 0;
                                    }
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn apply_special_lake_blocks(
    seed: u64,
    lakes: &[LakeInstance],
    x0: i32,
    z0: i32,
    n: usize,
    ny: usize,
    y_min: i32,
    y_max: i32,
    surf_top: &[i32],
    solid: &[u8],
    blocks: &mut [u8],
) {
    let ce_base = subseed(seed, "cenote.edge");
    let ce_s0 = mix64(ce_base ^ 0x517c_c1b7_2722_0a95);
    let ce_s1 = mix64(ce_base ^ 0x94d0_49bb_1331_11eb);
    let sg_base = subseed(seed, "lake.warp.sg");
    let sg_s0 = mix64(sg_base ^ 0x517c_c1b7_2722_0a95);
    let sg_s1 = mix64(sg_base ^ 0x94d0_49bb_1331_11eb);

    for inst in lakes {
        if !matches!(inst.kind, LakeKind14::Cenote | LakeKind14::Subglacial) {
            continue;
        }
        let reach = inst.radius * 1.32 + 3.5;
        let gx0 = ((inst.cx - reach).floor() as i32 - x0).max(0);
        let gx1 = ((inst.cx + reach).ceil() as i32 - x0).min(n as i32 - 1);
        let gz0 = ((inst.cz - reach).floor() as i32 - z0).max(0);
        let gz1 = ((inst.cz + reach).ceil() as i32 - z0).min(n as i32 - 1);
        if gx0 > gx1 || gz0 > gz1 {
            continue;
        }
        let wy = inst.water_y.floor() as i32;
        for gz in gz0..=gz1 {
            for gx in gx0..=gx1 {
                let wx = f64::from(x0 + gx);
                let wz = f64::from(z0 + gz);
                let d = (wx - inst.cx).hypot(wz - inst.cz);
                let ci = gz as usize * n + gx as usize;
                let base = ci * ny;
                let top = surf_top[ci];
                if top < y_min {
                    continue;
                }
                match inst.kind {
                    LakeKind14::Cenote => {
                        let r_eff = warped_radius_salts(ce_s0, ce_s1, wx, wz, inst.radius, 0.26);
                        if d > r_eff - 0.5 && d <= r_eff + 2.2 {
                            let from = (wy - inst.depth.round() as i32 - 2).max(y_min);
                            // Keep top 1-2 blocks natural Grass/Dirt; stone only on lower shaft wall.
                            let to = (top - 2).min(y_max);
                            for y in from..=to {
                                let i = base + (y - y_min) as usize;
                                if solid[i] != 0 {
                                    blocks[i] = 3; // Stone wall
                                }
                            }
                        }
                    }
                    LakeKind14::Subglacial => {
                        let r_eff = warped_radius_salts(sg_s0, sg_s1, wx, wz, inst.radius, 0.18);
                        if d <= r_eff {
                            let ceil_y = wy.clamp(y_min + 2, y_max - 2);
                            if top >= ceil_y + 2 {
                                for y in (ceil_y + 1)..=top.min(y_max) {
                                    let i = base + (y - y_min) as usize;
                                    if solid[i] != 0 {
                                        blocks[i] = if y == top { 5 } else { 13 }; // Snow top, Ice roof
                                    }
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn add_proglacial_ice(
    seed: u64,
    blocks: &mut [u8],
    col_ctx: &[Option<WaterColumn>],
    wlevel: &[i32],
    no_water: i32,
    x0: i32,
    z0: i32,
    n: usize,
    ny: usize,
    y_min: i32,
) {
    // BFS distance to dry shoreline / non-glacial cells (capped at 12 blocks).
    let cols = n * n;
    let mut shore_dist = vec![255_u8; cols];
    let mut q: VecDeque<usize> = VecDeque::new();
    for ci in 0..cols {
        let is_glacial = wlevel[ci] != no_water
            && col_ctx[ci]
                .as_ref()
                .is_some_and(|c| c.body == WaterBody::GlacialLake);
        if !is_glacial {
            shore_dist[ci] = 0;
            q.push_back(ci);
        }
    }
    while let Some(ci) = q.pop_front() {
        let d = shore_dist[ci];
        if d >= 12 {
            continue;
        }
        let gx = ci % n;
        let gz = ci / n;
        for &(dx, dz) in &[(1_i32, 0_i32), (-1, 0), (0, 1), (0, -1)] {
            let nx = gx as i32 + dx;
            let nz = gz as i32 + dz;
            if nx < 0 || nz < 0 || nx >= n as i32 || nz >= n as i32 {
                continue;
            }
            let ni = nz as usize * n + nx as usize;
            if shore_dist[ni] == 255 {
                shore_dist[ni] = d + 1;
                q.push_back(ni);
            }
        }
    }

    let base_s = subseed(seed, "proglacial.ice");
    let s_wx = mix64(base_s ^ 0x243f_6a88_85a3_08d3);
    let s_wz = mix64(base_s ^ 0x1319_8a2e_0370_7344);
    let s0 = mix64(base_s ^ 0x517c_c1b7_2722_0a95);
    let s1 = mix64(base_s ^ 0x94d0_49bb_1331_11eb);
    let s2 = mix64(base_s ^ 0x9e37_79b9_7f4a_7c15);

    for gz in 0..n {
        let wz = f64::from(z0 + gz as i32);
        for gx in 0..n {
            let ci = gz * n + gx;
            if wlevel[ci] == no_water
                || !col_ctx[ci]
                    .as_ref()
                    .is_some_and(|c| c.body == WaterBody::GlacialLake)
            {
                continue;
            }
            let y = wlevel[ci] - 1;
            if y < y_min || y - y_min >= ny as i32 {
                continue;
            }
            let i = ci * ny + (y - y_min) as usize;
            if !matches!(blocks[i], 8 | 9) {
                continue;
            }
            let wx = f64::from(x0 + gx as i32);
            // 3-octave domain-warped noise (wavelengths 28, 11, 4.5 blocks).
            let qx = value_noise_2d(s_wx, wx / 28.0, wz / 28.0) * 6.5;
            let qz = value_noise_2d(s_wz, wx / 28.0, wz / 28.0) * 6.5;
            let n0 = value_noise_2d(s0, (wx + qx) / 28.0, (wz + qz) / 28.0);
            let n1 = value_noise_2d(s1, (wx + qx * 0.5) / 11.0, (wz + qz * 0.5) / 11.0);
            let n2 = value_noise_2d(s2, wx / 4.5, wz / 4.5);
            let field = 0.58 * n0 + 0.28 * n1 + 0.14 * n2;
            let ds = f64::from(shore_dist[ci]);
            let is_ice = if ds <= 8.0 {
                // Ragged shoreline fast-ice shelf (припай).
                let shore_bias = (1.0 - ds / 8.0).powf(1.2) * 0.78;
                field + shore_bias > 0.26
            } else {
                // Sparse irregular fractured floes (~10-15% area).
                field > 0.44
            };
            if is_ice {
                blocks[i] = 13;
            }
        }
    }
}

struct ChunkParams {
    x: i32,
    z: i32,
    size: usize,
    seed: i64,
    scientific: bool,
    ver: Ver,
    noise3d: bool,
    caves: bool,
    highlight: bool,
    diff_dry: bool,
    valley_factor: bool,
    breach: bool,
}

fn seal_pflood_voxel_banks(n: usize, y_min: i32, y_max: i32, solid: &mut [u8], water: &[u8]) {
    let ny = (y_max - y_min + 1) as usize;
    let cols = n * n;
    let mut top_s = vec![y_min - 1; cols];
    let mut top_w = vec![NO_WATER; cols];
    for ci in 0..cols {
        let base = ci * ny;
        for y in (y_min..=y_max).rev() {
            if solid[base + (y - y_min) as usize] != 0 {
                top_s[ci] = y;
                break;
            }
        }
        for y in ((top_s[ci] + 1).max(y_min)..=y_max).rev() {
            if water[base + (y - y_min) as usize] != 0 {
                top_w[ci] = y;
                break;
            }
        }
    }
    for gz in 0..n {
        for gx in 0..n {
            let ci = gz * n + gx;
            if top_w[ci] != NO_WATER {
                continue;
            }
            let mut max_wt: Option<i32> = None;
            for &(dx, dz) in &[(1_i32, 0_i32), (-1, 0), (0, 1), (0, -1)] {
                let nx = gx as i32 + dx;
                let nz = gz as i32 + dz;
                if nx < 0 || nz < 0 || nx >= n as i32 || nz >= n as i32 {
                    continue;
                }
                let ni = nz as usize * n + nx as usize;
                let wt = top_w[ni];
                if wt >= SEA_LEVEL - 1 {
                    max_wt = Some(max_wt.map_or(wt, |v| v.max(wt)));
                }
            }
            if let Some(wt) = max_wt {
                if top_s[ci] < wt {
                    let base = ci * ny;
                    let from = (top_s[ci] + 1).max(y_min);
                    let to = wt.min(y_max);
                    for y in from..=to {
                        solid[base + (y - y_min) as usize] = 1;
                    }
                }
            }
        }
    }
}

fn build_chunk(p: &ChunkParams) -> Result<Vec<u8>, String> {
    let t_start = Instant::now();
    let size = p.size.clamp(64, 384);
    let n = size as usize;
    let sci = u8::from(p.scientific);
    let mode = mode_of(p.scientific);
    let max_y_all = vanilla_terrain::max_y_for_mode(mode);
    let half = size as i32 / 2;
    let x0 = p.x - half;
    let z0 = p.z - half;
    let mut st = state().lock().map_err(|e| format!("state lock: {e}"))?;

    let mut elastic: Option<ElasticField> = None;
    let mut pflood: Option<PFloodField> = None;
    let use_astar = p.ver == Ver::Astar2d;
    if p.ver == Ver::Elastic || use_astar {
        get_entry(&mut st, p.seed, sci, p.ver)?;
        let entry = st.entries.get(&(p.seed, sci, p.ver)).expect("entry");
        elastic = Some(ElasticField::build_with_router(
            &entry.generator,
            p.seed,
            x0,
            z0,
            n,
            use_astar,
            p.valley_factor,
        )?);
    } else if p.ver == Ver::PFlood {
        get_entry(&mut st, p.seed, sci, p.ver)?;
        let snap_x = p.x.div_euclid(1024) * 1024;
        let snap_z = p.z.div_euclid(1024) * 1024;
        let key = (p.seed as u64, p.scientific, p.breach, snap_x, snap_z);
        if !st.pflood_macros.contains_key(&key) {
            let built = {
                let entry = st.entries.get(&(p.seed, sci, p.ver)).expect("entry");
                Arc::new(PFloodMacro::build(
                    &entry.generator,
                    snap_x,
                    snap_z,
                    p.breach,
                ))
            };
            if st.pflood_macros.len() >= 3 {
                if let Some(old) = st.pflood_macros.keys().next().copied() {
                    st.pflood_macros.remove(&old);
                }
            }
            st.pflood_macros.insert(key, built);
        }
        let macro_arc = Arc::clone(st.pflood_macros.get(&key).expect("pflood macro"));
        let entry = st.entries.get(&(p.seed, sci, p.ver)).expect("entry");
        pflood = Some(PFloodField::build(
            &entry.generator,
            &macro_arc,
            p.seed,
            x0,
            z0,
            n,
            p.valley_factor,
        ));
    }

    // 1. Высоты для диапазона Y.
    let mut heights: Vec<f32> = Vec::with_capacity(n * n);
    let mut tiles_w2: Vec<TileKey> = Vec::new();
    if p.ver == Ver::W2 {
        let pad = 8_i64;
        let tx0 = (i64::from(x0) - pad).div_euclid(TILE_BLOCKS);
        let tx1 = (i64::from(x0) + n as i64 + pad).div_euclid(TILE_BLOCKS);
        let tz0 = (i64::from(z0) - pad).div_euclid(TILE_BLOCKS);
        let tz1 = (i64::from(z0) + n as i64 + pad).div_euclid(TILE_BLOCKS);
        for tz in tz0..=tz1 {
            for tx in tx0..=tx1 {
                get_tile(&mut st, p.seed, sci, tx, tz)?;
                tiles_w2.push((p.seed, sci, Ver::W2, tx, tz));
            }
        }
        for gz in 0..n {
            for gx in 0..n {
                let info = w2_column(
                    &st.tiles,
                    p.seed,
                    sci,
                    i64::from(x0) + gx as i64,
                    i64::from(z0) + gz as i64,
                )?;
                heights.push(info.surf);
            }
        }
    } else if p.ver == Ver::Elastic || p.ver == Ver::Astar2d {
        let ef = elastic.as_ref().expect("elastic built");
        for gz in 0..n {
            for gx in 0..n {
                heights.push(ef.sy_at(x0 + gx as i32, z0 + gz as i32));
            }
        }
    } else if p.ver == Ver::PFlood {
        let pf = pflood.as_ref().expect("pflood built");
        for gz in 0..n {
            for gx in 0..n {
                heights.push(pf.sy_at(x0 + gx as i32, z0 + gz as i32));
            }
        }
    } else {
        let full = !p.noise3d;
        let (nx, step) = if full {
            (n, 1_i32)
        } else {
            ((n + 3) / 4, 4_i32)
        };
        let rect = if p.ver == Ver::Dry {
            st.entries
                .get(&(p.seed, sci, p.ver))
                .map(|_| ())
                .unwrap_or(());
            get_entry(&mut st, p.seed, sci, p.ver)?;
            let entry = st.entries.get(&(p.seed, sci, p.ver)).expect("entry");
            entry
                .terrain
                .surface_rect_dry(&entry.generator, mode, x0, z0, nx, nx, step)
        } else {
            get_entry(&mut st, p.seed, sci, p.ver)?;
            let entry = st.entries.get(&(p.seed, sci, p.ver)).expect("entry");
            entry
                .terrain
                .surface_rect(&entry.generator, mode, x0, z0, nx, nx, step)
        };
        for gz in 0..n {
            for gx in 0..n {
                let i = (gz / step as usize) * nx + (gx / step as usize);
                heights.push(rect[i] as f32);
            }
        }
    }
    let mut min_surf = f32::MAX;
    let mut max_surf = f32::MIN;
    for &h in &heights {
        min_surf = min_surf.min(h);
        max_surf = max_surf.max(h);
    }
    let y_min = (min_surf.floor() as i32 - 12).clamp(20, 56);
    let y_max = ((max_surf.ceil() as i32 + 28).clamp(96, max_y_all)).max(y_min + 8);
    let ny = (y_max - y_min + 1) as usize;

    // 2. Твёрдые блоки.
    let mut solid = vec![0_u8; n * n * ny];
    if p.noise3d {
        let filled = match p.ver {
            Ver::W => {
                let entry = st.entries.get(&(p.seed, sci, p.ver)).expect("entry");
                let valley = if p.valley_factor {
                    Some(WValleyFields::build(&entry.generator, x0, z0, n))
                } else {
                    None
                };
                entry.terrain.fill_solid_volume(
                    &entry.generator,
                    mode,
                    x0,
                    z0,
                    n,
                    n,
                    y_min,
                    y_max,
                    valley
                        .as_ref()
                        .map(|v| v as &dyn vanilla_terrain::VolumeFieldsSource),
                    false,
                    p.caves,
                )
            }
            Ver::Dry => {
                let entry = st.entries.get(&(p.seed, sci, p.ver)).expect("entry");
                entry.terrain.fill_solid_volume(
                    &entry.generator,
                    mode,
                    x0,
                    z0,
                    n,
                    n,
                    y_min,
                    y_max,
                    None,
                    true,
                    p.caves,
                )
            }
            Ver::W2 => {
                let entry = st.entries.get(&(p.seed, sci, p.ver)).expect("entry");
                let fields = TileFields {
                    tiles: &st.tiles,
                    seed: p.seed,
                    sci,
                    generator: &entry.generator,
                    valley_factor: p.valley_factor,
                };
                entry.terrain.fill_solid_volume(
                    &entry.generator,
                    mode,
                    x0,
                    z0,
                    n,
                    n,
                    y_min,
                    y_max,
                    Some(&fields),
                    false,
                    p.caves,
                )
            }
            Ver::Elastic | Ver::Astar2d => {
                let fields = elastic.as_ref().expect("elastic built");
                let entry = st.entries.get(&(p.seed, sci, p.ver)).expect("entry");
                entry.terrain.fill_solid_volume(
                    &entry.generator,
                    mode,
                    x0,
                    z0,
                    n,
                    n,
                    y_min,
                    y_max,
                    Some(fields),
                    false,
                    p.caves,
                )
            }
            Ver::PFlood => {
                let fields = pflood.as_ref().expect("pflood built");
                let entry = st.entries.get(&(p.seed, sci, p.ver)).expect("entry");
                entry.terrain.fill_solid_volume(
                    &entry.generator,
                    mode,
                    x0,
                    z0,
                    n,
                    n,
                    y_min,
                    y_max,
                    Some(fields),
                    false,
                    p.caves,
                )
            }
        };
        solid = filled;
    } else {
        for gz in 0..n {
            for gx in 0..n {
                let top = (heights[gz * n + gx].round() as i32).clamp(y_min, y_max);
                let base = (gz * n + gx) * ny;
                for y in y_min..=top {
                    solid[base + (y - y_min) as usize] = 1;
                }
            }
        }
    }

    let mut cut_blocks = 0_u32;
    let mut fill_blocks = 0_u32;
    let mut dry_solid_vol: Option<Vec<u8>> = None;
    if p.diff_dry && p.ver != Ver::Dry {
        let entry = st
            .entries
            .get(&(p.seed, sci, p.ver))
            .ok_or_else(|| "diff_dry: missing entry".to_string())?;
        let dry_solid = if p.noise3d {
            entry.terrain.fill_solid_volume(
                &entry.generator,
                mode,
                x0,
                z0,
                n,
                n,
                y_min,
                y_max,
                None,
                true,
                p.caves,
            )
        } else {
            let mut v = vec![0_u8; n * n * ny];
            for gz in 0..n {
                let wz = z0 + gz as i32;
                for gx in 0..n {
                    let wx = x0 + gx as i32;
                    let top = entry
                        .generator
                        .dry_surface_at(wx as f64, wz as f64)
                        .ok()
                        .flatten()
                        .unwrap_or(63.0)
                        .round() as i32;
                    let top = top.clamp(y_min, y_max);
                    let base = (gz * n + gx) * ny;
                    for y in y_min..=top {
                        v[base + (y - y_min) as usize] = 1;
                    }
                }
            }
            v
        };
        for i in 0..dry_solid.len() {
            if dry_solid[i] == 1 && solid[i] == 0 {
                cut_blocks += 1;
            } else if dry_solid[i] == 0 && solid[i] == 1 {
                fill_blocks += 1;
            }
        }
        dry_solid_vol = Some(dry_solid);
    }

    // 3. Вода + контексты колонок (для материалов дна/берега).
    let mut water = vec![0_u8; n * n * ny];
    let mut col_ctx: Vec<Option<WaterColumn>> = vec![None; n * n];
    let synth_w2 = |info: &W2Column| -> WaterColumn {
        let (kind, body) = if info.wadi {
            (SurfaceKind::DryBasin, WaterBody::DryBasin)
        } else {
            (info.kind, info.body)
        };
        let level = if info.level.is_finite() {
            info.level.round() as i32
        } else {
            f64::from(SEA_LEVEL) as i32
        };
        WaterColumn {
            level,
            bed: info.bed.round() as i32,
            surface: info.surf.round() as i32,
            kind,
            body,
            flow: info.flow,
            bed_mat: info.bed_mat,
            shore_mat: info.shore_mat,
            ..WaterColumn::default()
        }
    };
    let put_water = |water: &mut Vec<u8>,
                     solid: &[u8],
                     gx: usize,
                     gz: usize,
                     bed: i32,
                     level: i32,
                     wtype: u8| {
        let top = if wtype == 9 { level } else { level - 1 };
        let base = (gz * n + gx) * ny;
        let from = (bed + 1).max(y_min);
        let to = top.min(y_max);
        for y in from..=to {
            let i = base + (y - y_min) as usize;
            if solid[i] == 0 {
                water[i] = wtype;
            }
        }
    };
    match p.ver {
        Ver::W => {
            let entry = st.entries.get(&(p.seed, sci, p.ver)).expect("entry");
            for gz in 0..n {
                for gx in 0..n {
                    let wx = x0 + gx as i32;
                    let wz = z0 + gz as i32;
                    let col = entry.generator.water_column(f64::from(wx), f64::from(wz));
                    col_ctx[gz * n + gx] = Some(col);
                    if col.level == WaterColumn::NONE {
                        continue;
                    }
                    let bed = if col.bed == WaterColumn::NONE {
                        y_min - 1
                    } else {
                        col.bed
                    };
                    put_water(
                        &mut water,
                        &solid,
                        gx,
                        gz,
                        bed,
                        col.level,
                        water_type(col.kind, col.flow),
                    );
                }
            }
        }
        Ver::W2 => {
            for gz in 0..n {
                for gx in 0..n {
                    let wx = i64::from(x0) + gx as i64;
                    let wz = i64::from(z0) + gz as i64;
                    let info = w2_column(&st.tiles, p.seed, sci, wx, wz)?;
                    let ci = gz * n + gx;
                    let wet = info.level.is_finite()
                        || info.river.is_some_and(|c| c.level != WaterColumn::NONE);
                    col_ctx[ci] = match &info.river {
                        Some(col) => Some(*col),
                        None if wet || info.ocean || info.wadi => Some(synth_w2(&info)),
                        None => None,
                    };
                    if let Some(col) = &info.river {
                        if col.level == WaterColumn::NONE {
                            continue;
                        }
                        let bed = if col.bed == WaterColumn::NONE {
                            y_min - 1
                        } else {
                            col.bed
                        };
                        put_water(
                            &mut water,
                            &solid,
                            gx,
                            gz,
                            bed,
                            col.level,
                            water_type(SurfaceKind::River, col.flow),
                        );
                    } else if !info.dry_override && info.level.is_finite() && !info.ocean {
                        put_water(
                            &mut water,
                            &solid,
                            gx,
                            gz,
                            info.bed.round() as i32,
                            info.level.round() as i32,
                            water_type(info.kind, info.flow),
                        );
                    }
                }
            }
        }
        Ver::Elastic | Ver::Astar2d => {
            let ef = elastic.as_ref().expect("elastic built");
            for gz in 0..n {
                for gx in 0..n {
                    let ci = gz * n + gx;
                    let wx = x0 + gx as i32;
                    let wz = z0 + gz as i32;
                    let col = ef.col_at(wx, wz);
                    col_ctx[ci] = col;
                    if let Some(col) = col {
                        if col.level == WaterColumn::NONE {
                            continue;
                        }
                        let bed = if col.bed == WaterColumn::NONE {
                            y_min - 1
                        } else {
                            col.bed
                        };
                        put_water(
                            &mut water,
                            &solid,
                            gx,
                            gz,
                            bed,
                            col.level,
                            water_type(SurfaceKind::River, col.flow),
                        );
                    }
                }
            }
        }
        Ver::Dry => {}
        Ver::PFlood => {
            let pf = pflood.as_ref().expect("pflood built");
            for gz in 0..n {
                for gx in 0..n {
                    let ci = gz * n + gx;
                    let wx = x0 + gx as i32;
                    let wz = z0 + gz as i32;
                    let col = pf.col_at(wx, wz);
                    col_ctx[ci] = col;
                    if let Some(col) = col {
                        if col.level == WaterColumn::NONE {
                            continue;
                        }
                        let wtype = water_type(col.kind, col.flow);
                        if col.kind == SurfaceKind::Lake {
                            let top_y = (col.level - 1).min(y_max);
                            let base = ci * ny;
                            for y in (y_min..=top_y).rev() {
                                let idx = base + (y - y_min) as usize;
                                if solid[idx] != 0 {
                                    break;
                                }
                                water[idx] = wtype;
                            }
                        } else {
                            let bed = if col.bed == WaterColumn::NONE {
                                y_min - 1
                            } else {
                                col.bed
                            };
                            let wlevel = if wtype == 9 { col.level - 1 } else { col.level };
                            put_water(&mut water, &solid, gx, gz, bed, wlevel, wtype);
                        }
                    }
                }
            }
        }
    }
    // 4. Верхний твёрдый блок по колонкам (до заливки океана: она должна
    // заполнять только открытое небо, а не подземные пещеры под горами).
    let cols = n * n;
    if p.ver == Ver::PFlood {
        if let Some(pf) = pflood.as_ref() {
            apply_special_lakes(
                p.seed as u64,
                &pf.lakes,
                x0,
                z0,
                n,
                ny,
                y_min,
                y_max,
                &mut solid,
                &mut water,
                &mut col_ctx,
            );
        }
        seal_pflood_voxel_banks(n, y_min, y_max, &mut solid, &water);
    }
    let mut surf_top = vec![NO_WATER + 1_i32; cols]; // NO_WATER+1 = "нет и столба"
    for gz in 0..n {
        for gx in 0..n {
            let base = (gz * n + gx) * ny;
            let ci = gz * n + gx;
            for y in (y_min..=y_max).rev() {
                let i = base + (y - y_min) as usize;
                if solid[i] != 0 {
                    surf_top[ci] = y;
                    break;
                }
            }
        }
    }

    // Ванильный океан: y <= 62, только в открытом небе выше поверхности (и не поверх озёр).
    for gz in 0..n {
        let base = gz * n * ny;
        for gx in 0..n {
            let ci = gz * n + gx;
            if col_ctx[ci]
                .as_ref()
                .is_some_and(|c| c.kind == SurfaceKind::Lake)
            {
                continue;
            }
            let col_base = base + gx * ny;
            for y in y_min..=SEA_LEVEL - 1 {
                if y <= surf_top[ci] {
                    break; // ниже верхнего твёрдого блока — не океан
                }
                let i = col_base + (y - y_min) as usize;
                if solid[i] == 0 && water[i] == 0 {
                    water[i] = 8;
                }
            }
        }
    }

    // Уровень воды по колонкам — только поверхностная вода (верхний блок воды
    // не ниже верхнего твёрдого блока), чтобы пещеры не считались реками.
    let mut wlevel = vec![NO_WATER; cols];
    let mut wtop_type = vec![0_u8; cols];
    for gz in 0..n {
        for gx in 0..n {
            let base = (gz * n + gx) * ny;
            let ci = gz * n + gx;
            for y in (y_min..=y_max).rev() {
                let i = base + (y - y_min) as usize;
                if water[i] != 0 {
                    if y >= surf_top[ci] {
                        wlevel[ci] = y + 1;
                        wtop_type[ci] = water[i];
                    }
                    break;
                }
            }
        }
    }

    // 5. Диагностика: протечки, губы, окопы.
    let mut flags = vec![0_u8; cols];
    let mut dist = vec![255_u8; cols];
    let mut queue = VecDeque::new();
    for ci in 0..cols {
        if wlevel[ci] != NO_WATER {
            dist[ci] = 0;
            queue.push_back(ci);
        }
    }
    while let Some(ci) = queue.pop_front() {
        let d = dist[ci];
        if d >= 8 {
            continue;
        }
        let (cx, cz) = (ci % n, ci / n);
        for (dx, dz) in [(0_i32, 1), (0, -1), (1, 0), (-1, 0)] {
            let nx = cx as i32 + dx;
            let nz = cz as i32 + dz;
            if nx < 0 || nz < 0 || nx as usize >= n || nz as usize >= n {
                continue;
            }
            let ni = nz as usize * n + nx as usize;
            if dist[ni] == 255 {
                dist[ni] = d + 1;
                queue.push_back(ni);
            }
        }
    }
    let has = |ci: usize| ci < cols;
    let _ = has;
    let mut leaks = 0_u32;
    let mut lips = 0_u32;
    let mut trenches = 0_u32;
    let wl_at = |ci: usize| -> i32 {
        if wlevel[ci] == NO_WATER {
            NO_WATER
        } else {
            wlevel[ci]
        }
    };
    for gz in 0..n {
        for gx in 0..n {
            let ci = gz * n + gx;
            if wlevel[ci] != NO_WATER || surf_top[ci] <= NO_WATER {
                continue;
            }
            let surf = surf_top[ci];
            // Максимальный уровень воды поблизости (в радиусе 3).
            let mut near_wl = NO_WATER;
            let mut adj_wl = NO_WATER;
            for dz in -3_i32..=3 {
                for dx in -3_i32..=3 {
                    let nx = gx as i32 + dx;
                    let nz = gz as i32 + dz;
                    if nx < 0 || nz < 0 || nx as usize >= n || nz as usize >= n {
                        continue;
                    }
                    let ni = nz as usize * n + nx as usize;
                    let wl = wl_at(ni);
                    if wl == NO_WATER {
                        continue;
                    }
                    if dx.abs().max(dz.abs()) <= 3 {
                        near_wl = near_wl.max(wl);
                    }
                    if dx.abs() + dz.abs() <= 1 {
                        adj_wl = adj_wl.max(wl);
                    }
                }
            }
            if near_wl == NO_WATER {
                continue;
            }
            let d = dist[ci];
            // Протечка: сухая колонка у воды ниже верхнего блока соседней воды
            // (учитываем только «морские» уровни >= 63).
            if d <= 1 && near_wl >= SEA_LEVEL && surf < near_wl - 1 {
                flags[ci] = 10;
                leaks += 1;
                continue;
            }
            // Окоп: берег прямо у воды на 4+ блока выше воды.
            if d <= 1 && adj_wl != NO_WATER && surf >= adj_wl + 3 {
                flags[ci] = 12;
                trenches += 1;
                continue;
            }
            // Губа: берег (1–3 от воды) выше воды, а дальше (4–8) суша ниже на 2+.
            if (1..=3).contains(&d) && surf >= near_wl - 1 {
                let mut lip = false;
                'ring: for dz in -8_i32..=8 {
                    for dx in -8_i32..=8 {
                        let r = dx.abs().max(dz.abs());
                        if !(4..=8).contains(&r) {
                            continue;
                        }
                        let nx = gx as i32 + dx;
                        let nz = gz as i32 + dz;
                        if nx < 0 || nz < 0 || nx as usize >= n || nz as usize >= n {
                            continue;
                        }
                        let ni = nz as usize * n + nx as usize;
                        if wlevel[ni] != NO_WATER {
                            continue;
                        }
                        let ns = surf_top[ni];
                        if ns > NO_WATER && ns <= surf - 2 {
                            lip = true;
                            break 'ring;
                        }
                    }
                }
                if lip {
                    flags[ci] = 11;
                    lips += 1;
                }
            }
        }
    }

    // 6. Климат суши (грубая сетка с шагом 8 блоков).
    let clim_step = 8_usize;
    let clim_nx = n / clim_step + 2;
    let clim_nz = n / clim_step + 2;
    let mut clim_t = vec![0.0_f32; clim_nx * clim_nz];
    let mut clim_arid = vec![0.0_f32; clim_nx * clim_nz];
    {
        let entry = st.entries.get(&(p.seed, sci, p.ver)).expect("entry");
        for cz in 0..clim_nz {
            for cx in 0..clim_nx {
                let wx = x0 + (cx * clim_step) as i32;
                let wz = z0 + (cz * clim_step) as i32;
                let (mut t, mut a) = (10.0_f32, 1.0_f32);
                if let Some(c) = entry.generator.climate_sample(f64::from(wx), f64::from(wz)) {
                    t = c.temperature.t_c as f32;
                    a = c.precip.ratio as f32;
                }
                clim_t[cz * clim_nx + cx] = t;
                clim_arid[cz * clim_nx + cx] = a;
            }
        }
    }
    let clim_at = |wx: i32, wz: i32| -> (f32, f32) {
        let cx = (((wx - x0) / clim_step as i32 + 1).clamp(0, clim_nx as i32 - 1)) as usize;
        let cz = (((wz - z0) / clim_step as i32 + 1).clamp(0, clim_nz as i32 - 1)) as usize;
        (clim_t[cz * clim_nx + cx], clim_arid[cz * clim_nx + cx])
    };

    // 7. Типы блоков: климат, материалы дна/берегов, пляжи.
    let mut blocks = vec![0_u8; n * n * ny];
    let mut grass_tint = vec![[255_u8; 3]; n * n];
    let seed_u = p.seed as u64;
    for gz in 0..n {
        for gx in 0..n {
            let ci = gz * n + gx;
            let base = (gz * n + gx) * ny;
            let top = surf_top[ci];
            let wx = x0 + gx as i32;
            let wz = z0 + gz as i32;
            let mut steep = false;
            for (dx, dz) in [(0_i32, 1), (0, -1), (1, 0), (-1, 0)] {
                let nx = gx as i32 + dx;
                let nz = gz as i32 + dz;
                if nx < 0 || nz < 0 || nx as usize >= n || nz as usize >= n {
                    continue;
                }
                let ni = nz as usize * n + nx as usize;
                if surf_top[ni] > NO_WATER && (surf_top[ni] - top).abs() >= 3 {
                    steep = true;
                }
            }
            let underwater = wlevel[ci] != NO_WATER && top < wlevel[ci] - 1;
            let wadi = col_ctx[ci]
                .as_ref()
                .is_some_and(|c| c.kind == SurfaceKind::DryBasin);
            let (t_c, arid) = clim_at(wx, wz);
            let t_eff = t_c - (top - 64).max(0) as f32 * 0.065;
            let desert = t_eff >= 20.0 && arid >= 2.2;
            let cold = t_eff <= -1.0;
            grass_tint[ci] = if t_eff >= 18.0 && arid >= 1.4 {
                [255, 224, 170]
            } else if t_eff < 6.0 {
                [176, 202, 180]
            } else {
                [255, 255, 255]
            };
            // Верхний твёрдый блок.
            let top_type = if p.highlight && flags[ci] != 0 {
                flags[ci]
            } else if underwater || wadi {
                let col = col_ctx[ci];
                let rapid = col.as_ref().is_some_and(|c| is_rapid_flow(c.flow));
                match col.and_then(|c| ab_water::resolved_bed_material(seed_u, wx, wz, &c)) {
                    Some(mat) => material_block(mat, rapid).max(1),
                    None => {
                        if steep || top < 50 {
                            3
                        } else {
                            2
                        }
                    }
                }
            } else if steep {
                3
            } else if cold {
                5
            } else if desert {
                4
            } else if top <= 65 && {
                // Песчаный пляж — только у океанской воды (не речная пойма).
                let mut ocean_near = false;
                'oc: for dz in -2_i32..=2 {
                    for dx in -2_i32..=2 {
                        let nx = gx as i32 + dx;
                        let nz = gz as i32 + dz;
                        if nx < 0 || nz < 0 || nx as usize >= n || nz as usize >= n {
                            continue;
                        }
                        let ni = nz as usize * n + nx as usize;
                        if wlevel[ni] == SEA_LEVEL && wtop_type[ni] == 8 {
                            ocean_near = true;
                            break 'oc;
                        }
                    }
                }
                ocean_near
            } {
                4
            } else if dist[ci] != 255 && dist[ci] <= 2 && !underwater {
                // Сухой берег: материал берега из мода, если он есть.
                let mut near_wl = NO_WATER;
                let mut shore_col: Option<WaterColumn> = None;
                for dz in -2_i32..=2 {
                    for dx in -2_i32..=2 {
                        let nx = gx as i32 + dx;
                        let nz = gz as i32 + dz;
                        if nx < 0 || nz < 0 || nx as usize >= n || nz as usize >= n {
                            continue;
                        }
                        let ni = nz as usize * n + nx as usize;
                        if wlevel[ni] != NO_WATER {
                            near_wl = near_wl.max(wlevel[ni]);
                        }
                        if shore_col.is_none() {
                            if let Some(c) = &col_ctx[ni] {
                                if c.shore_mat != BedMaterial::None {
                                    shore_col = Some(*c);
                                }
                            }
                        }
                    }
                }
                if let (Some(c), true) = (shore_col, near_wl != NO_WATER) {
                    let is_top = top > near_wl + 1;
                    match ab_water::resolved_shore_material(seed_u, wx, wz, &c, is_top) {
                        Some(mat) => material_block(mat, false).max(1),
                        None => 1,
                    }
                } else {
                    1
                }
            } else {
                1
            };
            for y in y_min..=y_max {
                let i = base + (y - y_min) as usize;
                if solid[i] == 0 {
                    blocks[i] = water[i];
                    continue;
                }
                if y == top {
                    blocks[i] = top_type;
                } else if top - y <= if desert { 4 } else { 3 } {
                    if desert {
                        blocks[i] = 21;
                    } else if steep {
                        blocks[i] = 3;
                    } else {
                        blocks[i] = 2;
                    }
                } else {
                    blocks[i] = 3;
                }
            }
        }
    }

    if p.ver == Ver::PFlood {
        if let Some(pf) = pflood.as_ref() {
            apply_special_lake_blocks(
                p.seed as u64,
                &pf.lakes,
                x0,
                z0,
                n,
                ny,
                y_min,
                y_max,
                &surf_top,
                &solid,
                &mut blocks,
            );
        }
        add_proglacial_ice(
            p.seed as u64,
            &mut blocks,
            &col_ctx,
            &wlevel,
            NO_WATER,
            x0,
            z0,
            n,
            ny,
            y_min,
        );
    }

    // 7. Счётчики рек/озёр по колонкам.
    let mut river_cols = 0_u32;
    let mut lake_cols = 0_u32;
    for gz in 0..n {
        for gx in 0..n {
            let base = (gz * n + gx) * ny;
            let mut saw = [false; 2];
            for y in y_min..=y_max {
                let t = water[base + (y - y_min) as usize];
                if t == 7 {
                    saw[0] = true;
                } else if t == 8 || t == 9 {
                    saw[1] = true;
                }
            }
            river_cols += u32::from(saw[0]);
            lake_cols += u32::from(saw[1]);
        }
    }

    // 8. Меш.
    let grid = VoxelGrid {
        nx: n,
        nz: n,
        y_min,
        y_max,
        data: blocks,
    };
    let mut mesh = build_mesh(&grid, x0, z0, &grass_tint);
    if let Some(dry_solid) = &dry_solid_vol {
        append_diff_mesh(&mut mesh, n, x0, z0, y_min, y_max, &solid, dry_solid);
    }
    let build_ms = t_start.elapsed().as_millis() as u32;

    // 9. Заголовок + тело.
    let center_ci = (n / 2) * n + n / 2;
    let cam_surf = if surf_top[center_ci] > NO_WATER {
        surf_top[center_ci]
    } else {
        SEA_LEVEL
    };
    let mut out = Vec::with_capacity(76 + mesh.opaque.len() + mesh.water.len());
    out.extend_from_slice(b"L3D3");
    out.extend_from_slice(&x0.to_le_bytes());
    out.extend_from_slice(&z0.to_le_bytes());
    out.extend_from_slice(&(n as i32).to_le_bytes());
    out.extend_from_slice(&y_min.to_le_bytes());
    out.extend_from_slice(&y_max.to_le_bytes());
    let cx = x0 as f32 + n as f32 / 2.0;
    let cz = z0 as f32 + n as f32 / 2.0;
    out.extend_from_slice(&(cx - 32.0).to_le_bytes());
    out.extend_from_slice(&((cam_surf + 32) as f32).to_le_bytes());
    out.extend_from_slice(&(cz - 46.0).to_le_bytes());
    out.extend_from_slice(&mesh.opaque_quads.to_le_bytes());
    out.extend_from_slice(&mesh.water_quads.to_le_bytes());
    out.extend_from_slice(&build_ms.to_le_bytes());
    out.extend_from_slice(&leaks.to_le_bytes());
    out.extend_from_slice(&lips.to_le_bytes());
    out.extend_from_slice(&trenches.to_le_bytes());
    out.extend_from_slice(&river_cols.to_le_bytes());
    out.extend_from_slice(&lake_cols.to_le_bytes());
    out.extend_from_slice(&cut_blocks.to_le_bytes());
    out.extend_from_slice(&fill_blocks.to_le_bytes());
    out.extend_from_slice(&mesh.opaque);
    out.extend_from_slice(&mesh.water);
    Ok(out)
}

// ---------------------------------------------------------------------------
// HTTP
// ---------------------------------------------------------------------------

fn http_response(status: &str, content_type: &str, body: &[u8]) -> Vec<u8> {
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let mut out = head.into_bytes();
    out.extend_from_slice(body);
    out
}

fn parse_query(query: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for pair in query.split('&') {
        let Some((k, v)) = pair.split_once('=') else {
            continue;
        };
        let decode = |s: &str| -> String {
            let bytes = s.as_bytes();
            let mut out = Vec::with_capacity(bytes.len());
            let mut i = 0;
            while i < bytes.len() {
                match bytes[i] {
                    b'%' if i + 2 < bytes.len() + 1 && i + 2 <= bytes.len() - 1 => {
                        let hex = &s[i + 1..i + 3];
                        if let Ok(v) = u8::from_str_radix(hex, 16) {
                            out.push(v);
                            i += 3;
                        } else {
                            out.push(bytes[i]);
                            i += 1;
                        }
                    }
                    b'+' => {
                        out.push(b' ');
                        i += 1;
                    }
                    b => {
                        out.push(b);
                        i += 1;
                    }
                }
            }
            String::from_utf8_lossy(&out).into_owned()
        };
        map.insert(decode(k), decode(v));
    }
    map
}

fn q_str<'a>(q: &'a HashMap<String, String>, k: &str, d: &'a str) -> &'a str {
    q.get(k).map(String::as_str).unwrap_or(d)
}

fn handle_lakes(query: &str) -> Vec<u8> {
    let q = parse_query(query);
    let x = q.get("x").and_then(|v| v.parse::<i32>().ok()).unwrap_or(0);
    let z = q.get("z").and_then(|v| v.parse::<i32>().ok()).unwrap_or(0);
    let seed = q
        .get("seed")
        .and_then(|v| v.parse::<i64>().ok())
        .unwrap_or(42);
    let sci = q.get("mode").is_some_and(|m| m == "scientific");
    let breach = q
        .get("breach")
        .map(|v| v == "1" || v == "true")
        .unwrap_or(true);
    let snap_x = x.div_euclid(1024) * 1024;
    let snap_z = z.div_euclid(1024) * 1024;
    let mut st = match state().lock() {
        Ok(g) => g,
        Err(e) => {
            return http_response(
                "500 Internal Server Error",
                "text/plain; charset=utf-8",
                format!("state lock: {e}").as_bytes(),
            );
        }
    };
    let m = match get_pflood_macro(&mut st, seed, sci, breach, snap_x, snap_z) {
        Ok(m) => m,
        Err(e) => {
            return http_response(
                "500 Internal Server Error",
                "text/plain; charset=utf-8",
                e.as_bytes(),
            );
        }
    };
    let mut out = String::from("[");
    for (i, l) in m.lakes.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str(&format!(
            "{{\"kind\":{},\"code\":\"{}\",\"name\":\"{}\",\"x\":{:.1},\"z\":{:.1},\"r\":{:.1},\"y\":{:.1},\"flow\":{}}}",
            l.kind.code(),
            l.kind.code_str(),
            l.kind.name(),
            l.cx,
            l.cz,
            l.radius,
            l.water_y,
            l.flow_through
        ));
    }
    out.push(']');
    http_response("200 OK", "application/json; charset=utf-8", out.as_bytes())
}

fn handle_chunk(query: &str) -> Vec<u8> {
    let q = parse_query(query);
    let get_str = |k: &str| q_str(&q, k, "");
    let get_bool = |k: &str, d: bool| q.get(k).map(|v| v == "1" || v == "true").unwrap_or(d);
    let parse_num =
        |k: &str, d: i64| -> i64 { q.get(k).and_then(|v| v.parse::<i64>().ok()).unwrap_or(d) };
    let Some(ver) = Ver::parse(if get_str("ver").is_empty() {
        "w"
    } else {
        get_str("ver")
    }) else {
        return http_response("400 Bad Request", "text/plain; charset=utf-8", b"bad ver");
    };
    let params = ChunkParams {
        x: parse_num("x", 58) as i32,
        z: parse_num("z", -131) as i32,
        size: parse_num("size", 256).clamp(64, 384) as usize,
        seed: parse_num("seed", 42),
        scientific: get_str("mode") == "scientific",
        ver,
        noise3d: get_bool("noise3d", true),
        caves: get_bool("caves", false),
        highlight: get_bool("highlight", false),
        diff_dry: get_bool("diff_dry", false),
        valley_factor: get_bool("vf", false),
        breach: get_bool("breach", true),
    };
    match build_chunk(&params) {
        Ok(body) => http_response("200 OK", "application/octet-stream", &body),
        Err(e) => {
            eprintln!("[sandbox3d] chunk error: {e}");
            http_response(
                "500 Internal Server Error",
                "text/plain; charset=utf-8",
                e.as_bytes(),
            )
        }
    }
}

fn handle_minimap() -> Vec<u8> {
    match std::fs::read("_tmp_bigmap/bigmap_4096x4096_seed42.png") {
        Ok(bytes) => http_response("200 OK", "image/png", &bytes),
        Err(_) => http_response(
            "404 Not Found",
            "text/plain; charset=utf-8",
            b"minimap not found: run `w2_ab_seamless bigmap 16 0 0 _tmp_bigmap`",
        ),
    }
}

const MM_G: usize = 256;
const MM_SPAN: i32 = 4096;
const MM_STEP: f64 = 16.0;

fn mm_lerp3(a: [u8; 3], b: [u8; 3], t: f64) -> [u8; 3] {
    [
        (f64::from(a[0]) + (f64::from(b[0]) - f64::from(a[0])) * t).round() as u8,
        (f64::from(a[1]) + (f64::from(b[1]) - f64::from(a[1])) * t).round() as u8,
        (f64::from(a[2]) + (f64::from(b[2]) - f64::from(a[2])) * t).round() as u8,
    ]
}

fn mm_relief_color(h: f64) -> [u8; 3] {
    if h < 63.0 {
        let t = ((h - 32.0) / (62.9 - 32.0)).clamp(0.0, 1.0);
        mm_lerp3([18, 52, 118], [46, 116, 188], t)
    } else if h < 74.0 {
        let t = ((h - 63.0) / 11.0).clamp(0.0, 1.0);
        mm_lerp3([86, 156, 70], [112, 166, 76], t)
    } else if h < 105.0 {
        let t = ((h - 74.0) / 31.0).clamp(0.0, 1.0);
        mm_lerp3([112, 166, 76], [142, 148, 94], t)
    } else if h < 150.0 {
        [128, 126, 120]
    } else {
        [236, 242, 248]
    }
}

fn mm_put_rgb(rgba: &mut [u8], idx: usize, c: [u8; 3]) {
    let o = idx * 4;
    rgba[o] = c[0];
    rgba[o + 1] = c[1];
    rgba[o + 2] = c[2];
    rgba[o + 3] = 255;
}

fn mm_blend_rgb(rgba: &mut [u8], idx: usize, c: [u8; 3], alpha: f64) {
    let o = idx * 4;
    if rgba[o + 3] == 0 {
        mm_put_rgb(rgba, idx, c);
        return;
    }
    for k in 0..3 {
        rgba[o + k] =
            (f64::from(rgba[o + k]) * (1.0 - alpha) + f64::from(c[k]) * alpha).round() as u8;
    }
    rgba[o + 3] = 255;
}

fn mm_sample_raw(raw_h: &[f64], origin_x: i32, origin_z: i32, x: f64, z: f64) -> f64 {
    let fx = ((x - f64::from(origin_x) - MM_STEP * 0.5) / MM_STEP).clamp(0.0, (MM_G - 1) as f64);
    let fz = ((z - f64::from(origin_z) - MM_STEP * 0.5) / MM_STEP).clamp(0.0, (MM_G - 1) as f64);
    let ix = fx.floor() as usize;
    let iz = fz.floor() as usize;
    let ix1 = (ix + 1).min(MM_G - 1);
    let iz1 = (iz + 1).min(MM_G - 1);
    let tx = fx - ix as f64;
    let tz = fz - iz as f64;
    let a = raw_h[iz * MM_G + ix];
    let b = raw_h[iz * MM_G + ix1];
    let c = raw_h[iz1 * MM_G + ix];
    let d = raw_h[iz1 * MM_G + ix1];
    a + (b - a) * tx + (c - a) * tz + (a - b - c + d) * tx * tz
}

fn mm_draw_relief(raw_h: &[f64], dim: usize, step: f64, rgba: &mut [u8]) {
    let shade_k = if step > 8.0 { 0.014 } else { 0.022 };
    for gz in 0..dim {
        for gx in 0..dim {
            let idx = gz * dim + gx;
            let h = raw_h[idx];
            let base = mm_relief_color(h);
            let h_xp = raw_h[gz * dim + (gx + 1).min(dim - 1)];
            let h_xm = raw_h[gz * dim + gx.saturating_sub(1)];
            let h_zp = raw_h[(gz + 1).min(dim - 1) * dim + gx];
            let h_zm = raw_h[gz.saturating_sub(1) * dim + gx];
            let shade = (0.94 - shade_k * ((h_xp - h_xm) + (h_zp - h_zm))).clamp(0.48, 1.24);
            let shaded = [
                (f64::from(base[0]) * shade).clamp(0.0, 255.0).round() as u8,
                (f64::from(base[1]) * shade).clamp(0.0, 255.0).round() as u8,
                (f64::from(base[2]) * shade).clamp(0.0, 255.0).round() as u8,
            ];
            mm_put_rgb(rgba, idx, shaded);
        }
    }
}

fn mm_overlay_pflood(m: &PFloodMacro, rgba: &mut [u8]) {
    const MAIN_RIVER_ACC: f64 = 4500.0;
    for i in 0..PF_G * PF_G {
        if m.lake_active[i] {
            let depth = ((m.lake_w[i] - m.work_h[i]).clamp(0.0, 12.0)) / 12.0;
            let c = if m.lake_kind[i] == LakeKind14::Lagoon.code() {
                mm_lerp3([52, 214, 216], [18, 146, 178], depth)
            } else {
                mm_lerp3([68, 198, 232], [24, 118, 196], depth)
            };
            mm_put_rgb(rgba, i, c);
        }
    }
    let mut river_cov = vec![0.0_f32; PF_G * PF_G];
    let mut river_main = vec![false; PF_G * PF_G];
    for ch in &m.smooth_chains {
        if ch.pts.len() < 2 {
            continue;
        }
        for k in 0..ch.pts.len() - 1 {
            let a = ch.pts[k];
            let b = ch.pts[k + 1];
            let dx = b.x - a.x;
            let dz = b.z - a.z;
            let len = dx.hypot(dz);
            let steps = ((len / 3.5).ceil() as usize).max(1);
            for s in 0..=steps {
                let t = s as f64 / steps as f64;
                let wx = a.x + dx * t;
                let wz = a.z + dz * t;
                let acc = a.acc + (b.acc - a.acc) * t;
                let mut hw = river_hw(acc);
                if !ch.from_lake {
                    let kf = k as f64 + t;
                    hw *= 0.35 + 0.65 * smoothstep01(kf / 4.0);
                }
                let px = (wx - f64::from(m.origin_x)) / f64::from(PF_STEP) - 0.5;
                let pz = (wz - f64::from(m.origin_z)) / f64::from(PF_STEP) - 0.5;
                let cgx = px.round() as i32;
                let cgz = pz.round() as i32;
                if cgx < 0 || cgz < 0 || cgx >= PF_G as i32 || cgz >= PF_G as i32 {
                    continue;
                }
                let ci = cgz as usize * PF_G + cgx as usize;
                if m.lake_active[ci] || m.work_h[ci] < 63.0 {
                    continue;
                }
                let rad = (0.35 + 0.095 * hw).clamp(0.48, 1.35);
                let is_main = acc >= MAIN_RIVER_ACC;
                let r_ceil = (rad + 0.6).ceil() as i32;
                let cx0 = px.floor() as i32;
                let cz0 = pz.floor() as i32;
                for oz in -r_ceil..=r_ceil {
                    let gz = cz0 + oz;
                    if gz < 0 || gz >= PF_G as i32 {
                        continue;
                    }
                    for ox in -r_ceil..=r_ceil {
                        let gx = cx0 + ox;
                        if gx < 0 || gx >= PF_G as i32 {
                            continue;
                        }
                        let idx = gz as usize * PF_G + gx as usize;
                        if m.lake_active[idx] || m.work_h[idx] < 63.0 {
                            continue;
                        }
                        let d = (f64::from(gx) - px).hypot(f64::from(gz) - pz);
                        let cov = ((rad + 0.45 - d) / 0.85).clamp(0.0, 1.0) as f32;
                        if cov > river_cov[idx] {
                            river_cov[idx] = cov;
                            river_main[idx] = is_main;
                        } else if is_main && cov > 0.2 {
                            river_main[idx] = true;
                        }
                    }
                }
            }
        }
    }
    for i in 0..PF_G * PF_G {
        let cov = river_cov[i] as f64;
        if cov > 0.01 {
            let c = if river_main[i] {
                [120, 238, 255]
            } else {
                [82, 224, 255]
            };
            mm_blend_rgb(rgba, i, c, cov);
        }
    }
    let cell_ranges = |reach: f64, cx: f64, cz: f64| -> (i32, i32, i32, i32) {
        let gx0 = ((cx - reach - f64::from(m.origin_x) - 4.0) / f64::from(PF_STEP)).floor() as i32;
        let gx1 = ((cx + reach - f64::from(m.origin_x) - 4.0) / f64::from(PF_STEP)).ceil() as i32;
        let gz0 = ((cz - reach - f64::from(m.origin_z) - 4.0) / f64::from(PF_STEP)).floor() as i32;
        let gz1 = ((cz + reach - f64::from(m.origin_z) - 4.0) / f64::from(PF_STEP)).ceil() as i32;
        (
            gx0.clamp(0, PF_G as i32 - 1),
            gx1.clamp(0, PF_G as i32 - 1),
            gz0.clamp(0, PF_G as i32 - 1),
            gz1.clamp(0, PF_G as i32 - 1),
        )
    };
    for inst in m.lakes.iter().filter(|l| l.special) {
        let reach = match inst.kind {
            LakeKind14::Meteorite => inst.radius * 1.15 + 14.0,
            LakeKind14::Cenote => inst.radius * 1.32 + 3.0,
            LakeKind14::Subglacial => inst.radius * 1.24 + 2.5,
            LakeKind14::Thermokarst | LakeKind14::Travertine => {
                let mut r = inst.radius * 1.3;
                for p in &inst.pools {
                    r = r.max((p.cx - inst.cx).hypot(p.cz - inst.cz) + p.radius * 1.34);
                }
                r
            }
            _ => inst.radius * 1.22,
        };
        let (gx0, gx1, gz0, gz1) = cell_ranges(reach, inst.cx, inst.cz);
        for gz in gz0..=gz1 {
            for gx in gx0..=gx1 {
                let idx = gz as usize * PF_G + gx as usize;
                let wx = f64::from(m.origin_x + gx * PF_STEP + 4);
                let wz = f64::from(m.origin_z + gz * PF_STEP + 4);
                let d = (wx - inst.cx).hypot(wz - inst.cz);
                match inst.kind {
                    LakeKind14::Oxbow | LakeKind14::LandslideDam => {
                        let r_warp =
                            warped_radius(m.seed, "lake.warp.ol", wx, wz, inst.radius, 0.16);
                        if lake_norm(inst, wx, wz) * (inst.radius / r_warp.max(1.0)) <= 1.0
                            && !(inst.kind == LakeKind14::Oxbow && lake_in_cut(inst, wx, wz))
                        {
                            mm_put_rgb(rgba, idx, [40, 170, 235]);
                        }
                    }
                    LakeKind14::Travertine => {
                        if inst.pools.iter().any(|p| {
                            let r = warped_radius(m.seed, "lake.warp.tr", wx, wz, p.radius, 0.25);
                            (wx - p.cx).hypot(wz - p.cz) <= r
                        }) {
                            mm_put_rgb(rgba, idx, [64, 188, 230]);
                        }
                    }
                    LakeKind14::Thermokarst => {
                        if inst.pools.iter().any(|p| {
                            let r = warped_radius(m.seed, "lake.warp.th", wx, wz, p.radius, 0.28);
                            (wx - p.cx).hypot(wz - p.cz) <= r
                        }) {
                            mm_put_rgb(rgba, idx, [64, 188, 230]);
                        }
                    }
                    LakeKind14::Meteorite => {
                        let r_out =
                            warped_radius(m.seed, "lake.warp.me.out", wx, wz, inst.radius, 0.10);
                        let r_in =
                            warped_radius(m.seed, "lake.warp.me.in", wx, wz, inst.inner_r, 0.14);
                        if d <= r_in {
                            mm_put_rgb(rgba, idx, [96, 132, 76]);
                        } else if d < r_out {
                            mm_put_rgb(rgba, idx, [40, 170, 235]);
                        } else if d <= r_out + 12.0 {
                            mm_blend_rgb(rgba, idx, [118, 152, 86], 0.55);
                        }
                    }
                    LakeKind14::Cenote => {
                        let r_eff = warped_radius(m.seed, "cenote.edge", wx, wz, inst.radius, 0.26);
                        if d <= r_eff {
                            mm_put_rgb(rgba, idx, [18, 62, 138]);
                        } else if d <= r_eff + 2.5 {
                            mm_put_rgb(rgba, idx, [128, 128, 132]);
                        }
                    }
                    LakeKind14::Subglacial => {
                        let r_eff =
                            warped_radius(m.seed, "lake.warp.sg", wx, wz, inst.radius, 0.18);
                        if (d - r_eff).abs() <= 2.2 {
                            let ang = (wz - inst.cz).atan2(wx - inst.cx);
                            if (ang * 8.0).sin() > 0.0 {
                                mm_put_rgb(rgba, idx, [186, 238, 255]);
                            }
                        } else if d < r_eff - 1.5 {
                            mm_blend_rgb(rgba, idx, [160, 224, 250], 0.30);
                        }
                    }
                    _ => {}
                }
            }
        }
    }
}

fn mm_overlay_water_columns(
    g: &Generator,
    origin_x: i32,
    origin_z: i32,
    dim: usize,
    step: i32,
    rgba: &mut [u8],
) {
    let half = step / 2;
    for gz in 0..dim {
        let wz = origin_z + gz as i32 * step + half;
        for gx in 0..dim {
            let wx = origin_x + gx as i32 * step + half;
            let col = g.water_column(f64::from(wx), f64::from(wz));
            let idx = gz * dim + gx;
            if col.level != WaterColumn::NONE {
                let c = match col.kind {
                    SurfaceKind::Lake | SurfaceKind::InlandSea => Some([42, 168, 220]),
                    SurfaceKind::River => Some([82, 224, 255]),
                    _ => None,
                };
                if let Some(c) = c {
                    mm_put_rgb(rgba, idx, c);
                    continue;
                }
            }
            if col.kind == SurfaceKind::DryBasin {
                mm_put_rgb(rgba, idx, [194, 168, 118]);
            }
        }
    }
}

fn mm_relax_elastic_chain(
    orig: &[(f64, f64)],
    raw_h: &[f64],
    origin_x: i32,
    origin_z: i32,
) -> Vec<(f64, f64)> {
    let m = orig.len();
    let mut pts = orig.to_vec();
    if m < 3 {
        return pts;
    }
    for _ in 0..6 {
        for k in 1..m - 1 {
            let (x, z) = pts[k];
            let h1 = 8.0;
            let mut gx = (mm_sample_raw(raw_h, origin_x, origin_z, x + h1, z)
                - mm_sample_raw(raw_h, origin_x, origin_z, x - h1, z))
                / (2.0 * h1);
            let mut gz = (mm_sample_raw(raw_h, origin_x, origin_z, x, z + h1)
                - mm_sample_raw(raw_h, origin_x, origin_z, x, z - h1))
                / (2.0 * h1);
            let h2 = 18.0;
            gx += 0.5
                * (mm_sample_raw(raw_h, origin_x, origin_z, x + h2, z)
                    - mm_sample_raw(raw_h, origin_x, origin_z, x - h2, z))
                / (2.0 * h2);
            gz += 0.5
                * (mm_sample_raw(raw_h, origin_x, origin_z, x, z + h2)
                    - mm_sample_raw(raw_h, origin_x, origin_z, x, z - h2))
                / (2.0 * h2);
            let gn = (gx * gx + gz * gz).sqrt();
            let mag = gn.min(0.8) * 4.5;
            let down = (-gx / (gn + 0.15) * mag, -gz / (gn + 0.15) * mag);
            let sx = 0.5 * (pts[k - 1].0 + pts[k + 1].0) - x;
            let sz = 0.5 * (pts[k - 1].1 + pts[k + 1].1) - z;
            let spring = (sx * 0.42, sz * 0.42);
            let taper = (k.min(m - 1 - k) as f64 / 4.0).clamp(0.0, 1.0);
            if taper <= 0.0 {
                continue;
            }
            let max_shift = 48.0 * taper;
            let (oxp, ozp) = orig[k];
            let mut cand = (
                x + (down.0 + spring.0) * taper,
                z + (down.1 + spring.1) * taper,
            );
            let (ddx, ddz) = (cand.0 - oxp, cand.1 - ozp);
            let dist = (ddx * ddx + ddz * ddz).sqrt();
            if dist > max_shift {
                cand = (oxp + ddx / dist * max_shift, ozp + ddz / dist * max_shift);
            }
            let cur_h = mm_sample_raw(raw_h, origin_x, origin_z, x, z);
            if mm_sample_raw(raw_h, origin_x, origin_z, cand.0, cand.1) <= cur_h + 1.2 {
                pts[k] = cand;
            } else {
                let mut c2 = (x + spring.0 * 0.3 * taper, z + spring.1 * 0.3 * taper);
                let (ddx, ddz) = (c2.0 - oxp, c2.1 - ozp);
                let dist = (ddx * ddx + ddz * ddz).sqrt();
                if dist > max_shift {
                    c2 = (oxp + ddx / dist * max_shift, ozp + ddz / dist * max_shift);
                }
                pts[k] = c2;
            }
        }
    }
    pts
}

fn mm_astar_route_raw(
    raw_h: &[f64],
    origin_x: i32,
    origin_z: i32,
    orig: &[(f64, f64)],
    meander_seed: u64,
) -> Option<Vec<(f64, f64)>> {
    const CORRIDOR: f64 = 160.0;
    const MAX_EXPANSIONS: usize = 12_000;
    if orig.len() < 2 {
        return None;
    }
    let h_at = |gx: i32, gz: i32| -> f64 {
        mm_sample_raw(
            raw_h,
            origin_x,
            origin_z,
            gx as f64 * 8.0 + 4.0,
            gz as f64 * 8.0 + 4.0,
        )
    };
    let start = (
        (orig[0].0 / 8.0).floor() as i32,
        (orig[0].1 / 8.0).floor() as i32,
    );
    let goal = (
        (orig[orig.len() - 1].0 / 8.0).floor() as i32,
        (orig[orig.len() - 1].1 / 8.0).floor() as i32,
    );
    let h_start = h_at(start.0, start.1);
    let goal_h = h_at(goal.0, goal.1);
    let goal_high = goal_h > SEA_LEVEL as f64 + 4.0;
    let sea = SEA_LEVEL as f64;
    let mut open: BinaryHeap<AStarNode> = BinaryHeap::new();
    let mut g_score: HashMap<(i32, i32), f64> = HashMap::new();
    let mut came_from: HashMap<(i32, i32), (i32, i32)> = HashMap::new();
    g_score.insert(start, 0.0);
    open.push(AStarNode {
        f: 0.5 * ((start.0 - goal.0) as f64).hypot((start.1 - goal.1) as f64),
        g: 0.0,
        gx: start.0,
        gz: start.1,
    });
    let mut expansions = 0usize;
    let mut reached = false;
    while let Some(cur) = open.pop() {
        if cur.g
            > g_score
                .get(&(cur.gx, cur.gz))
                .copied()
                .unwrap_or(f64::INFINITY)
                + 1e-9
        {
            continue;
        }
        if (cur.gx, cur.gz) == goal {
            reached = true;
            break;
        }
        expansions += 1;
        if expansions > MAX_EXPANSIONS {
            break;
        }
        let hu = h_at(cur.gx, cur.gz);
        for (dx, dz) in ASTAR_DIRS8 {
            let vx = cur.gx + dx;
            let vz = cur.gz + dz;
            let vcx = vx as f64 * 8.0 + 4.0;
            let vcz = vz as f64 * 8.0 + 4.0;
            let dist_orig = dist_to_polyline_pts(vcx, vcz, orig);
            if dist_orig > CORRIDOR {
                continue;
            }
            let hv = h_at(vx, vz);
            let is_goal = (vx, vz) == goal;
            if hv < sea && !is_goal && goal_high {
                continue;
            }
            let step_len = if dx != 0 && dz != 0 {
                2.0_f64.sqrt()
            } else {
                1.0_f64
            };
            let climb = (hv - hu).max(0.0) * 18.0;
            let over = (hv - h_start).max(0.0);
            let over_cost = 12.0 * over + 0.8 * over * over.min(30.0);
            let elev_cost = 0.55 * (hv - sea).max(0.0);
            let guide_cost = 0.005 * dist_orig;
            let mut meander = 0.0;
            if (hv - hu).abs() < 1.0 {
                meander = 0.25
                    * (fbm2_unit(meander_seed, vcx / 48.0, vcz / 48.0, 1.0, 2, 0.5)
                        .clamp(-1.0, 1.0)
                        + 1.0);
            }
            let cost = climb
                + over_cost
                + elev_cost
                + guide_cost
                + meander
                + 0.01 * step_len
                + if hv < sea && !is_goal { 0.05 } else { 0.0 };
            let ng = cur.g + cost;
            let key = (vx, vz);
            if ng < g_score.get(&key).copied().unwrap_or(f64::INFINITY) - 1e-9 {
                g_score.insert(key, ng);
                came_from.insert(key, (cur.gx, cur.gz));
                let h = 0.5 * ((vx - goal.0) as f64).hypot((vz - goal.1) as f64);
                open.push(AStarNode {
                    f: ng + h,
                    g: ng,
                    gx: vx,
                    gz: vz,
                });
            }
        }
    }
    if !reached {
        return None;
    }
    let mut cells = Vec::new();
    let mut cur = goal;
    cells.push(cur);
    while cur != start {
        let Some(&prev) = came_from.get(&cur) else {
            return None;
        };
        cur = prev;
        cells.push(cur);
    }
    cells.reverse();
    let mut pts: Vec<(f64, f64)> = cells
        .into_iter()
        .map(|(gx, gz)| (gx as f64 * 8.0 + 4.0, gz as f64 * 8.0 + 4.0))
        .collect();
    if let Some(first) = pts.first_mut() {
        *first = orig[0];
    }
    if let Some(last) = pts.last_mut() {
        *last = orig[orig.len() - 1];
    }
    for _ in 0..3 {
        let old = pts.clone();
        for k in 1..pts.len().saturating_sub(1) {
            let cand = (
                old[k].0 * 0.65 + 0.35 * 0.5 * (old[k - 1].0 + old[k + 1].0),
                old[k].1 * 0.65 + 0.35 * 0.5 * (old[k - 1].1 + old[k + 1].1),
            );
            let cur_h = mm_sample_raw(raw_h, origin_x, origin_z, old[k].0, old[k].1);
            if mm_sample_raw(raw_h, origin_x, origin_z, cand.0, cand.1) <= cur_h + 1.5 {
                pts[k] = cand;
            } else {
                pts[k] = old[k];
            }
        }
    }
    Some(pts)
}

fn mm_draw_chain(
    rgba: &mut [u8],
    raw_h: &[f64],
    origin_x: i32,
    origin_z: i32,
    dim: usize,
    step: i32,
    pts: &[(f64, f64)],
) {
    let color = [82, 224, 255];
    for w in pts.windows(2) {
        let (ax, az) = w[0];
        let (bx, bz) = w[1];
        let dx = bx - ax;
        let dz = bz - az;
        let len = (dx * dx + dz * dz).sqrt();
        let steps = ((len / 4.0).ceil() as usize).max(1);
        for s in 0..=steps {
            let t = s as f64 / steps as f64;
            let x = ax + dx * t;
            let z = az + dz * t;
            let gx = ((x - f64::from(origin_x)) / f64::from(step)).floor() as i32;
            let gz = ((z - f64::from(origin_z)) / f64::from(step)).floor() as i32;
            if gx < 0 || gz < 0 || gx >= dim as i32 || gz >= dim as i32 {
                continue;
            }
            let idx = gz as usize * dim + gx as usize;
            if raw_h[idx] < 63.0 {
                continue;
            }
            mm_put_rgb(rgba, idx, color);
        }
    }
}

fn build_minimap_live(
    st: &mut State,
    seed: i64,
    sci: bool,
    ver: Ver,
    breach: bool,
    snap_x: i32,
    snap_z: i32,
) -> Result<Vec<u8>, String> {
    let sci_u = u8::from(sci);
    get_entry(st, seed, sci_u, ver)?;
    let is_pf = ver == Ver::PFlood;
    let dim = if is_pf { PF_G } else { MM_G };
    let step_i = if is_pf { PF_STEP } else { MM_STEP as i32 };
    let step = f64::from(step_i);
    let origin_x = snap_x - MM_SPAN / 2;
    let origin_z = snap_z - MM_SPAN / 2;
    let mut raw_h = vec![63.0_f64; dim * dim];
    let mut pf_macro: Option<Arc<PFloodMacro>> = None;

    if is_pf {
        let key = (seed as u64, sci, breach, snap_x, snap_z);
        if !st.pflood_macros.contains_key(&key) {
            let built = {
                let entry = st.entries.get(&(seed, sci_u, ver)).expect("entry");
                Arc::new(PFloodMacro::build(&entry.generator, snap_x, snap_z, breach))
            };
            if st.pflood_macros.len() >= 3 {
                if let Some(old) = st.pflood_macros.keys().next().copied() {
                    st.pflood_macros.remove(&old);
                }
            }
            st.pflood_macros.insert(key, built);
        }
        let m = Arc::clone(st.pflood_macros.get(&key).expect("pflood macro"));
        raw_h.clone_from(&m.work_h);
        pf_macro = Some(m);
    } else {
        let entry = st.entries.get(&(seed, sci_u, ver)).expect("entry");
        let half = step_i / 2;
        for gz in 0..dim {
            let wz = origin_z + gz as i32 * step_i + half;
            for gx in 0..dim {
                let wx = origin_x + gx as i32 * step_i + half;
                raw_h[gz * dim + gx] = entry
                    .generator
                    .dry_surface_at(f64::from(wx), f64::from(wz))
                    .ok()
                    .flatten()
                    .unwrap_or(63.0);
            }
        }
    }

    let mut rgba = vec![0_u8; dim * dim * 4];
    mm_draw_relief(&raw_h, dim, step, &mut rgba);
    match ver {
        Ver::PFlood => {
            if let Some(m) = &pf_macro {
                mm_overlay_pflood(m, &mut rgba);
            }
        }
        Ver::W | Ver::W2 => {
            let entry = st.entries.get(&(seed, sci_u, ver)).expect("entry");
            mm_overlay_water_columns(&entry.generator, origin_x, origin_z, dim, step_i, &mut rgba);
        }
        Ver::Dry => {}
        Ver::Elastic | Ver::Astar2d => {
            let entry = st.entries.get(&(seed, sci_u, ver)).expect("entry");
            let chains = collect_raw_chains(&entry.generator, origin_x, origin_z, MM_SPAN as usize);
            let meander_seed = subseed(seed as u64, "water.river.astar");
            for ch in &chains {
                if ch.orig.len() < 2 {
                    continue;
                }
                let pts = if ver == Ver::Elastic {
                    mm_relax_elastic_chain(&ch.orig, &raw_h, origin_x, origin_z)
                } else {
                    mm_astar_route_raw(&raw_h, origin_x, origin_z, &ch.orig, meander_seed)
                        .unwrap_or_else(|| ch.orig.clone())
                };
                mm_draw_chain(&mut rgba, &raw_h, origin_x, origin_z, dim, step_i, &pts);
            }
        }
    }

    let mut out = Vec::with_capacity(24 + rgba.len());
    out.extend_from_slice(b"L2D1");
    out.extend_from_slice(&origin_x.to_le_bytes());
    out.extend_from_slice(&origin_z.to_le_bytes());
    out.extend_from_slice(&MM_SPAN.to_le_bytes());
    out.extend_from_slice(&(dim as u32).to_le_bytes());
    out.extend_from_slice(&(dim as u32).to_le_bytes());
    out.extend_from_slice(&rgba);
    Ok(out)
}

fn handle_minimap_live(query: &str) -> Vec<u8> {
    let q = parse_query(query);
    let ver_str = q.get("ver").map(String::as_str).unwrap_or("w");
    let Some(ver) = Ver::parse(ver_str) else {
        return http_response("400 Bad Request", "text/plain; charset=utf-8", b"bad ver");
    };
    let x = q.get("x").and_then(|v| v.parse::<i32>().ok()).unwrap_or(0);
    let z = q.get("z").and_then(|v| v.parse::<i32>().ok()).unwrap_or(0);
    let seed = q
        .get("seed")
        .and_then(|v| v.parse::<i64>().ok())
        .unwrap_or(42);
    let sci = q.get("mode").is_some_and(|m| m == "scientific");
    let breach = q
        .get("breach")
        .map(|v| v == "1" || v == "true")
        .unwrap_or(true);
    let snap_x = x.div_euclid(1024) * 1024;
    let snap_z = z.div_euclid(1024) * 1024;
    let key = (seed, sci, ver, breach, snap_x, snap_z);
    let mut st = match state().lock() {
        Ok(g) => g,
        Err(e) => {
            return http_response(
                "500 Internal Server Error",
                "text/plain; charset=utf-8",
                format!("state lock: {e}").as_bytes(),
            );
        }
    };
    if let Some(body) = st.minimap_cache.get(&key) {
        let body = body.clone();
        return http_response("200 OK", "application/octet-stream", &body);
    }
    match build_minimap_live(&mut st, seed, sci, ver, breach, snap_x, snap_z) {
        Ok(body) => {
            if st.minimap_cache.len() >= 12 {
                if let Some(old) = st.minimap_cache.keys().next().copied() {
                    st.minimap_cache.remove(&old);
                }
            }
            st.minimap_cache.insert(key, body.clone());
            http_response("200 OK", "application/octet-stream", &body)
        }
        Err(e) => {
            eprintln!("[sandbox3d] minimap_live error: {e}");
            http_response(
                "500 Internal Server Error",
                "text/plain; charset=utf-8",
                e.as_bytes(),
            )
        }
    }
}

fn handle_conn(mut stream: TcpStream) {
    let mut buf = [0_u8; 16384];
    let mut total = 0_usize;
    let mut head_end = None;
    while total < buf.len() {
        match stream.read(&mut buf[total..]) {
            Ok(0) => break,
            Ok(n) => {
                total += n;
                if let Some(pos) = buf[..total].windows(4).position(|w| w == b"\r\n\r\n") {
                    head_end = Some(pos + 4);
                    break;
                }
            }
            Err(_) => return,
        }
    }
    let Some(head_end) = head_end else { return };
    let head = String::from_utf8_lossy(&buf[..head_end]).into_owned();
    let mut lines = head.split("\r\n");
    let Some(request_line) = lines.next() else {
        return;
    };
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let target = parts.next().unwrap_or("/");
    if method != "GET" {
        let _ = stream.write_all(&http_response(
            "405 Method Not Allowed",
            "text/plain; charset=utf-8",
            b"GET only",
        ));
        return;
    }
    let (path, query) = match target.split_once('?') {
        Some((p, q)) => (p, q),
        None => (target, ""),
    };
    let response = match path {
        "/" | "/index.html" => http_response("200 OK", "text/html; charset=utf-8", HTML.as_bytes()),
        "/api/chunk" => handle_chunk(query),
        "/api/lakes" => handle_lakes(query),
        "/api/minimap" => handle_minimap(),
        "/api/minimap_live" => handle_minimap_live(query),
        _ => http_response("404 Not Found", "text/plain; charset=utf-8", b"not found"),
    };
    let _ = stream.write_all(&response);
    let _ = stream.flush();
}

fn main() {
    let mut port = DEFAULT_PORT;
    let mut no_open = false;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--port" => {
                if let Some(v) = args.next() {
                    if let Ok(p) = v.parse::<u16>() {
                        port = p;
                    }
                }
            }
            "--no-open" => no_open = true,
            other => eprintln!("[sandbox3d] неизвестный аргумент: {other}"),
        }
    }
    let listener = match TcpListener::bind(("127.0.0.1", port)) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("[sandbox3d] не удалось занять порт {port}: {e}");
            std::process::exit(1);
        }
    };
    let url = format!("http://127.0.0.1:{port}");
    println!("[sandbox3d] 3D воксельная песочница Litospherity");
    println!("[sandbox3d] открой в браузере: {url}");
    println!("[sandbox3d] примеры:");
    println!("  {url}/api/chunk?x=58&z=-131&size=128&seed=42&mode=gameplay&ver=w&noise3d=1");
    println!("  {url}/api/chunk?x=2394&z=-1386&size=128&ver=w2&noise3d=1&highlight=1");
    if !no_open {
        let _ = std::process::Command::new("cmd")
            .args(["/c", "start", "", &url])
            .spawn();
    }
    for stream in listener.incoming() {
        if let Ok(stream) = stream {
            std::thread::spawn(move || handle_conn(stream));
        }
    }
}

// ---------------------------------------------------------------------------
// Встроенный WebGL2-клиент (без внешних CDN)
// ---------------------------------------------------------------------------

const HTML: &str = include_str!("sandbox3d_ui.html");
