//! Изолированный прототип двухслойных рек «A -> B по существующему шумному рельефу».
//!
//! Слой 1 (макро): только опорные пары A -> B (исток/узел -> слияние/устье/следующий
//! узел) из сети стока `litho-core` (v1-dev-w, только чтение ядра).
//! Слой 2 (живой рельеф): поверх полного сухого шумного рельефа (`dry_surface_at`,
//! без вырезания русел) в узком коридоре вокруг отрезка A -> B ищется путь A* по
//! минимуму высоты со штрафом за подъём; зеркало воды монотонно не растёт от A к B;
//! бугры выше истока протачиваются коротким порогом; котловины превращаются в
//! озёра до уровня перелива; проверка берегов считает протечки и заливает низкие
//! соседние клетки (без «аквариумов»).
//!
//! Запуск:
//!   cargo run --release -p litho-sandbox --example ab_prototype -- \
//!       mountains 3300 -8200 C:/.../_tmp_ab_sandbox
//!   cargo run --release -p litho-sandbox --example ab_prototype -- \
//!       spawn 0 0 C:/.../_tmp_ab_sandbox
//!
//! Ядро не изменяется; все файлы пишутся только в каталог вывода.

use litho_core::channel::{max_query_radius_l, ReachKind};
use litho_core::hydrology::SurfaceKind;
use litho_core::params::WaterUpdateParams;
use litho_core::plates::plates_near;
use litho_core::water_profile::{FlowClass, ValleyClass};
use litho_core::{GenVersion, Generator, Mode, WaterColumn};
#[cfg(feature = "vanilla-noise")]
#[path = "../src/vanilla_noise.rs"]
mod vanilla_noise;

use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::fs;
use std::path::Path;
use std::time::Instant;

const GRID: usize = 512;
const CELL_BLOCKS: f64 = 2.0;
const HALF: f64 = 512.0;
const MAP_BLOCKS: f64 = 1024.0;
const CORRIDOR_HALF_BLOCKS: f64 = 180.0;
const SEA_LEVEL: f64 = 63.0;
const BANK_MARGIN: f64 = 0.5;
const MAX_BANK_SEAL: f64 = 2.0;
const UP_PENALTY: f64 = 20.0;
const OVER_SOURCE_PENALTY: f64 = 10.0;
const OVER_SOURCE_QUAD: f64 = 0.9;
const RIDGE_PENALTY: f64 = 10.0;
const MEANDER_WEIGHT: f64 = 6.5;
const MIN_STEP_COST: f64 = 0.30;

const SEED: i64 = 42;

// ---------------------------------------------------------------------------
// Минимальный PNG-писатель (RGB8, stored DEFLATE) — как в src/png.rs.
// ---------------------------------------------------------------------------

struct RgbImage {
    width: usize,
    height: usize,
    data: Vec<u8>,
}

impl RgbImage {
    fn new(width: usize, height: usize) -> Self {
        Self {
            width,
            height,
            data: vec![0; width * height * 3],
        }
    }

    fn set(&mut self, x: usize, y: usize, rgb: [u8; 3]) {
        let off = (y * self.width + x) * 3;
        self.data[off] = rgb[0];
        self.data[off + 1] = rgb[1];
        self.data[off + 2] = rgb[2];
    }
}

fn crc32(bytes: &[u8]) -> u32 {
    let mut table = [0_u32; 256];
    for (i, entry) in table.iter_mut().enumerate() {
        let mut c = i as u32;
        for _ in 0..8 {
            c = if c & 1 != 0 { 0xEDB8_8320 ^ (c >> 1) } else { c >> 1 };
        }
        *entry = c;
    }
    let mut crc = 0xFFFF_FFFF_u32;
    for byte in bytes {
        let idx = ((crc ^ u32::from(*byte)) & 0xFF) as usize;
        crc = table[idx] ^ (crc >> 8);
    }
    crc ^ 0xFFFF_FFFF
}

fn adler32(bytes: &[u8]) -> u32 {
    let mut a = 1_u32;
    let mut b = 0_u32;
    for byte in bytes {
        a = (a + u32::from(*byte)) % 65521;
        b = (b + a) % 65521;
    }
    (b << 16) | a
}

fn png_chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(kind);
    out.extend_from_slice(data);
    let mut crc_input = Vec::with_capacity(4 + data.len());
    crc_input.extend_from_slice(kind);
    crc_input.extend_from_slice(data);
    out.extend_from_slice(&crc32(&crc_input).to_be_bytes());
}

fn zlib_stored(raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(raw.len() + raw.len() / 65535 * 5 + 6);
    out.extend_from_slice(&[0x78, 0x01]);
    let mut offset = 0;
    while offset < raw.len() {
        let end = (offset + 65535).min(raw.len());
        let block = &raw[offset..end];
        out.push(u8::from(end == raw.len()));
        let len = block.len() as u16;
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(&(!len).to_le_bytes());
        out.extend_from_slice(block);
        offset = end;
    }
    out.extend_from_slice(&adler32(raw).to_be_bytes());
    out
}

fn write_png(path: &Path, image: &RgbImage) -> Result<(), String> {
    let mut raw = Vec::with_capacity((image.width * 3 + 1) * image.height);
    for y in 0..image.height {
        raw.push(0);
        let start = y * image.width * 3;
        raw.extend_from_slice(&image.data[start..start + image.width * 3]);
    }
    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&(image.width as u32).to_be_bytes());
    ihdr.extend_from_slice(&(image.height as u32).to_be_bytes());
    ihdr.extend_from_slice(&[8, 2, 0, 0, 0]);
    let mut out = Vec::with_capacity(raw.len() + 128);
    out.extend_from_slice(&[0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1A, b'\n']);
    png_chunk(&mut out, b"IHDR", &ihdr);
    png_chunk(&mut out, b"IDAT", &zlib_stored(&raw));
    png_chunk(&mut out, b"IEND", &[]);
    fs::write(path, out).map_err(|e| format!("запись {}: {e}", path.display()))
}

// ---------------------------------------------------------------------------
// Слой 1: опорные пары A -> B из сети стока ядра.
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct ReachAB {
    a: (f64, f64),
    b: (f64, f64),
    len: f64,
    discharge: f64,
    guide_pts: Vec<(f64, f64)>,
}

/// Отсечение отрезка прямоугольником (Liang–Barsky).
fn clip_segment(
    ax: f64,
    az: f64,
    bx: f64,
    bz: f64,
    xmin: f64,
    xmax: f64,
    zmin: f64,
    zmax: f64,
) -> Option<(f64, f64, f64, f64)> {
    let dx = bx - ax;
    let dz = bz - az;
    let mut t0 = 0.0_f64;
    let mut t1 = 1.0_f64;
    for (p, q) in [
        (-dx, ax - xmin),
        (dx, xmax - ax),
        (-dz, az - zmin),
        (dz, zmax - az),
    ] {
        if p.abs() < 1e-12 {
            if q < 0.0 {
                return None;
            }
        } else {
            let r = q / p;
            if p < 0.0 {
                if r > t1 {
                    return None;
                }
                if r > t0 {
                    t0 = r;
                }
            } else {
                if r < t0 {
                    return None;
                }
                if r < t1 {
                    t1 = r;
                }
            }
        }
    }
    Some((ax + dx * t0, az + dz * t0, ax + dx * t1, az + dz * t1))
}

fn extract_reaches(g: &Generator, cx: f64, cz: f64) -> Result<(Vec<ReachAB>, usize), String> {
    let l = g.params().block.l_blocks;
    let shift = g.spawn_shift();
    let xmin = cx - HALF;
    let xmax = cx + HALF;
    let zmin = cz - HALF;
    let zmax = cz + HALF;
    let center_l = g.macro_point(cx, cz);
    let radius = (MAP_BLOCKS * std::f64::consts::SQRT_2 * 0.5) / l
        + 2.0 * max_query_radius_l(g.params())
        + 8.0;
    let plates = plates_near(center_l, radius, g.seed(), g.params());
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut failed_plates = 0usize;
    for plate in &plates {
        let net = match g.drainage_network(plate) {
            Ok(n) => n,
            Err(e) => {
                failed_plates += 1;
                eprintln!("  plate {}: {e}", plate.id);
                continue;
            }
        };
        let channels = net.channels();
        for ri in 0..channels.reaches().len() {
            let reach = &channels.reaches()[ri];
            if reach.kind != litho_core::channel::ReachKind::Channel {
                continue;
            }
            let segs = channels.reach_segments(ri);
            if segs.is_empty() {
                continue;
            }
            let to_world = |p: litho_core::Vec2| ((p.x - shift.x) * l, (p.z - shift.z) * l);
            let (ax, az) = to_world(segs[0].a.point);
            let (bx, bz) = to_world(segs[segs.len() - 1].b.point);
            let mut crosses = false;
            let mut first_entry: Option<(f64, f64)> = None;
            let mut last_exit: Option<(f64, f64)> = None;
            let mut guide_pts: Vec<(f64, f64)> = Vec::new();
            for seg in segs {
                let (sax, saz) = to_world(seg.a.point);
                let (sbx, sbz) = to_world(seg.b.point);
                if let Some((cx0, cz0, cx1, cz1)) =
                    clip_segment(sax, saz, sbx, sbz, xmin, xmax, zmin, zmax)
                {
                    crosses = true;
                    if first_entry.is_none() {
                        first_entry = Some((cx0, cz0));
                        guide_pts.push((cx0, cz0));
                    }
                    guide_pts.push((cx1, cz1));
                    last_exit = Some((cx1, cz1));
                }
            }
            if !crosses {
                continue;
            }
            let (ca, cb) = if let Some((x0, z0, x1, z1)) =
                clip_segment(ax, az, bx, bz, xmin, xmax, zmin, zmax)
            {
                ((x0, z0), (x1, z1))
            } else if let (Some(e), Some(x)) = (first_entry, last_exit) {
                (e, x)
            } else {
                continue;
            };
            let len = ((cb.0 - ca.0).powi(2) + (cb.1 - ca.1).powi(2)).sqrt();
            if len < 12.0 {
                continue;
            }
            let key = (
                (ca.0 * 2.0).round() as i64,
                (ca.1 * 2.0).round() as i64,
                (cb.0 * 2.0).round() as i64,
                (cb.1 * 2.0).round() as i64,
            );
            if !seen.insert(key) {
                continue;
            }
            if guide_pts.len() < 2 {
                guide_pts = vec![ca, cb];
            }
            out.push(ReachAB {
                a: ca,
                b: cb,
                len,
                discharge: segs[0].a.discharge_mm_l2,
                guide_pts,
            });
        }
    }
    out.sort_by(|p, q| {
        p.a.0
            .total_cmp(&q.a.0)
            .then(p.a.1.total_cmp(&q.a.1))
            .then(p.b.0.total_cmp(&q.b.0))
    });
    Ok((out, failed_plates))
}

// ---------------------------------------------------------------------------
// Сетка рельефа и старые реки.
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Default)]
struct OldWater {
    overlay: bool,
    fresh: bool,
    level: i32,
    bed: i32,
    surface: i32,
    kind: SurfaceKind,
    flow: FlowClass,
}

impl OldWater {
    fn from_column(col: WaterColumn) -> Self {
        Self {
            overlay: col.has_water() || col.has_sea_river(),
            fresh: col.has_water(),
            level: col.level,
            bed: col.bed,
            surface: col.surface,
            kind: col.kind,
            flow: col.flow,
        }
    }
}

fn sample_grid(
    g: &Generator,
    cx: f64,
    cz: f64,
) -> (Vec<f64>, Vec<OldWater>, f64, f64) {
    let n = GRID * GRID;
    let mut heights = vec![SEA_LEVEL; n];
    let mut old = vec![OldWater::default(); n];
    let threads = std::thread::available_parallelism()
        .map(|v| v.get())
        .unwrap_or(4)
        .min(8);
    let rows_per = GRID.div_ceil(threads);
    let t_height = Instant::now();
    // Снимаем реальный рельеф поверхности с 3D-шумом игры, если включён feature vanilla-noise.
    #[cfg(feature = "vanilla-noise")]
    {
        let vt = vanilla_noise::VanillaTerrain::new(SEED)
            .expect("vanilla_noise::VanillaTerrain::new");
        let x0 = (cx - HALF) as i32;
        let z0 = (cz - HALF) as i32;
        let ys = vt.surface_rect_dry(g, x0, z0, GRID, GRID, CELL_BLOCKS as i32);
        for (slot, y) in heights.iter_mut().zip(ys.into_iter()) {
            *slot = f64::from(y);
        }
    }
    #[cfg(not(feature = "vanilla-noise"))]
    {
        std::thread::scope(|scope| {
            for (chunk_idx, chunk) in heights.chunks_mut(rows_per * GRID).enumerate() {
                let row_start = chunk_idx * rows_per;
                scope.spawn(move || {
                    for (r, row) in chunk.chunks_mut(GRID).enumerate() {
                        let py = row_start + r;
                        let z = cz - HALF + (py as f64 + 0.5) * CELL_BLOCKS;
                        for (px, slot) in row.iter_mut().enumerate() {
                            let x = cx - HALF + (px as f64 + 0.5) * CELL_BLOCKS;
                            *slot = g.dry_surface_at(x, z).ok().flatten().unwrap_or(SEA_LEVEL);
                        }
                    }
                });
            }
        });
    }
    let height_ms = t_height.elapsed().as_secs_f64() * 1000.0;
    let t_old = Instant::now();
    std::thread::scope(|scope| {
        for (chunk_idx, chunk) in old.chunks_mut(rows_per * GRID).enumerate() {
            let row_start = chunk_idx * rows_per;
            scope.spawn(move || {
                for (r, row) in chunk.chunks_mut(GRID).enumerate() {
                    let py = row_start + r;
                    let z = cz - HALF + (py as f64 + 0.5) * CELL_BLOCKS;
                    for (px, slot) in row.iter_mut().enumerate() {
                        let x = cx - HALF + (px as f64 + 0.5) * CELL_BLOCKS;
                        *slot = OldWater::from_column(g.water_column(x, z));
                    }
                }
            });
        }
    });
    let old_ms = t_old.elapsed().as_secs_f64() * 1000.0;
    (heights, old, height_ms, old_ms)
}

// ---------------------------------------------------------------------------
// Слой 2: A* по коридору вокруг A -> B.
// ---------------------------------------------------------------------------

struct PathResult {
    cells: Vec<u32>,
    time_ms: f64,
}

fn dist2_point_polyline(px: f64, pz: f64, pts: &[(f64, f64)]) -> f64 {
    if pts.len() < 2 {
        return f64::INFINITY;
    }
    let mut best = f64::INFINITY;
    for w in pts.windows(2) {
        let d2 = dist2_point_segment(px, pz, w[0].0, w[0].1, w[1].0, w[1].1);
        if d2 < best {
            best = d2;
        }
    }
    best
}

fn dist2_point_segment(px: f64, pz: f64, ax: f64, az: f64, bx: f64, bz: f64) -> f64 {
    let dx = bx - ax;
    let dz = bz - az;
    let len2 = dx * dx + dz * dz;
    let t = if len2 <= 1e-18 {
        0.0
    } else {
        (((px - ax) * dx + (pz - az) * dz) / len2).clamp(0.0, 1.0)
    };
    let qx = ax + dx * t;
    let qz = az + dz * t;
    (px - qx) * (px - qx) + (pz - qz) * (pz - qz)
}

fn hash2(ix: i64, iz: i64) -> f64 {
    let mut h = (ix.wrapping_mul(374_761_393)) ^ (iz.wrapping_mul(668_265_263)) ^ (SEED.wrapping_mul(1_442_695_041));
    h = (h ^ (h >> 13)).wrapping_mul(1_274_126_177);
    h ^= h >> 16;
    ((h as u64) & 0x00FF_FFFF) as f64 / 16_777_215.0
}

fn value_noise_2d(x: f64, z: f64, scale: f64) -> f64 {
    let fx = x / scale;
    let fz = z / scale;
    let ix = fx.floor() as i64;
    let iz = fz.floor() as i64;
    let tx = fx - ix as f64;
    let tz = fz - iz as f64;
    let ux = tx * tx * (3.0 - 2.0 * tx);
    let uz = tz * tz * (3.0 - 2.0 * tz);
    let v00 = hash2(ix, iz);
    let v10 = hash2(ix + 1, iz);
    let v01 = hash2(ix, iz + 1);
    let v11 = hash2(ix + 1, iz + 1);
    let a = v00 + (v10 - v00) * ux;
    let b = v01 + (v11 - v01) * ux;
    a + (b - a) * uz
}

fn meander_field(x: f64, z: f64) -> f64 {
    0.72 * value_noise_2d(x, z, 190.0) + 0.28 * value_noise_2d(x + 317.0, z - 193.0, 92.0)
}

/// Сглаженный локальный рельеф (box blur радиусом `radius` клеток) для выделения реальных низин и бугров.
fn compute_smooth_heights(heights: &[f64], radius: usize) -> Vec<f64> {
    let n = GRID * GRID;
    let mut tmp = vec![0.0_f64; n];
    let mut out = vec![0.0_f64; n];
    let r = radius as i32;
    for iy in 0..GRID {
        let row = iy * GRID;
        let mut sum = 0.0_f64;
        let mut cnt = 0usize;
        for dx in 0..=radius.min(GRID - 1) {
            sum += heights[row + dx];
            cnt += 1;
        }
        for ix in 0..GRID {
            tmp[row + ix] = sum / cnt as f64;
            let rem = ix as i32 - r;
            if rem >= 0 {
                sum -= heights[row + rem as usize];
                cnt -= 1;
            }
            let add = ix as i32 + r + 1;
            if add < GRID as i32 {
                sum += heights[row + add as usize];
                cnt += 1;
            }
        }
    }
    for ix in 0..GRID {
        let mut sum = 0.0_f64;
        let mut cnt = 0usize;
        for dy in 0..=radius.min(GRID - 1) {
            sum += tmp[dy * GRID + ix];
            cnt += 1;
        }
        for iy in 0..GRID {
            out[iy * GRID + ix] = sum / cnt as f64;
            let rem = iy as i32 - r;
            if rem >= 0 {
                sum -= tmp[rem as usize * GRID + ix];
                cnt -= 1;
            }
            let add = iy as i32 + r + 1;
            if add < GRID as i32 {
                sum += tmp[add as usize * GRID + ix];
                cnt += 1;
            }
        }
    }
    out
}

fn find_path(
    heights: &[f64],
    smooth_heights: &[f64],
    a: (f64, f64),
    b: (f64, f64),
    guide_pts: &[(f64, f64)],
    cx: f64,
    cz: f64,
) -> Result<PathResult, String> {
    let t0 = Instant::now();
    let xmin = cx - HALF;
    let zmin = cz - HALF;
    let cell_of = |x: f64, z: f64| -> (i32, i32) {
        (
            (((x - xmin) / CELL_BLOCKS).floor() as i32).clamp(0, GRID as i32 - 1),
            (((z - zmin) / CELL_BLOCKS).floor() as i32).clamp(0, GRID as i32 - 1),
        )
    };
    let (sx, sy) = cell_of(a.0, a.1);
    let (gx, gy) = cell_of(b.0, b.1);
    let start = (sy as usize) * GRID + sx as usize;
    let goal = (gy as usize) * GRID + gx as usize;
    if start == goal {
        return Ok(PathResult {
            cells: vec![start as u32],
            time_ms: t0.elapsed().as_secs_f64() * 1000.0,
        });
    }

    // Маска коридора вокруг отрезка A -> B.
    let half = CORRIDOR_HALF_BLOCKS;
    let pad = half + 2.0 * CELL_BLOCKS;
    let mut min_gx = a.0.min(b.0);
    let mut max_gx = a.0.max(b.0);
    let mut min_gz = a.1.min(b.1);
    let mut max_gz = a.1.max(b.1);
    for &(px, pz) in guide_pts {
        min_gx = min_gx.min(px);
        max_gx = max_gx.max(px);
        min_gz = min_gz.min(pz);
        max_gz = max_gz.max(pz);
    }
    let (ix0, ix1) = (
        (((min_gx - pad - xmin) / CELL_BLOCKS).floor() as i32).clamp(0, GRID as i32 - 1),
        (((max_gx + pad - xmin) / CELL_BLOCKS).ceil() as i32).clamp(0, GRID as i32 - 1),
    );
    let (iy0, iy1) = (
        (((min_gz - pad - zmin) / CELL_BLOCKS).floor() as i32).clamp(0, GRID as i32 - 1),
        (((max_gz + pad - zmin) / CELL_BLOCKS).ceil() as i32).clamp(0, GRID as i32 - 1),
    );
    let n = GRID * GRID;
    let mut mask = vec![0u8; n];
    let mut guide_dist = vec![0.0_f32; n];
    for iy in iy0..=iy1 {
        let pz = zmin + (iy as f64 + 0.5) * CELL_BLOCKS;
        for ix in ix0..=ix1 {
            let px = xmin + (ix as f64 + 0.5) * CELL_BLOCKS;
            let d2 = dist2_point_polyline(px, pz, guide_pts);
            if d2 <= half * half {
                let idx = (iy as usize) * GRID + ix as usize;
                mask[idx] = 1;
                guide_dist[idx] = d2.sqrt() as f32;
            }
        }
    }
    mask[start] = 1;
    mask[goal] = 1;

    let h_start = heights[start].max(SEA_LEVEL);
    let mut gscore = vec![f64::INFINITY; n];
    let mut came = vec![-2_i32; n];
    let mut closed = vec![0u8; n];
    let mut heap: BinaryHeap<(Reverse<u64>, u32)> = BinaryHeap::new();
    let heuristic = |ix: i32, iy: i32| -> f64 {
        MIN_STEP_COST * (((gx - ix) as f64).powi(2) + ((gy - iy) as f64).powi(2)).sqrt()
    };
    gscore[start] = 0.0;
    came[start] = -1;
    let h0 = heuristic(sx, sy);
    heap.push((Reverse(h0.to_bits()), start as u32));

    const DIRS: [(i32, i32, f64); 8] = [
        (-1, 0, 1.0),
        (1, 0, 1.0),
        (0, -1, 1.0),
        (0, 1, 1.0),
        (-1, -1, std::f64::consts::SQRT_2),
        (1, -1, std::f64::consts::SQRT_2),
        (-1, 1, std::f64::consts::SQRT_2),
        (1, 1, std::f64::consts::SQRT_2),
    ];

    let mut found = false;
    while let Some((_, idx_u32)) = heap.pop() {
        let idx = idx_u32 as usize;
        if closed[idx] != 0 {
            continue;
        }
        closed[idx] = 1;
        if idx == goal {
            found = true;
            break;
        }
        let ix = (idx % GRID) as i32;
        let iy = (idx / GRID) as i32;
        let hu = heights[idx];
        let gu = gscore[idx];
        for &(dx, dy, step) in &DIRS {
            let nx = ix + dx;
            let ny = iy + dy;
            if nx < 0 || ny < 0 || nx >= GRID as i32 || ny >= GRID as i32 {
                continue;
            }
            let nidx = (ny as usize) * GRID + nx as usize;
            if mask[nidx] == 0 || closed[nidx] != 0 {
                continue;
            }
            if dx != 0 && dy != 0 {
                // Не срезать угол через сухую клетку вне коридора.
                let m1 = (iy as usize) * GRID + nx as usize;
                let m2 = (ny as usize) * GRID + ix as usize;
                if mask[m1] == 0 || mask[m2] == 0 {
                    continue;
                }
            }
            let hv = heights[nidx];
            let climb = (hv - hu).max(0.0);
            let over_src = (hv - h_start).max(0.0);
            let rel = hv - smooth_heights[nidx];
            let ridge = rel.max(0.0);
            let valley_discount = (-rel).clamp(0.0, 4.0) * 0.16;
            let wx = xmin + (nx as f64 + 0.5) * CELL_BLOCKS;
            let wz = zmin + (ny as f64 + 0.5) * CELL_BLOCKS;
            let meander = 1.2 * meander_field(wx, wz);
            let g_pull = (f64::from(guide_dist[nidx]) / 18.0).powi(2).min(24.0) * 1.6;
            let base = (1.0 - valley_discount).max(MIN_STEP_COST);
            let cost = step
                * (base
                    + meander
                    + g_pull
                    + UP_PENALTY * climb
                    + RIDGE_PENALTY * ridge
                    + OVER_SOURCE_PENALTY * over_src
                    + OVER_SOURCE_QUAD * over_src * over_src.min(25.0));
            let ng = gu + cost;
            if ng < gscore[nidx] {
                gscore[nidx] = ng;
                came[nidx] = idx as i32;
                let f = ng + heuristic(nx, ny);
                heap.push((Reverse(f.to_bits()), nidx as u32));
            }
        }
    }
    if !found {
        return Err("цель недостижима в коридоре".into());
    }
    let mut cells = Vec::new();
    let mut cur = goal as i32;
    while cur >= 0 {
        cells.push(cur as u32);
        if cur as usize == start {
            break;
        }
        cur = came[cur as usize];
    }
    cells.reverse();
    Ok(PathResult {
        cells,
        time_ms: t0.elapsed().as_secs_f64() * 1000.0,
    })
}

/// Сглаживание оси русла методом Таубина: полностью убирает углы 45°/90° сетки
/// и мелкую дрожь от 3D-шума, но НЕ натягивает плавные речные дуги в прямую линию.
fn smooth_centerline(cells: &[u32], routing_heights: &[f64]) -> Vec<(f64, f64)> {
    let m = cells.len();
    let cell_h: Vec<f64> = cells
        .iter()
        .map(|&ci| routing_heights[ci as usize])
        .collect();
    let mut pts: Vec<(f64, f64)> = cells
        .iter()
        .map(|&ci| {
            let idx = ci as usize;
            ((idx % GRID) as f64 + 0.5, (idx / GRID) as f64 + 0.5)
        })
        .collect();
    if m < 4 {
        return pts;
    }
    let step = |pts: &mut Vec<(f64, f64)>, factor: f64| {
        let prev = pts.clone();
        for k in 1..(m - 1) {
            let avg_x = 0.5 * (prev[k - 1].0 + prev[k + 1].0);
            let avg_y = 0.5 * (prev[k - 1].1 + prev[k + 1].1);
            let nx = prev[k].0 + factor * (avg_x - prev[k].0);
            let ny = prev[k].1 + factor * (avg_y - prev[k].1);
            let gx = (nx.floor() as i32).clamp(0, GRID as i32 - 1) as usize;
            let gy = (ny.floor() as i32).clamp(0, GRID as i32 - 1) as usize;
            if routing_heights[gy * GRID + gx] <= cell_h[k] + 6.5 {
                pts[k].0 = nx;
                pts[k].1 = ny;
            }
        }
    };
    for _ in 0..18 {
        step(&mut pts, 0.45);
        step(&mut pts, -0.47);
    }
    pts
}

// ---------------------------------------------------------------------------
// Атрибуты русла из старой гидрологии (ширина, глубина, долина, течение).
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
struct StationInfo {
    core_blocks: f64,
    half_blocks: f64,
    depth_blocks: f64,
    valley: ValleyClass,
    flow: FlowClass,
    gp: f64,
    plunge_depth: f64,
    braided: bool,
}

fn station_info(g: &Generator, wx: f64, wz: f64, discharge: f64) -> StationInfo {
    let l = g.params().block.l_blocks;
    let ratio = (discharge.max(25.0) / 25.0).max(1.0);
    let mut info = StationInfo {
        core_blocks: (4.0 * ratio.sqrt()).clamp(4.0, 28.0),
        half_blocks: (4.0 * ratio.sqrt()).clamp(4.0, 28.0) * 0.5,
        depth_blocks: (1.5 * ratio.powf(0.4)).clamp(1.5, 5.0),
        valley: ValleyClass::Plain,
        flow: FlowClass::Calm,
        gp: 0.0,
        plunge_depth: 0.0,
        braided: false,
    };
    let Ok(hydro) = g.hydrology_levels_at(wx, wz) else {
        return info;
    };
    let Some(hit) = hydro.channels.nearest else {
        return info;
    };
    if hit.reach_kind == ReachKind::Wadi {
        return info;
    }
    let core_blocks = (hit.core_l * l).max(1.0);
    let braided = hit.valley_class == ValleyClass::Braided;
    let estuary = hydro.estuary.clamp(0.0, 1.0);
    let half_blocks = if braided {
        1.25 * core_blocks
    } else {
        0.5 * core_blocks * (1.0 + estuary)
    };
    info.core_blocks = core_blocks;
    info.half_blocks = half_blocks.max(0.5);
    info.depth_blocks = hit.depth_blocks.clamp(1.0, 5.0);
    info.valley = hit.valley_class;
    info.flow = hit.flow_class;
    info.gp = hit.gp;
    info.plunge_depth = hit.plunge_depth;
    info.braided = braided;
    info
}

fn smoothstep01(t: f64) -> f64 {
    let t = t.clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// Поперечный профиль долины (только срез вниз, не подсыпка). Высота в блоках.
fn valley_surface_y(
    level: f64,
    d_blocks: f64,
    info: &StationInfo,
    wp: &WaterUpdateParams,
) -> f64 {
    let half = info.half_blocks;
    let bank_edge = half + 2.0;
    let idx = info.valley.table_index();
    let guard = info.flow != FlowClass::Calm || info.braided || info.plunge_depth >= 0.5;
    let start = level + if guard { 1.0 } else { 0.75 };
    if d_blocks <= half {
        return level - 0.5;
    }
    if d_blocks <= bank_edge {
        return level + 0.5;
    }
    let dp = d_blocks - bank_edge;
    let fp = wp.floodplain_w[idx] * info.core_blocks;
    let s_wall = wp.wall_slope[idx];
    let s_eff = if info.gp > 0.0 {
        s_wall.max((info.gp - level - 1.0) / wp.wall_reach_blocks.max(1.0))
    } else {
        s_wall
    };
    if dp <= fp && fp > 0.0 {
        let t = smoothstep01(dp / fp);
        level + 0.5 + (start - (level + 0.5)) * t
    } else {
        let x = (dp - fp).max(0.0);
        match info.valley {
            ValleyClass::Canyon => {
                let every = wp.canyon_step_every.max(1e-6);
                let steps = (x / every).max(0.0);
                let k = steps.floor();
                let frac = steps - k;
                if k < 1.0 {
                    start + wp.canyon_step_blocks * smoothstep01(steps)
                } else {
                    let lo = start + wp.canyon_step_blocks * k;
                    lo + wp.canyon_step_blocks * smoothstep01(frac)
                }
            }
            ValleyClass::GlacialU => {
                if x <= 16.0 {
                    start + x * x / 8.0
                } else {
                    start + 32.0 + 4.0 * (x - 16.0)
                }
            }
            _ => start + s_eff * x,
        }
    }
}

// ---------------------------------------------------------------------------
// Протечки берегов и заливка.
// ---------------------------------------------------------------------------

fn is_dry_land(idx: usize, water: &[f64], heights: &[f64]) -> bool {
    !water[idx].is_finite() && heights[idx] >= SEA_LEVEL
}

fn leak_stats(heights: &[f64], water: &[f64]) -> (usize, usize, Vec<bool>) {
    let n = GRID * GRID;
    let mut flags = vec![false; n];
    let mut pairs = 0usize;
    for idx in 0..n {
        let level = water[idx];
        if !level.is_finite() {
            continue;
        }
        let ix = idx % GRID;
        let iy = idx / GRID;
        for dy in -1_i32..=1 {
            for dx in -1_i32..=1 {
                if dx == 0 && dy == 0 {
                    continue;
                }
                let nx = ix as i32 + dx;
                let ny = iy as i32 + dy;
                if nx < 0 || ny < 0 || nx >= GRID as i32 || ny >= GRID as i32 {
                    continue;
                }
                let nidx = (ny as usize) * GRID + nx as usize;
                if is_dry_land(nidx, water, heights) && heights[nidx] < level - 1e-9 {
                    pairs += 1;
                    flags[nidx] = true;
                }
            }
        }
    }
    let cells = flags.iter().filter(|v| **v).count();
    (cells, pairs, flags)
}

fn count_fresh_components(heights: &[f64], water: &[f64]) -> usize {
    let n = GRID * GRID;
    let mut visited = vec![false; n];
    let mut components = 0usize;
    let mut stack = Vec::new();
    for start in 0..n {
        if visited[start] || !water[start].is_finite() || heights[start] < SEA_LEVEL {
            continue;
        }
        components += 1;
        visited[start] = true;
        stack.push(start);
        while let Some(idx) = stack.pop() {
            let ix = idx % GRID;
            let iy = idx / GRID;
            for dy in -1_i32..=1 {
                for dx in -1_i32..=1 {
                    if dx == 0 && dy == 0 {
                        continue;
                    }
                    let nx = ix as i32 + dx;
                    let ny = iy as i32 + dy;
                    if nx < 0 || ny < 0 || nx >= GRID as i32 || ny >= GRID as i32 {
                        continue;
                    }
                    let nidx = (ny as usize) * GRID + nx as usize;
                    if !visited[nidx]
                        && water[nidx].is_finite()
                        && heights[nidx] >= SEA_LEVEL
                    {
                        visited[nidx] = true;
                        stack.push(nidx);
                    }
                }
            }
        }
    }
    components
}

fn old_leak_stats(heights: &[f64], old: &[OldWater]) -> (usize, usize) {
    let n = GRID * GRID;
    let mut flags = vec![false; n];
    let mut pairs = 0usize;
    for idx in 0..n {
        if !old[idx].fresh {
            continue;
        }
        let level = f64::from(old[idx].level);
        let ix = idx % GRID;
        let iy = idx / GRID;
        for dy in -1_i32..=1 {
            for dx in -1_i32..=1 {
                if dx == 0 && dy == 0 {
                    continue;
                }
                let nx = ix as i32 + dx;
                let ny = iy as i32 + dy;
                if nx < 0 || ny < 0 || nx >= GRID as i32 || ny >= GRID as i32 {
                    continue;
                }
                let nidx = (ny as usize) * GRID + nx as usize;
                if !old[nidx].fresh && heights[nidx] >= SEA_LEVEL && heights[nidx] < level - 1e-9 {
                    pairs += 1;
                    flags[nidx] = true;
                }
            }
        }
    }
    (flags.iter().filter(|v| **v).count(), pairs)
}

// ---------------------------------------------------------------------------
// Отрисовка: свет сверху слева.
// ---------------------------------------------------------------------------

fn mix(a: [f64; 3], b: [f64; 3], t: f64) -> [f64; 3] {
    let t = t.clamp(0.0, 1.0);
    [
        a[0] + (b[0] - a[0]) * t,
        a[1] + (b[1] - a[1]) * t,
        a[2] + (b[2] - a[2]) * t,
    ]
}

fn land_base(y: f64) -> [f64; 3] {
    if y < SEA_LEVEL {
        let t = ((y - 30.0) / 33.0).clamp(0.0, 1.0);
        mix([10.0, 30.0, 72.0], [32.0, 88.0, 150.0], t)
    } else if y < 82.0 {
        mix([92.0, 142.0, 78.0], [132.0, 160.0, 88.0], (y - 63.0) / 19.0)
    } else if y < 118.0 {
        mix([132.0, 160.0, 88.0], [166.0, 150.0, 106.0], (y - 82.0) / 36.0)
    } else if y < 165.0 {
        mix([166.0, 150.0, 106.0], [134.0, 122.0, 114.0], (y - 118.0) / 47.0)
    } else if y < 220.0 {
        mix([134.0, 122.0, 114.0], [234.0, 238.0, 244.0], (y - 165.0) / 55.0)
    } else {
        [242.0, 246.0, 250.0]
    }
}

/// Затенение рельефа: свет падает сверху слева (СЗ), поэтому склоны,
/// поднятые к правому-нижнему углу, светлее, а обратные — темнее.
fn hillshade(heights: &[f64], ix: usize, iy: usize) -> f64 {
    let idx = iy * GRID + ix;
    let il = ix.saturating_sub(1);
    let ir = (ix + 1).min(GRID - 1);
    let iu = iy.saturating_sub(1);
    let id = (iy + 1).min(GRID - 1);
    let hx = (heights[iy * GRID + ir] - heights[iy * GRID + il]) / (2.0 * CELL_BLOCKS);
    let hy = (heights[id * GRID + ix] - heights[iu * GRID + ix]) / (2.0 * CELL_BLOCKS);
    let nx = -hx;
    let ny = -hy;
    let nz = 1.0_f64;
    let nlen = (nx * nx + ny * ny + nz * nz).sqrt();
    let (lx, ly, lz) = (-0.55_f64, -0.55_f64, 0.63_f64);
    let llen = (lx * lx + ly * ly + lz * lz).sqrt();
    let (lx, ly, lz) = (lx / llen, ly / llen, lz / llen);
    let dot = (nx * lx + ny * ly + nz * lz) / nlen;
    let ratio = dot / lz;
    let _ = idx;
    (0.22 + 0.78 * ratio).clamp(0.35, 1.55)
}

fn water_color(
    level: f64,
    bed: f64,
    kind: SurfaceKind,
    flow: FlowClass,
    is_sea: bool,
) -> [u8; 3] {
    let depth = (level - bed).clamp(1.0, 10.0);
    let depth_t = (depth - 1.0) / 9.0;
    let c = if is_sea {
        mix([34.0, 132.0, 232.0], [18.0, 86.0, 186.0], depth_t)
    } else {
        match kind {
            SurfaceKind::River => match flow {
                FlowClass::FallTop | FlowClass::Plunge => [118.0, 214.0, 255.0],
                FlowClass::Rapid => mix([56.0, 174.0, 248.0], [32.0, 134.0, 224.0], depth_t),
                _ => mix([34.0, 132.0, 232.0], [18.0, 86.0, 186.0], depth_t),
            },
            SurfaceKind::Swamp => [58.0, 128.0, 118.0],
            _ => mix([36.0, 114.0, 208.0], [20.0, 74.0, 158.0], depth_t),
        }
    };
    [
        c[0].clamp(0.0, 255.0) as u8,
        c[1].clamp(0.0, 255.0) as u8,
        c[2].clamp(0.0, 255.0) as u8,
    ]
}

fn old_water_color(o: &OldWater) -> [u8; 3] {
    water_color(
        f64::from(o.level),
        f64::from(o.bed),
        o.kind,
        o.flow,
        o.level == SEA_LEVEL as i32,
    )
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Panel {
    Old,
    New,
}

fn render_map(
    heights: &[f64],
    water_level: &[f64],
    bed: &[f64],
    new_kind: &[SurfaceKind],
    new_flow: &[FlowClass],
    old: &[OldWater],
    leaks_after: &[bool],
    panel: Panel,
) -> RgbImage {
    let mut image = RgbImage::new(GRID, GRID);
    for iy in 0..GRID {
        for ix in 0..GRID {
            let idx = iy * GRID + ix;
            let h = heights[idx];
            let mut shade = hillshade(heights, ix, iy);
            if h >= SEA_LEVEL {
                // Тонкие изолинии через 1 блок: так микрорельеф и гребни
                // читаются на 2-блочной сетке так же, как ступени высоты в игре.
                let frac = h - h.floor();
                let edge = frac.min(1.0 - frac);
                if edge < 0.07 {
                    shade *= 0.86;
                }
            }
            let base = land_base(h);
            let mut rgb = [
                (base[0] * shade).clamp(0.0, 255.0) as u8,
                (base[1] * shade).clamp(0.0, 255.0) as u8,
                (base[2] * shade).clamp(0.0, 255.0) as u8,
            ];
            match panel {
                Panel::Old => {
                    if old[idx].overlay {
                        rgb = old_water_color(&old[idx]);
                    }
                }
                Panel::New => {
                    if water_level[idx].is_finite() {
                        let lvl = water_level[idx];
                        rgb = water_color(
                            lvl,
                            bed[idx],
                            new_kind[idx],
                            new_flow[idx],
                            lvl <= SEA_LEVEL + 1e-9,
                        );
                    }
                    if leaks_after[idx] {
                        rgb = [255, 0, 230];
                    }
                }
            }
            image.set(ix, iy, rgb);
        }
    }
    image
}

// ---------------------------------------------------------------------------
// main
// ---------------------------------------------------------------------------

fn main() -> Result<(), String> {
    let args: Vec<String> = std::env::args().collect();
    let region = args.get(1).map(String::as_str).unwrap_or("mountains");
    let cx: f64 = args
        .get(2)
        .map(|s| s.parse().map_err(|e| format!("cx: {e}")))
        .transpose()?
        .unwrap_or(3300.0);
    let cz: f64 = args
        .get(3)
        .map(|s| s.parse().map_err(|e| format!("cz: {e}")))
        .transpose()?
        .unwrap_or(-8200.0);
    let out_dir = args
        .get(4)
        .map(String::as_str)
        .unwrap_or("_tmp_ab_sandbox");
    fs::create_dir_all(out_dir).map_err(|e| format!("{out_dir}: {e}"))?;

    let t_all = Instant::now();
    let g = Generator::new(SEED, Mode::Gameplay, GenVersion::V1DevW)
        .map_err(|e| format!("generator: {e}"))?;
    println!(
        "[{region}] seed={SEED} mode=gameplay version=v1-dev-w center=({cx},{cz}) 1024x1024 blocks, 1 px = 2 blocks"
    );

    let t_reach = Instant::now();
    let (reaches, failed_plates) = extract_reaches(&g, cx, cz)?;
    let reach_ms = t_reach.elapsed().as_secs_f64() * 1000.0;
    println!(
        "[{region}] layer1: {} reaches A->B (plate build {:.0} ms, failed plates {})",
        reaches.len(),
        reach_ms,
        failed_plates
    );

    let (heights, old, height_ms, old_ms) = sample_grid(&g, cx, cz);
    println!(
        "[{region}] grid: dry heights {:.0} ms, old water {:.0} ms ({} cells)",
        height_ms,
        old_ms,
        GRID * GRID
    );

    let n = GRID * GRID;
    // Сглаженный рельеф для трассировки: игнорирует мелкие 2-блочные бугорки
    // и узкие пещерные дыры, сохраняя настоящие холмы, хребты, долины и озёра.
    let routing_heights = compute_smooth_heights(&heights, 6);
    let smooth_heights = compute_smooth_heights(&heights, 14);
    let mut water = vec![f64::NAN; n];
    let mut new_kind = vec![SurfaceKind::Land; n];
    let mut new_flow = vec![FlowClass::Calm; n];
    let mut is_path = vec![false; n];
    let mut bed = heights.clone();
    let mut valley_target = vec![f64::INFINITY; n];
    let mut valley_weight = vec![0.0_f64; n];
    let old_surface: Vec<f64> = old
        .iter()
        .enumerate()
        .map(|(i, o)| {
            if o.surface == i32::MIN {
                heights[i]
            } else {
                f64::from(o.surface)
            }
        })
        .collect();

    let mut path_time_total = 0.0_f64;
    let mut path_time_max = 0.0_f64;
    let mut path_cells_total = 0usize;
    let mut lines_routed = 0usize;
    let mut lines_failed = 0usize;
    let mut monotonic_ok = true;
    let mut carve_events = 0usize;

    let xmin = cx - HALF;
    let zmin = cz - HALF;
    let wp = &g.params().water;
    for (ri, reach) in reaches.iter().enumerate() {
        match find_path(&routing_heights, &smooth_heights, reach.a, reach.b, &reach.guide_pts, cx, cz) {
            Ok(pr) => {
                lines_routed += 1;
                path_time_total += pr.time_ms;
                if pr.time_ms > path_time_max {
                    path_time_max = pr.time_ms;
                }
                path_cells_total += pr.cells.len();
                let smooth_pts = smooth_centerline(&pr.cells, &routing_heights);
                let m = smooth_pts.len();
                let mut infos = Vec::with_capacity(m);
                let mut raw_levels = Vec::with_capacity(m);
                for &(px_c, py_c) in &smooth_pts {
                    let wx = xmin + px_c * CELL_BLOCKS;
                    let wz = zmin + py_c * CELL_BLOCKS;
                    let info = station_info(&g, wx, wz, reach.discharge);
                    // Нижняя огибающая долины: минимум реального рельефа в полосе русла
                    // и ближайших берегов (с запасом 6 блоков, покрывающим 8-соседей).
                    let r_env_cells = (info.half_blocks + 6.0) / CELL_BLOCKS;
                    let r_pad = r_env_cells.ceil() as i32;
                    let ix_c = px_c.floor() as i32;
                    let iy_c = py_c.floor() as i32;
                    let mut min_h = f64::INFINITY;
                    for dy in -r_pad..=r_pad {
                        let gy = iy_c + dy;
                        if gy < 0 || gy >= GRID as i32 {
                            continue;
                        }
                        for dx in -r_pad..=r_pad {
                            let gx = ix_c + dx;
                            if gx < 0 || gx >= GRID as i32 {
                                continue;
                            }
                            let dist = (((gx as f64 + 0.5) - px_c).powi(2)
                                + ((gy as f64 + 0.5) - py_c).powi(2))
                            .sqrt();
                            if dist > r_env_cells {
                                continue;
                            }
                            let idx = gy as usize * GRID + gx as usize;
                            if heights[idx] >= SEA_LEVEL {
                                min_h = min_h.min(heights[idx]);
                            }
                        }
                    }
                    if !min_h.is_finite() {
                        let ci = (iy_c.clamp(0, GRID as i32 - 1) as usize) * GRID
                            + ix_c.clamp(0, GRID as i32 - 1) as usize;
                        min_h = heights[ci];
                    }
                    let raw = (min_h.max(SEA_LEVEL) - BANK_MARGIN).max(SEA_LEVEL + 0.5);
                    infos.push(info);
                    raw_levels.push(raw);
                }
                let mut levels = vec![0.0_f64; m];
                let mut running = f64::INFINITY;
                for k in 0..m {
                    running = running.min(raw_levels[k]);
                    levels[k] = running;
                }
                for k in 0..m.saturating_sub(1) {
                    if levels[k] + 1e-9 < levels[k + 1] {
                        monotonic_ok = false;
                    }
                }
                for k in 0..m {
                    let (px_c, py_c) = smooth_pts[k];
                    let lvl = levels[k];
                    let info = infos[k];
                    let wx = xmin + px_c * CELL_BLOCKS;
                    let wz = zmin + py_c * CELL_BLOCKS;
                    let ix_c = px_c.floor() as i32;
                    let iy_c = py_c.floor() as i32;
                    // 1) Русло: цельно по ширине старого канала, с параболическим дном.
                    let r_cells = (info.half_blocks / CELL_BLOCKS).max(0.75);
                    let r_pad = r_cells.ceil() as i32;
                    for dy in -r_pad..=r_pad {
                        let gy = iy_c + dy;
                        if gy < 0 || gy >= GRID as i32 {
                            continue;
                        }
                        for dx in -r_pad..=r_pad {
                            let gx = ix_c + dx;
                            if gx < 0 || gx >= GRID as i32 {
                                continue;
                            }
                            let dist = (((gx as f64 + 0.5) - px_c).powi(2)
                                + ((gy as f64 + 0.5) - py_c).powi(2))
                            .sqrt();
                            if dist > r_cells {
                                continue;
                            }
                            let idx = gy as usize * GRID + gx as usize;
                            if heights[idx] < SEA_LEVEL || lvl <= SEA_LEVEL + 1e-6 {
                                continue;
                            }
                            let d_norm = (dist / r_cells).clamp(0.0, 1.0);
                            // Переплетённая река: гравийные отмели-острова в середине русла.
                            if info.braided && d_norm < 0.6 {
                                let bar = value_noise_2d(wx + 41.0, wz - 23.0, 26.0);
                                if bar > 0.60 {
                                    continue;
                                }
                            }
                            let profile = 0.25 + 0.75 * (1.0 - d_norm * d_norm);
                            let mut depth_here = (info.depth_blocks * profile).max(1.0);
                            if info.flow == FlowClass::Plunge && info.plunge_depth >= 0.5 {
                                depth_here = depth_here.max(
                                    info.plunge_depth.clamp(1.0, 8.0)
                                        * (0.8 + 0.2 * (1.0 - d_norm * d_norm)),
                                );
                            }
                            let cur = water[idx];
                            // Уже покрыто руслом более высокого уровня (слияние): не режем дно ниже.
                            if cur.is_finite() && lvl + 1e-6 < cur {
                                continue;
                            }
                            if cur.is_finite() && lvl > cur + 1e-6 {
                                // Русло более высокого уровня перекрывает низкое: дно пересчитываем.
                                bed[idx] = heights[idx];
                            }
                            let target_bed = lvl - depth_here.min(10.0);
                            if target_bed < bed[idx] {
                                bed[idx] = target_bed;
                            }
                            if !cur.is_finite() || lvl > cur {
                                water[idx] = lvl;
                                new_kind[idx] = SurfaceKind::River;
                                new_flow[idx] = info.flow;
                            }
                            is_path[idx] = true;
                            if heights[idx] > lvl + 0.25 && d_norm <= 0.85 {
                                carve_events += 1;
                            }
                        }
                    }
                    // 2) Органичный узкий скос берега с плавным переходом в 3D-рельеф
                    // (без плоских «бульдозерных» террас и прямоугольных вырезов).
                    let feather_cells = (r_cells * 1.1 + 2.5).clamp(3.0, 7.5);
                    let r_val_cells = r_cells + feather_cells;
                    let r_pad_v = r_val_cells.ceil() as i32;
                    let slope = if info.valley == ValleyClass::Plain { 0.45 } else { 0.85 };
                    for dy in -r_pad_v..=r_pad_v {
                        let gy = iy_c + dy;
                        if gy < 0 || gy >= GRID as i32 {
                            continue;
                        }
                        for dx in -r_pad_v..=r_pad_v {
                            let gx = ix_c + dx;
                            if gx < 0 || gx >= GRID as i32 {
                                continue;
                            }
                            let dist = (((gx as f64 + 0.5) - px_c).powi(2)
                                + ((gy as f64 + 0.5) - py_c).powi(2))
                            .sqrt();
                            if dist <= r_cells || dist > r_val_cells {
                                continue;
                            }
                            let idx = gy as usize * GRID + gx as usize;
                            if heights[idx] < SEA_LEVEL {
                                continue;
                            }
                            let t = ((dist - r_cells) / feather_cells).clamp(0.0, 1.0);
                            let s = t * t * (3.0 - 2.0 * t);
                            let w = (1.0 - s) * (1.0 - s);
                            if w > valley_weight[idx] {
                                valley_weight[idx] = w;
                                valley_target[idx] =
                                    lvl + 0.9 + (dist - r_cells) * CELL_BLOCKS * slope;
                            }
                        }
                    }
                }
                if ri < 5 || ri == reaches.len() - 1 {
                    println!(
                        "  reach {:>2}: A=({:.0},{:.0}) B=({:.0},{:.0}) len={:.0} Q={:.0} w={:.1}b path={} cells level {:.1}->{:.1} {:.2} ms",
                        ri, reach.a.0, reach.a.1, reach.b.0, reach.b.1, reach.len,
                        reach.discharge, infos.first().map(|i| i.core_blocks).unwrap_or(0.0),
                        m, levels[0], levels[m - 1], pr.time_ms
                    );
                }
            }
            Err(e) => {
                lines_failed += 1;
                eprintln!(
                    "  reach {ri} A=({:.0},{:.0}) B=({:.0},{:.0}) failed: {e}",
                    reach.a.0, reach.a.1, reach.b.0, reach.b.1
                );
            }
        }
    }

    // Протачивание: считаем только реально опущенные клетки.
    let mut carved_cells = 0usize;
    let mut carved_max_depth = 0.0_f64;
    let mut carved_sum_depth = 0.0_f64;
    for idx in 0..n {
        if bed[idx] < heights[idx] - 1e-9 {
            carved_cells += 1;
            let d = heights[idx] - bed[idx];
            carved_max_depth = carved_max_depth.max(d);
            carved_sum_depth += d;
        }
    }

    // Протечки ДО сохранения старых озёр и ремонта берегов (сырой путь A -> B).
    let (leaks_before_cells, leaks_before_pairs, _raw_leak_flags) = leak_stats(&heights, &water);

    // Реальные старые озёра / старицы / болота (не реки) сохраняем там, где они
    // вписываются в сухой 3D-рельеф: зеркало не сильно выше 3D-земли и соседние
    // сухие клетки не провалены ниже зеркала. Взамен fill_closed_ponds (который
    // раздувал воду) ничего искусственно не заливаем.
    let mut old_lakes_kept = 0usize;
    let mut old_lakes_rejected = 0usize;
    let mut lake_mask = vec![false; n];
    // Старое стоячее озеро/болото или широкая заводь/старица: либо не-речной тип
    // поверхности, либо клетка старой спокойной воды, окружённая со всех сторон
    // такой же водой того же горизонта (внутренность водоёма, а не линия русла).
    let is_standing_old = |idx: usize| -> bool {
        let o = old[idx];
        o.fresh && o.kind != SurfaceKind::Land && o.kind != SurfaceKind::River
    };
    let mut old_lakes_standing = 0usize;
    for idx in 0..n {
        let o = old[idx];
        if water[idx].is_finite() || !is_standing_old(idx) {
            continue;
        }
        old_lakes_standing += 1;
        let level = f64::from(o.level);
        if level <= SEA_LEVEL + 0.5 || heights[idx] < SEA_LEVEL {
            continue;
        }
        // Зеркало старого озера должно лежать в 3D-рельефе (не висеть на склоне горы).
        if heights[idx] > level + 2.5 {
            continue;
        }
        lake_mask[idx] = true;
    }
    // Отсекаем клетки старого водоёма, у которых сухой 3D-сосед провален ниже
    // зеркала более чем на BANK_MARGIN: иначе озеро даст обрыв-протечку.
    let mut changed = true;
    while changed {
        changed = false;
        for idx in 0..n {
            if !lake_mask[idx] {
                continue;
            }
            let level = f64::from(old[idx].level);
            let ix = (idx % GRID) as i32;
            let iy = (idx / GRID) as i32;
            'nb: for dy in -1_i32..=1 {
                for dx in -1_i32..=1 {
                    if dx == 0 && dy == 0 {
                        continue;
                    }
                    let nx = ix + dx;
                    let ny = iy + dy;
                    if nx < 0 || ny < 0 || nx >= GRID as i32 || ny >= GRID as i32 {
                        lake_mask[idx] = false;
                        changed = true;
                        break 'nb;
                    }
                    let nidx = (ny as usize) * GRID + nx as usize;
                    if !lake_mask[nidx]
                        && !water[nidx].is_finite()
                        && heights[nidx] >= SEA_LEVEL
                        && heights[nidx] < level - 0.5
                    {
                        lake_mask[idx] = false;
                        changed = true;
                        break 'nb;
                    }
                }
            }
        }
    }
    for idx in 0..n {
        if !lake_mask[idx] {
            continue;
        }
        let o = old[idx];
        let level = f64::from(o.level);
        let old_bed = f64::from(o.bed).min(level - 1.0);
        if old_bed < bed[idx] {
            bed[idx] = old_bed;
        }
        let cur = water[idx];
        if !cur.is_finite() || level > cur {
            water[idx] = level;
            new_kind[idx] = o.kind;
            new_flow[idx] = o.flow;
        }
        old_lakes_kept += 1;
    }
    old_lakes_rejected = old_lakes_standing.saturating_sub(old_lakes_kept);
    let pond_cells = 0usize;
    let (leaks_after_ponds_cells, leaks_after_ponds_pairs, _) = leak_stats(&heights, &water);

    let mut terrain_after = heights.clone();
    // Склоны долины по старому профилю (ValleyClass): срезаем только высокие бугры
    // 3D-шума, там где профиль ниже реальной земли. Никакой подсыпки здесь нет.
    // У самой воды срез не опускается ниже зеркала соседней воды: берег остаётся
    // чуть выше уровня, поэтому подсыпка берегов потом почти не нужна.
    for idx in 0..n {
        if heights[idx] < SEA_LEVEL {
            continue;
        }
        if water[idx].is_finite() {
            terrain_after[idx] = terrain_after[idx].min(bed[idx]);
            continue;
        }
        let w = valley_weight[idx];
        if w <= 1e-4 || valley_target[idx] >= terrain_after[idx] {
            continue;
        }
        let ix = idx % GRID;
        let iy = idx / GRID;
        let mut nb_level = f64::NEG_INFINITY;
        for dy in -1_i32..=1 {
            for dx in -1_i32..=1 {
                if dx == 0 && dy == 0 {
                    continue;
                }
                let nx = ix as i32 + dx;
                let ny = iy as i32 + dy;
                if nx < 0 || ny < 0 || nx >= GRID as i32 || ny >= GRID as i32 {
                    continue;
                }
                let nidx = (ny as usize) * GRID + nx as usize;
                if water[nidx].is_finite() {
                    nb_level = nb_level.max(water[nidx]);
                }
            }
        }
        let floor = if nb_level.is_finite() {
            (nb_level + 0.5).max(SEA_LEVEL)
        } else {
            SEA_LEVEL
        };
        let blended = terrain_after[idx] + (valley_target[idx] - terrain_after[idx]) * (0.72 * w);
        terrain_after[idx] = blended.max(floor);
    }
    // Минимальная подсыпка берегов: только чтобы закрыть остаточные протечки,
    // не выше MAX_BANK_SEAL блоков на клетку, без размазывания откосов.
    let mut bank_raised_cells = 0usize;
    let mut bank_max_raise = 0.0_f64;
    let mut bank_sum_raise = 0.0_f64;
    let mut bank_capped_cells = 0usize;
    for idx in 0..n {
        if water[idx].is_finite() || heights[idx] < SEA_LEVEL {
            continue;
        }
        let ix = idx % GRID;
        let iy = idx / GRID;
        let mut max_level = f64::NEG_INFINITY;
        for dy in -1_i32..=1 {
            for dx in -1_i32..=1 {
                if dx == 0 && dy == 0 {
                    continue;
                }
                let nx = ix as i32 + dx;
                let ny = iy as i32 + dy;
                if nx < 0 || ny < 0 || nx >= GRID as i32 || ny >= GRID as i32 {
                    continue;
                }
                let nidx = (ny as usize) * GRID + nx as usize;
                if water[nidx].is_finite() {
                    max_level = max_level.max(water[nidx]);
                }
            }
        }
        if max_level.is_finite() && max_level > terrain_after[idx] + 1e-9 {
            let need = max_level - terrain_after[idx];
            if need > MAX_BANK_SEAL {
                bank_capped_cells += 1;
            }
            let raise = need.min(MAX_BANK_SEAL);
            terrain_after[idx] += raise;
            bank_raised_cells += 1;
            bank_max_raise = bank_max_raise.max(raise);
            bank_sum_raise += raise;
        }
    }
    // Протечки ПОСЛЕ ремонта берегов.
    let (leaks_after_cells, leaks_after_pairs, leaks_after_flags) =
        leak_stats(&terrain_after, &water);
    let (old_leaks_cells, old_leaks_pairs) = old_leak_stats(&heights, &old);

    let new_water_cells = water.iter().filter(|v| v.is_finite()).count();
    let new_fresh_water_cells = (0..n)
        .filter(|&i| water[i].is_finite() && heights[i] >= SEA_LEVEL)
        .count();
    let old_fresh_water_cells = old.iter().filter(|o| o.fresh).count();
    let components = count_fresh_components(&heights, &water);
    let new_water_share = new_fresh_water_cells as f64 / n as f64 * 100.0;
    let old_water_share = old_fresh_water_cells as f64 / n as f64 * 100.0;
    let avg_path_ms = if lines_routed > 0 {
        path_time_total / lines_routed as f64
    } else {
        0.0
    };

    println!(
        "[{region}] layer2: routed {} lines ({} failed), path time total {:.2} ms, avg {:.3} ms, max {:.3} ms, cells {}",
        lines_routed, lines_failed, path_time_total, avg_path_ms, path_time_max, path_cells_total
    );
    let mut path_depth_sum = 0.0_f64;
    let mut path_depth_max = 0.0_f64;
    let mut path_depth_gt2 = 0usize;
    let mut path_depth_gt5 = 0usize;
    let mut path_cells_counted = 0usize;
    for idx in 0..n {
        if is_path[idx] && water[idx].is_finite() {
            let d = water[idx] - bed[idx];
            path_depth_sum += d;
            path_depth_max = path_depth_max.max(d);
            if d > 2.0 { path_depth_gt2 += 1; }
            if d > 5.0 { path_depth_gt5 += 1; }
            path_cells_counted += 1;
        }
    }
    println!(
        "[{region}] path depth: cells={} avg={:.2} max={:.2} gt2={} gt5={}",
        path_cells_counted,
        if path_cells_counted > 0 { path_depth_sum / path_cells_counted as f64 } else { 0.0 },
        path_depth_max, path_depth_gt2, path_depth_gt5
    );
    println!(
        "[{region}] monotonic={} carve_events={} carved_cells={} max_depth={:.2} avg_depth={:.2}",
        monotonic_ok,
        carve_events,
        carved_cells,
        carved_max_depth,
        if carved_cells > 0 {
            carved_sum_depth / carved_cells as f64
        } else {
            0.0
        }
    );
    println!(
        "[{region}] old lakes: kept={} rejected={} (pond fill disabled: filled_cells={})",
        old_lakes_kept, old_lakes_rejected, pond_cells
    );
    println!(
        "[{region}] banks: raised_cells={} max_raise={:.2} avg_raise={:.2} capped={}",
        bank_raised_cells,
        bank_max_raise,
        if bank_raised_cells > 0 { bank_sum_raise / bank_raised_cells as f64 } else { 0.0 },
        bank_capped_cells
    );
    println!(
        "[{region}] leaks: BEFORE cells={} pairs={} | AFTER cells={} pairs={} | old rivers cells={} pairs={}",
        leaks_before_cells, leaks_before_pairs, leaks_after_cells, leaks_after_pairs,
        old_leaks_cells, old_leaks_pairs
    );
    println!(
        "[{region}] water: new fresh {:.2}% ({} cells), old fresh {:.2}% ({} cells), new components={}",
        new_water_share, new_fresh_water_cells, old_water_share, old_fresh_water_cells, components
    );

    // Карты. BEFORE: старые реки на их реальной поверхности (с вырезом русла).
    // AFTER: сухой шумный рельеф + новый путь A -> B (с локальной подсыпкой берегов).
    let map_before = render_map(
        &old_surface,
        &water,
        &bed,
        &new_kind,
        &new_flow,
        &old,
        &leaks_after_flags,
        Panel::Old,
    );
    let map_after = render_map(
        &terrain_after,
        &water,
        &bed,
        &new_kind,
        &new_flow,
        &old,
        &leaks_after_flags,
        Panel::New,
    );
    let dir = Path::new(out_dir);
    write_png(&dir.join(format!("{region}_before.png")), &map_before)?;
    write_png(&dir.join(format!("{region}_after.png")), &map_after)?;

    let metrics = format!(
        concat!(
            "{{\n",
            "  \"region\": \"{}\",\n",
            "  \"seed\": {},\n",
            "  \"mode\": \"gameplay\",\n",
            "  \"version\": \"v1-dev-w\",\n",
            "  \"center\": [{}, {}],\n",
            "  \"size_blocks\": 1024,\n",
            "  \"cell_blocks\": 2,\n",
            "  \"image_px\": 512,\n",
            "  \"reaches_total\": {},\n",
            "  \"reaches_routed\": {},\n",
            "  \"reaches_failed\": {},\n",
            "  \"reach_extract_ms\": {:.2},\n",
            "  \"height_sample_ms\": {:.2},\n",
            "  \"old_water_sample_ms\": {:.2},\n",
            "  \"path_time_ms_total\": {:.3},\n",
            "  \"path_time_ms_avg\": {:.4},\n",
            "  \"path_time_ms_max\": {:.4},\n",
            "  \"path_cells_total\": {},\n",
            "  \"carve_events\": {},\n",
            "  \"carved_cells\": {},\n",
            "  \"carved_max_depth\": {:.3},\n",
            "  \"carved_avg_depth\": {:.3},\n",
            "  \"monotonic_ok\": {},\n",
            "  \"pond_cells_filled\": {},\n",
            "  \"old_lakes_kept\": {},\n",
            "  \"old_lakes_rejected\": {},\n",
            "  \"leaks_after_ponds_cells\": {},\n",
            "  \"leaks_after_ponds_pairs\": {},\n",
            "  \"bank_raised_cells\": {},\n",
            "  \"bank_max_raise\": {:.3},\n",
            "  \"bank_avg_raise\": {:.3},\n",
            "  \"bank_capped_cells\": {},\n",
            "  \"leaks_before_cells\": {},\n",
            "  \"leaks_before_pairs\": {},\n",
            "  \"leaks_after_cells\": {},\n",
            "  \"leaks_after_pairs\": {},\n",
            "  \"old_river_leaks_cells\": {},\n",
            "  \"old_river_leaks_pairs\": {},\n",
            "  \"new_fresh_water_cells\": {},\n",
            "  \"new_water_share_pct\": {:.3},\n",
            "  \"old_fresh_water_cells\": {},\n",
            "  \"old_water_share_pct\": {:.3},\n",
            "  \"new_water_components\": {},\n",
            "  \"new_water_cells_all\": {},\n",
            "  \"total_ms\": {:.1}\n",
            "}}\n"
        ),
        region,
        SEED,
        cx,
        cz,
        reaches.len(),
        lines_routed,
        lines_failed,
        reach_ms,
        height_ms,
        old_ms,
        path_time_total,
        avg_path_ms,
        path_time_max,
        path_cells_total,
        carve_events,
        carved_cells,
        carved_max_depth,
        if carved_cells > 0 {
            carved_sum_depth / carved_cells as f64
        } else {
            0.0
        },
        monotonic_ok,
        pond_cells,
        old_lakes_kept,
        old_lakes_rejected,
        leaks_after_ponds_cells,
        leaks_after_ponds_pairs,
        bank_raised_cells,
        bank_max_raise,
        if bank_raised_cells > 0 { bank_sum_raise / bank_raised_cells as f64 } else { 0.0 },
        bank_capped_cells,
        leaks_before_cells,
        leaks_before_pairs,
        leaks_after_cells,
        leaks_after_pairs,
        old_leaks_cells,
        old_leaks_pairs,
        new_fresh_water_cells,
        new_water_share,
        old_fresh_water_cells,
        old_water_share,
        components,
        new_water_cells,
        t_all.elapsed().as_secs_f64() * 1000.0
    );
    fs::write(dir.join(format!("{region}_metrics.json")), &metrics)
        .map_err(|e| format!("metrics: {e}"))?;
    println!("[{region}] done in {:.1} s", t_all.elapsed().as_secs_f64());
    Ok(())
}
