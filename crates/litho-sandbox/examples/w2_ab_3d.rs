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
    guide_q: Vec<f64>,
    guide_half_b: Vec<f64>,
    guide_depth_b: Vec<f64>,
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
            let mut guide_q: Vec<f64> = Vec::new();
            let mut guide_half_b: Vec<f64> = Vec::new();
            let mut guide_depth_b: Vec<f64> = Vec::new();
            for seg in segs {
                let (sax, saz) = to_world(seg.a.point);
                let (sbx, sbz) = to_world(seg.b.point);
                if let Some((cx0, cz0, cx1, cz1)) =
                    clip_segment(sax, saz, sbx, sbz, xmin, xmax, zmin, zmax)
                {
                    crosses = true;
                    let sdx = sbx - sax;
                    let sdz = sbz - saz;
                    let slen2 = (sdx * sdx + sdz * sdz).max(1e-9);
                    let t0 = (((cx0 - sax) * sdx + (cz0 - saz) * sdz) / slen2).clamp(0.0, 1.0);
                    let t1 = (((cx1 - sax) * sdx + (cz1 - saz) * sdz) / slen2).clamp(0.0, 1.0);
                    let lerp = |a: f64, b: f64, t: f64| a + (b - a) * t;
                    let q0 = lerp(seg.a.discharge_mm_l2, seg.b.discharge_mm_l2, t0);
                    let q1 = lerp(seg.a.discharge_mm_l2, seg.b.discharge_mm_l2, t1);
                    let h0 = 0.5 * lerp(seg.a.core_l, seg.b.core_l, t0) * l;
                    let h1 = 0.5 * lerp(seg.a.core_l, seg.b.core_l, t1) * l;
                    let d0 = lerp(seg.a.depth_blocks, seg.b.depth_blocks, t0);
                    let d1 = lerp(seg.a.depth_blocks, seg.b.depth_blocks, t1);
                    if first_entry.is_none() {
                        first_entry = Some((cx0, cz0));
                        guide_pts.push((cx0, cz0));
                        guide_q.push(q0);
                        guide_half_b.push(h0);
                        guide_depth_b.push(d0);
                    }
                    guide_pts.push((cx1, cz1));
                    guide_q.push(q1);
                    guide_half_b.push(h1);
                    guide_depth_b.push(d1);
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
            if len < 6.0 {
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
            let q_val = segs[0].a.discharge_mm_l2.max(segs[segs.len() - 1].b.discharge_mm_l2);
            if guide_pts.len() < 2 {
                guide_pts = vec![ca, cb];
                guide_q = vec![segs[0].a.discharge_mm_l2, segs[segs.len() - 1].b.discharge_mm_l2];
                guide_half_b = vec![0.5 * segs[0].a.core_l * l, 0.5 * segs[segs.len() - 1].b.core_l * l];
                guide_depth_b = vec![segs[0].a.depth_blocks, segs[segs.len() - 1].b.depth_blocks];
            }
            out.push(ReachAB {
                a: ca,
                b: cb,
                len,
                discharge: q_val,
                guide_pts,
                guide_q,
                guide_half_b,
                guide_depth_b,
            });
        }
    }
    let chained = chain_reaches(out);
    Ok((chained, failed_plates))
}

/// Сшивает последовательные отрезки главного русла в единые непрерывные реки
/// (чтобы главная река не ломалась под углом в каждом узле слияния и не
/// состояла из коротких «колбасок» с круглыми торцами). Притоки остаются
/// отдельными плавными ветками, вливающимися в главную реку.
fn chain_reaches(reaches: Vec<ReachAB>) -> Vec<ReachAB> {
    let n = reaches.len();
    if n <= 1 {
        return reaches;
    }
    let mut next_of: Vec<Option<usize>> = vec![None; n];
    let mut prev_of: Vec<Option<usize>> = vec![None; n];
    for j in 0..n {
        let mut best_i: Option<usize> = None;
        let mut best_q = -1.0_f64;
        for i in 0..n {
            if i == j || next_of[i].is_some() {
                continue;
            }
            let d2 = (reaches[i].b.0 - reaches[j].a.0).powi(2)
                + (reaches[i].b.1 - reaches[j].a.1).powi(2);
            if d2 <= 8.0 * 8.0 && reaches[i].discharge > best_q {
                best_q = reaches[i].discharge;
                best_i = Some(i);
            }
        }
        if let Some(i) = best_i {
            let mut cur = Some(j);
            let mut cycle = false;
            while let Some(c) = cur {
                if c == i {
                    cycle = true;
                    break;
                }
                cur = next_of[c];
            }
            if !cycle {
                next_of[i] = Some(j);
                prev_of[j] = Some(i);
            }
        }
    }
    let mut used = vec![false; n];
    let mut out = Vec::new();
    for start in 0..n {
        if prev_of[start].is_some() || used[start] {
            continue;
        }
        let mut pts = Vec::new();
        let mut qs = Vec::new();
        let mut halfs = Vec::new();
        let mut depths = Vec::new();
        let mut total_len = 0.0_f64;
        let mut max_q = 0.0_f64;
        let a = reaches[start].a;
        let mut b = reaches[start].b;
        let mut cur = Some(start);
        while let Some(idx) = cur {
            if used[idx] {
                break;
            }
            used[idx] = true;
            let r = &reaches[idx];
            b = r.b;
            total_len += r.len;
            max_q = max_q.max(r.discharge);
            let skip = usize::from(!pts.is_empty());
            for k in skip..r.guide_pts.len() {
                pts.push(r.guide_pts[k]);
                qs.push(r.guide_q[k]);
                halfs.push(r.guide_half_b[k]);
                depths.push(r.guide_depth_b[k]);
            }
            cur = next_of[idx];
        }
        if pts.len() >= 2 {
            out.push(ReachAB {
                a,
                b,
                len: total_len,
                discharge: max_q,
                guide_pts: pts,
                guide_q: qs,
                guide_half_b: halfs,
                guide_depth_b: depths,
            });
        }
    }
    out.sort_by(|p, q| q.discharge.total_cmp(&p.discharge).then(q.len.total_cmp(&p.len)));
    out
}

fn sample_guide_profile(reach: &ReachAB, wx: f64, wz: f64) -> (f64, f64, f64) {
    let n = reach.guide_pts.len();
    if n == 0 {
        return (reach.discharge, 2.0, 2.0);
    }
    if n == 1 {
        return (reach.guide_q[0], reach.guide_half_b[0], reach.guide_depth_b[0]);
    }
    let mut best_d2 = f64::INFINITY;
    let mut best = (reach.guide_q[0], reach.guide_half_b[0], reach.guide_depth_b[0]);
    for i in 0..(n - 1) {
        let (ax, az) = reach.guide_pts[i];
        let (bx, bz) = reach.guide_pts[i + 1];
        let dx = bx - ax;
        let dz = bz - az;
        let l2 = dx * dx + dz * dz;
        let t = if l2 > 1e-9 {
            (((wx - ax) * dx + (wz - az) * dz) / l2).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let px = ax + dx * t;
        let pz = az + dz * t;
        let d2 = (px - wx).powi(2) + (pz - wz).powi(2);
        if d2 < best_d2 {
            best_d2 = d2;
            let q = reach.guide_q[i] + (reach.guide_q[i + 1] - reach.guide_q[i]) * t;
            let h = reach.guide_half_b[i] + (reach.guide_half_b[i + 1] - reach.guide_half_b[i]) * t;
            let d = reach.guide_depth_b[i] + (reach.guide_depth_b[i + 1] - reach.guide_depth_b[i]) * t;
            best = (q, h, d);
        }
    }
    best
}

fn sample_guide_profile_by_progress(reach: &ReachAB, u: f64) -> (f64, f64, f64) {
    let n = reach.guide_pts.len();
    if n == 0 {
        return (reach.discharge, 2.0, 2.0);
    }
    if n == 1 {
        return (reach.guide_q[0], reach.guide_half_b[0], reach.guide_depth_b[0]);
    }
    let mut cum = Vec::with_capacity(n);
    cum.push(0.0_f64);
    for i in 1..n {
        let dx = reach.guide_pts[i].0 - reach.guide_pts[i - 1].0;
        let dz = reach.guide_pts[i].1 - reach.guide_pts[i - 1].1;
        cum.push(cum[i - 1] + (dx * dx + dz * dz).sqrt());
    }
    let total = cum[n - 1];
    if total <= 1e-6 {
        return (reach.guide_q[n - 1], reach.guide_half_b[n - 1], reach.guide_depth_b[n - 1]);
    }
    let target = u.clamp(0.0, 1.0) * total;
    for i in 0..(n - 1) {
        if target <= cum[i + 1] || i == n - 2 {
            let seg = (cum[i + 1] - cum[i]).max(1e-6);
            let t = ((target - cum[i]) / seg).clamp(0.0, 1.0);
            let q = reach.guide_q[i] + (reach.guide_q[i + 1] - reach.guide_q[i]) * t;
            let h = reach.guide_half_b[i] + (reach.guide_half_b[i + 1] - reach.guide_half_b[i]) * t;
            let d = reach.guide_depth_b[i] + (reach.guide_depth_b[i + 1] - reach.guide_depth_b[i]) * t;
            return (q, h, d);
        }
    }
    (reach.guide_q[n - 1], reach.guide_half_b[n - 1], reach.guide_depth_b[n - 1])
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
    existing_river: &[bool],
    a: (f64, f64),
    b: (f64, f64),
    _a_on_border: bool,
    b_on_border: bool,
    _guide_pts: &[(f64, f64)],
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

    let n = GRID * GRID;
    // Настоящее побережье / крупный водоём: связные области ниже уровня моря размером >= 200 клеток
    // (чтобы река не останавливалась в мелких 3-пиксельных карстовых ямках).
    let mut is_goal = vec![false; n];
    let mut goal_count = 0usize;
    {
        let mut visited = vec![false; n];
        let mut queue = Vec::new();
        for idx in 0..n {
            if visited[idx] || heights[idx] >= SEA_LEVEL {
                continue;
            }
            queue.clear();
            queue.push(idx);
            visited[idx] = true;
            let mut head = 0;
            while head < queue.len() {
                let cur = queue[head];
                head += 1;
                let cx_i = (cur % GRID) as i32;
                let cy_i = (cur / GRID) as i32;
                for (dx, dy) in [(-1, 0), (1, 0), (0, -1), (0, 1)] {
                    let nx = cx_i + dx;
                    let ny = cy_i + dy;
                    if nx < 0 || ny < 0 || nx >= GRID as i32 || ny >= GRID as i32 {
                        continue;
                    }
                    let nidx = (ny as usize) * GRID + nx as usize;
                    if !visited[nidx] && heights[nidx] < SEA_LEVEL {
                        visited[nidx] = true;
                        queue.push(nidx);
                    }
                }
            }
            if queue.len() >= 200 {
                for &c in &queue {
                    is_goal[c] = true;
                    goal_count += 1;
                }
            }
        }
    }

    // Любая уже проложенная река — открытая цель для притока (если не вплотную к старту).
    for idx in 0..n {
        if !existing_river[idx] {
            continue;
        }
        let ix = (idx % GRID) as i32;
        let iy = (idx / GRID) as i32;
        let d2 = (ix - sx) * (ix - sx) + (iy - sy) * (iy - sy);
        if d2 >= 36 {
            if !is_goal[idx] {
                is_goal[idx] = true;
                goal_count += 1;
            }
        }
    }

    // Если река уходит за край карты в сторону далёкого океана — целью становится весь
    // соответствующий край карты (без конкретной точки B).
    if b_on_border {
        let edge_tol = 6_i32;
        let west = gx <= edge_tol;
        let east = gx >= GRID as i32 - 1 - edge_tol;
        let north = gy <= edge_tol;
        let south = gy >= GRID as i32 - 1 - edge_tol;
        for iy in 0..GRID as i32 {
            for ix in 0..GRID as i32 {
                let on_target_edge = (west && ix == 0)
                    || (east && ix == GRID as i32 - 1)
                    || (north && iy == 0)
                    || (south && iy == GRID as i32 - 1);
                if !on_target_edge {
                    continue;
                }
                let d2 = (ix - sx) * (ix - sx) + (iy - sy) * (iy - sy);
                if d2 < 2500 {
                    continue;
                }
                let idx = (iy as usize) * GRID + ix as usize;
                if !is_goal[idx] {
                    is_goal[idx] = true;
                    goal_count += 1;
                }
            }
        }
    }

    if goal_count == 0 {
        is_goal[goal] = true;
    }

    // Фиксированный исток A -> свободный сток по реальному 3D-рельефу без притяжения к точке B.
    let h_start = heights[start].max(SEA_LEVEL);
    let mut gscore = vec![f64::INFINITY; n];
    let mut came = vec![-2_i32; n];
    let mut closed = vec![0u8; n];
    let mut heap: BinaryHeap<(Reverse<u64>, u32)> = BinaryHeap::new();
    gscore[start] = 0.0;
    came[start] = -1;
    heap.push((Reverse(0.0_f64.to_bits()), start as u32));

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

    let mut reached_goal: Option<usize> = None;
    while let Some((_, idx_u32)) = heap.pop() {
        let idx = idx_u32 as usize;
        if closed[idx] != 0 {
            continue;
        }
        closed[idx] = 1;
        if is_goal[idx] && idx != start {
            reached_goal = Some(idx);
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
            if closed[nidx] != 0 {
                continue;
            }
            let hv = heights[nidx];
            let climb = (hv - hu).max(0.0);
            let over_src = (hv - h_start).max(0.0);
            let rel = hv - smooth_heights[nidx];
            let ridge = rel.max(0.0);
            let valley_discount = (-rel).clamp(0.0, 4.0) * 0.16;
            let wx = xmin + (nx as f64 + 0.5) * CELL_BLOCKS;
            let wz = zmin + (ny as f64 + 0.5) * CELL_BLOCKS;
            let meander = 0.35 * meander_field(wx, wz);
            let base = (1.0 - valley_discount).max(MIN_STEP_COST);
            let cost = step
                * (base
                    + meander
                    + UP_PENALTY * climb
                    + RIDGE_PENALTY * ridge
                    + OVER_SOURCE_PENALTY * over_src
                    + OVER_SOURCE_QUAD * over_src * over_src.min(25.0));
            let ng = gu + cost;
            if ng < gscore[nidx] {
                gscore[nidx] = ng;
                came[nidx] = idx as i32;
                heap.push((Reverse(ng.to_bits()), nidx as u32));
            }
        }
    }
    let Some(goal_hit) = reached_goal else {
        return Err("цель недостижима".into());
    };
    let mut cells = Vec::new();
    let mut cur = goal_hit as i32;
    while cur >= 0 {
        cells.push(cur as u32);
        cur = came[cur as usize];
    }
    cells.reverse();
    Ok(PathResult {
        cells,
        time_ms: t0.elapsed().as_secs_f64() * 1000.0,
    })
}

/// Плавная речная кривая как в старом генераторе: прореживаем путь A* до редких
/// контрольных узлов (~32 блока), мягко сглаживаем их и проводим центростремительный
/// сплайн Catmull-Rom (alpha=0.5). Убирает все мелкие 3D-зигзаги, оставляя широкие
/// текучие дуги, проложенные по реальным 3D-долинам.
fn smooth_centerline(cells: &[u32], routing_heights: &[f64]) -> Vec<(f64, f64)> {
    let m = cells.len();
    let raw_pts: Vec<(f64, f64)> = cells
        .iter()
        .map(|&ci| {
            let idx = ci as usize;
            ((idx % GRID) as f64 + 0.5, (idx / GRID) as f64 + 0.5)
        })
        .collect();
    if m < 4 {
        return raw_pts;
    }
    let sample_h = |pt: (f64, f64)| -> f64 {
        let gx = (pt.0.floor() as i32).clamp(0, GRID as i32 - 1) as usize;
        let gy = (pt.1.floor() as i32).clamp(0, GRID as i32 - 1) as usize;
        routing_heights[gy * GRID + gx]
    };
    // 1) Прореживание до редких опорных узлов (как в макро-сплайне старого генератора).
    let stride = (m / 3).clamp(2, 14);
    let mut ctrl: Vec<(f64, f64)> = Vec::new();
    let mut i = 0usize;
    while i < m - 1 {
        ctrl.push(raw_pts[i]);
        i += stride;
    }
    let last = raw_pts[m - 1];
    if let Some(&prev_last) = ctrl.last() {
        let d = ((last.0 - prev_last.0).powi(2) + (last.1 - prev_last.1).powi(2)).sqrt();
        if d < (stride as f64) * 0.4 && ctrl.len() > 2 {
            ctrl.pop();
        }
    }
    ctrl.push(last);

    // 2) Мягкое сглаживание редких контрольных узлов с защитой от срезания горных мысов.
    let nc = ctrl.len();
    if nc >= 3 {
        let orig_h: Vec<f64> = ctrl.iter().map(|&p| sample_h(p)).collect();
        for _ in 0..3 {
            let prev = ctrl.clone();
            for k in 1..(nc - 1) {
                let ax = 0.5 * (prev[k - 1].0 + prev[k + 1].0);
                let ay = 0.5 * (prev[k - 1].1 + prev[k + 1].1);
                let cand = (
                    prev[k].0 + 0.35 * (ax - prev[k].0),
                    prev[k].1 + 0.35 * (ay - prev[k].1),
                );
                if sample_h(cand) <= orig_h[k] + 3.0 {
                    ctrl[k] = cand;
                } else {
                    ctrl[k] = (
                        prev[k].0 + 0.12 * (ax - prev[k].0),
                        prev[k].1 + 0.12 * (ay - prev[k].1),
                    );
                }
            }
        }
    }

    // 3) Центростремительный сплайн Catmull-Rom (alpha=0.5) без петель и изломов.
    let eval_cr = |p0: (f64, f64), p1: (f64, f64), p2: (f64, f64), p3: (f64, f64), t_norm: f64| -> (f64, f64) {
        let dist_a = |a: (f64, f64), b: (f64, f64)| -> f64 {
            ((b.0 - a.0).powi(2) + (b.1 - a.1).powi(2)).powf(0.25).max(1e-4)
        };
        let t0 = 0.0;
        let t1 = t0 + dist_a(p0, p1);
        let t2 = t1 + dist_a(p1, p2);
        let t3 = t2 + dist_a(p2, p3);
        let t = t1 + (t2 - t1) * t_norm;
        let lerp2 = |a: (f64, f64), b: (f64, f64), ta: f64, tb: f64| -> (f64, f64) {
            let w = if (tb - ta).abs() < 1e-9 { 0.0 } else { (t - ta) / (tb - ta) };
            (a.0 + (b.0 - a.0) * w, a.1 + (b.1 - a.1) * w)
        };
        let a1 = lerp2(p0, p1, t0, t1);
        let a2 = lerp2(p1, p2, t1, t2);
        let a3 = lerp2(p2, p3, t2, t3);
        let b1 = lerp2(a1, a2, t0, t2);
        let b2 = lerp2(a2, a3, t1, t3);
        lerp2(b1, b2, t1, t2)
    };

    let mut dense = Vec::new();
    let clamp_c = |idx: isize| -> usize { idx.clamp(0, (nc - 1) as isize) as usize };
    for k in 0..(nc - 1) {
        let p0 = ctrl[clamp_c(k as isize - 1)];
        let p1 = ctrl[k];
        let p2 = ctrl[k + 1];
        let p3 = ctrl[clamp_c(k as isize + 2)];
        let seg_len = ((p2.0 - p1.0).powi(2) + (p2.1 - p1.1).powi(2)).sqrt();
        let steps = ((seg_len / 0.4).ceil() as usize).max(2);
        for s in 0..steps {
            let u = s as f64 / steps as f64;
            let (cx, cy) = eval_cr(p0, p1, p2, p3, u);
            dense.push((cx.clamp(0.5, GRID as f64 - 0.5), cy.clamp(0.5, GRID as f64 - 0.5)));
        }
    }
    dense.push(ctrl[nc - 1]);
    dense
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
    let depth = (level - bed).clamp(0.8, 7.0);
    let depth_t = (depth - 0.8) / 6.2;
    let c = if is_sea {
        mix([48.0, 154.0, 242.0], [16.0, 78.0, 178.0], depth_t)
    } else {
        match kind {
            SurfaceKind::River => match flow {
                FlowClass::FallTop | FlowClass::Plunge => [124.0, 220.0, 255.0],
                FlowClass::Rapid => mix([68.0, 186.0, 252.0], [28.0, 122.0, 218.0], depth_t),
                _ => mix([54.0, 162.0, 245.0], [16.0, 78.0, 178.0], depth_t),
            },
            SurfaceKind::Swamp => [58.0, 128.0, 118.0],
            _ => mix([42.0, 128.0, 218.0], [18.0, 68.0, 152.0], depth_t),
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
    Dry,
    Old,
    Naive3D,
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
                Panel::Dry => {}
                Panel::Old => {
                    if old[idx].overlay {
                        rgb = old_water_color(&old[idx]);
                    }
                }
                Panel::Naive3D => {
                    if old[idx].overlay {
                        let lvl = if old[idx].fresh { f64::from(old[idx].level) } else { SEA_LEVEL };
                        if heights[idx] < lvl + 0.5 {
                            rgb = old_water_color(&old[idx]);
                        }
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


struct RoutedRiver {
    pts: Vec<(f64, f64)>,
    levels: Vec<f64>,
    half_blocks: Vec<f64>,
    discharge: f64,
}

#[allow(clippy::too_many_arguments)]
fn carve_river_lakes(
    heights: &[f64],
    rivers: &[RoutedRiver],
    xmin: f64,
    zmin: f64,
    water: &mut [f64],
    bed: &mut [f64],
    new_kind: &mut [SurfaceKind],
    new_flow: &mut [FlowClass],
    valley_target: &mut [f64],
    valley_weight: &mut [f64],
) -> (usize, usize) {
    let n = GRID * GRID;

    // Precompute cumulative arc-length (in cells) for each river
    let river_arcs: Vec<Vec<f64>> = rivers
        .iter()
        .map(|r| {
            let mut arc = vec![0.0_f64; r.pts.len()];
            for i in 1..r.pts.len() {
                let dx = r.pts[i].0 - r.pts[i - 1].0;
                let dy = r.pts[i].1 - r.pts[i - 1].1;
                arc[i] = arc[i - 1] + (dx * dx + dy * dy).sqrt();
            }
            arc
        })
        .collect();

    let find_by_arc = |arc: &[f64], target: f64| -> usize {
        match arc.binary_search_by(|v| v.partial_cmp(&target).unwrap_or(std::cmp::Ordering::Equal)) {
            Ok(i) => i,
            Err(i) => i.min(arc.len().saturating_sub(1)),
        }
    };

    struct Cand {
        ri: usize,
        k_mid: usize,
        k_in: usize,
        k_out: usize,
        px: f64,
        py: f64,
        score: f64,
    }
    let mut cands: Vec<Cand> = Vec::new();
    for (ri, r) in rivers.iter().enumerate() {
        let arc = &river_arcs[ri];
        let total_len = *arc.last().unwrap_or(&0.0);
        if total_len < 95.0 || r.discharge < 150.0 {
            continue;
        }
        let half_len_cells = (26.0 + r.half_blocks[r.pts.len() / 2] * 0.8).clamp(26.0, 38.0);
        let mut s = half_len_cells + 12.0;
        while s + half_len_cells + 12.0 < total_len {
            let k = find_by_arc(arc, s);
            let k_in = find_by_arc(arc, s - half_len_cells);
            let k_out = find_by_arc(arc, s + half_len_cells);
            let k_chk0 = find_by_arc(arc, (s - half_len_cells - 10.0).max(0.0));
            let k_chk1 = find_by_arc(arc, (s + half_len_cells + 10.0).min(total_len));
            let (px, py) = r.pts[k];
            let lvl = r.levels[k];
            if px >= 48.0
                && px <= (GRID as f64) - 48.0
                && py >= 48.0
                && py <= (GRID as f64) - 48.0
                && r.levels[k_out] >= SEA_LEVEL + 1.5
            {
                let drop = (r.levels[k_chk0] - r.levels[k_chk1]).max(0.0);
                let dist_b = (arc[k_chk1] - arc[k_chk0]).max(10.0) * CELL_BLOCKS;
                let slope = drop / dist_b;
                // Reject waterfalls / steep rapids: max drop over any 12-cell (~24-block) window <= 2.0 blocks
                let mut max_local_drop = 0.0_f64;
                let mut sw = arc[k_chk0];
                while sw + 12.0 <= arc[k_chk1] {
                    let j0 = find_by_arc(arc, sw);
                    let j1 = find_by_arc(arc, sw + 12.0);
                    max_local_drop = max_local_drop.max((r.levels[j0] - r.levels[j1]).max(0.0));
                    sw += 4.0;
                }
                if slope <= 0.035 && drop <= 4.0 && max_local_drop <= 2.0 {
                    let lake_lvl = r.levels[k_out];
                    let ix0 = px.round() as i32;
                    let iy0 = py.round() as i32;
                    let rad = 24i32;
                    let mut total = 0usize;
                    let mut below = 0usize;
                    let mut gentle = 0usize;
                    let mut ocean = 0usize;
                    for oy in (-rad..=rad).step_by(2) {
                        let gy = iy0 + oy;
                        if gy < 0 || gy >= GRID as i32 {
                            continue;
                        }
                        for ox in (-rad..=rad).step_by(2) {
                            if ox * ox + oy * oy > rad * rad {
                                continue;
                            }
                            let gx = ix0 + ox;
                            if gx < 0 || gx >= GRID as i32 {
                                continue;
                            }
                            let idx = (gy as usize) * GRID + (gx as usize);
                            total += 1;
                            let h = heights[idx];
                            if h < SEA_LEVEL {
                                ocean += 1;
                            } else if !water[idx].is_finite() && h < lake_lvl - 0.5 {
                                below += 1;
                            } else if h >= lake_lvl - 0.5 && h <= lake_lvl + 10.0 {
                                gentle += 1;
                            }
                        }
                    }
                    if total > 0 && ocean == 0 {
                        let below_f = below as f64 / total as f64;
                        let gentle_f = gentle as f64 / total as f64;
                        if below_f <= 0.18 && gentle_f >= 0.25 {
                            let score = gentle_f * 2.2
                                + (0.025 - slope) * 30.0
                                + r.discharge.ln().max(0.0) * 0.40
                                - below_f * 6.0;
                            cands.push(Cand { ri, k_mid: k, k_in, k_out, px, py, score });
                        }
                    }
                }
            }
            s += 10.0;
        }
    }

    cands.sort_by(|a, b| b.score.partial_cmp(&a.score).unwrap_or(std::cmp::Ordering::Equal));

    let mut chosen: Vec<(f64, f64)> = Vec::new();
    let mut lakes_created = 0usize;
    let mut total_cells = 0usize;

    for cand in &cands {
        if lakes_created >= 2 {
            break;
        }
        if chosen.iter().any(|&(cx, cy)| {
            let dx = cand.px - cx;
            let dy = cand.py - cy;
            dx * dx + dy * dy < 160.0 * 160.0
        }) {
            continue;
        }
        let r = &rivers[cand.ri];
        let arc = &river_arcs[cand.ri];
        let k_in = cand.k_in;
        let k_out = cand.k_out;
        let arc_in = arc[k_in];
        let arc_span = (arc[k_out] - arc_in).max(1.0);
        let lake_lvl = r.levels[k_out];
        if lake_lvl <= SEA_LEVEL + 1.5 {
            continue;
        }
        // Elongated proportions: half-width ~12..19 cells vs total length ~52..76 cells (~2.0-2.5x longer than wide)
        let base_w = (12.0 + r.half_blocks[cand.k_mid] * 0.45).clamp(12.0, 19.0);

        let mut min_x = GRID as i32;
        let mut max_x = 0i32;
        let mut min_y = GRID as i32;
        let mut max_y = 0i32;
        for k in k_in..=k_out {
            let (sx, sy) = r.pts[k];
            min_x = min_x.min(sx.floor() as i32);
            max_x = max_x.max(sx.ceil() as i32);
            min_y = min_y.min(sy.floor() as i32);
            max_y = max_y.max(sy.ceil() as i32);
        }
        let pad = (base_w * 1.6).ceil() as i32 + 6;
        let bx0 = (min_x - pad).max(2);
        let bx1 = (max_x + pad).min(GRID as i32 - 3);
        let by0 = (min_y - pad).max(2);
        let by1 = (max_y + pad).min(GRID as i32 - 3);

        let mut cand_lake = vec![false; n];
        let mut spine_seed = None;
        for gy in by0..=by1 {
            for gx in bx0..=bx1 {
                let idx = (gy as usize) * GRID + (gx as usize);
                if heights[idx] < SEA_LEVEL {
                    continue;
                }
                let fx = gx as f64 + 0.5;
                let fy = gy as f64 + 0.5;
                let mut best_d2 = f64::INFINITY;
                let mut best_k = k_in;
                // Subsample spine by 2 for speed (points are ~0.3 cells apart)
                let mut k = k_in;
                while k <= k_out {
                    let dx = fx - r.pts[k].0;
                    let dy = fy - r.pts[k].1;
                    let d2 = dx * dx + dy * dy;
                    if d2 < best_d2 {
                        best_d2 = d2;
                        best_k = k;
                    }
                    k += 2;
                }
                let d_spine = best_d2.sqrt();
                let t = ((arc[best_k] - arc_in) / arc_span).clamp(0.0, 1.0);
                // Smooth tapered ends merging naturally into inflow/outflow river
                let bell = (std::f64::consts::PI * t).sin().max(0.0).powf(0.85);
                let wx = xmin + fx * CELL_BLOCKS;
                let wz = zmin + fy * CELL_BLOCKS;
                let n1 = value_noise_2d(wx + 137.0, wz - 291.0, 52.0);
                let n2 = value_noise_2d(wx - 513.0, wz + 89.0, 22.0);
                let noise_f = (1.0 + 0.34 * n1 + 0.14 * n2).clamp(0.50, 1.50);
                let dh = heights[idx] - lake_lvl;
                let terrain_f = if dh <= 3.0 {
                    1.22
                } else {
                    (1.0 - (dh - 3.0) / 16.0).clamp(0.32, 1.15)
                };
                let r_river = r.half_blocks[best_k] / CELL_BLOCKS + 0.8;
                let r_eff = (base_w * bell * noise_f * terrain_f).max(r_river);
                if d_spine <= r_eff {
                    cand_lake[idx] = true;
                    if best_k.abs_diff(cand.k_mid) <= 3 && d_spine <= 1.5 {
                        spine_seed = Some(idx);
                    }
                }
            }
        }

        let mut changed = true;
        while changed {
            changed = false;
            for gy in by0..=by1 {
                for gx in bx0..=bx1 {
                    let idx = (gy as usize) * GRID + (gx as usize);
                    if !cand_lake[idx] {
                        continue;
                    }
                    'nb: for dy in -1_i32..=1 {
                        for dx in -1_i32..=1 {
                            if dx == 0 && dy == 0 {
                                continue;
                            }
                            let nx = gx + dx;
                            let ny = gy + dy;
                            if nx <= 1 || ny <= 1 || nx >= GRID as i32 - 2 || ny >= GRID as i32 - 2 {
                                cand_lake[idx] = false;
                                changed = true;
                                break 'nb;
                            }
                            let nidx = (ny as usize) * GRID + (nx as usize);
                            if cand_lake[nidx] {
                                continue;
                            }
                            if water[nidx].is_finite() {
                                if water[nidx] < lake_lvl - 1.8 {
                                    cand_lake[idx] = false;
                                    changed = true;
                                    break 'nb;
                                }
                            } else if heights[nidx] < SEA_LEVEL || heights[nidx] < lake_lvl - 0.5 {
                                cand_lake[idx] = false;
                                changed = true;
                                break 'nb;
                            }
                        }
                    }
                }
            }
        }

        let seed_idx = match spine_seed {
            Some(s) if cand_lake[s] => s,
            _ => {
                let mut found = None;
                for k in k_in..=k_out {
                    let gx = r.pts[k].0.floor().clamp(0.0, (GRID - 1) as f64) as usize;
                    let gy = r.pts[k].1.floor().clamp(0.0, (GRID - 1) as f64) as usize;
                    let idx = gy * GRID + gx;
                    if cand_lake[idx] {
                        found = Some(idx);
                        break;
                    }
                }
                match found {
                    Some(s) => s,
                    None => continue,
                }
            }
        };

        let mut comp = Vec::new();
        let mut vis = vec![false; n];
        comp.push(seed_idx);
        vis[seed_idx] = true;
        let mut head = 0;
        while head < comp.len() {
            let cur = comp[head];
            head += 1;
            let cx = (cur % GRID) as i32;
            let cy = (cur / GRID) as i32;
            for (dx, dy) in [(-1, 0), (1, 0), (0, -1), (0, 1)] {
                let nx = cx + dx;
                let ny = cy + dy;
                if nx < 0 || ny < 0 || nx >= GRID as i32 || ny >= GRID as i32 {
                    continue;
                }
                let nidx = (ny as usize) * GRID + (nx as usize);
                if cand_lake[nidx] && !vis[nidx] {
                    vis[nidx] = true;
                    comp.push(nidx);
                }
            }
        }

        if comp.len() < 600 {
            continue;
        }

        let mut in_lake = vec![false; n];
        for &c in &comp {
            in_lake[c] = true;
        }
        let mut shore_dist = vec![u32::MAX; n];
        let mut sbfs = Vec::new();
        let mut halo_dist = vec![u32::MAX; n];
        let mut hbfs = Vec::new();
        for &c in &comp {
            let ix = (c % GRID) as i32;
            let iy = (c / GRID) as i32;
            let mut is_shore = false;
            for (dx, dy) in [(-1, 0), (1, 0), (0, -1), (0, 1)] {
                let nx = ix + dx;
                let ny = iy + dy;
                if nx < 0 || ny < 0 || nx >= GRID as i32 || ny >= GRID as i32 {
                    is_shore = true;
                    continue;
                }
                let nidx = (ny as usize) * GRID + (nx as usize);
                if !in_lake[nidx] && !water[nidx].is_finite() {
                    is_shore = true;
                    if halo_dist[nidx] > 1 && heights[nidx] >= SEA_LEVEL {
                        halo_dist[nidx] = 1;
                        hbfs.push(nidx);
                    }
                }
            }
            if is_shore {
                shore_dist[c] = 0;
                sbfs.push(c);
            }
        }
        let mut sh = 0;
        while sh < sbfs.len() {
            let cur = sbfs[sh];
            sh += 1;
            let cd = shore_dist[cur];
            let ix = (cur % GRID) as i32;
            let iy = (cur / GRID) as i32;
            for (dx, dy) in [(-1, 0), (1, 0), (0, -1), (0, 1)] {
                let nx = ix + dx;
                let ny = iy + dy;
                if nx < 0 || ny < 0 || nx >= GRID as i32 || ny >= GRID as i32 {
                    continue;
                }
                let nidx = (ny as usize) * GRID + (nx as usize);
                if in_lake[nidx] && shore_dist[nidx] > cd + 1 {
                    shore_dist[nidx] = cd + 1;
                    sbfs.push(nidx);
                }
            }
        }

        for &c in &comp {
            let sd = if shore_dist[c] == u32::MAX { 0 } else { shore_dist[c] };
            let target_depth = (1.2 + 0.50 * (sd as f64)).min(7.0);
            let target_bed = (lake_lvl - target_depth).min(heights[c]);
            water[c] = lake_lvl;
            bed[c] = bed[c].min(target_bed);
            new_kind[c] = SurfaceKind::Lake;
            new_flow[c] = FlowClass::Calm;
        }

        let mut hh = 0;
        while hh < hbfs.len() {
            let cur = hbfs[hh];
            hh += 1;
            let cd = halo_dist[cur];
            if cd >= 8 {
                continue;
            }
            let ix = (cur % GRID) as i32;
            let iy = (cur / GRID) as i32;
            for (dx, dy) in [(-1, 0), (1, 0), (0, -1), (0, 1)] {
                let nx = ix + dx;
                let ny = iy + dy;
                if nx < 0 || ny < 0 || nx >= GRID as i32 || ny >= GRID as i32 {
                    continue;
                }
                let nidx = (ny as usize) * GRID + (nx as usize);
                if !in_lake[nidx] && !water[nidx].is_finite() && heights[nidx] >= SEA_LEVEL && halo_dist[nidx] > cd + 1 {
                    halo_dist[nidx] = cd + 1;
                    hbfs.push(nidx);
                }
            }
        }
        for &c in &hbfs {
            let cd = halo_dist[c] as f64;
            let t = ((cd - 1.0) / 7.0).clamp(0.0, 1.0);
            let s = t * t * (3.0 - 2.0 * t);
            let w = (1.0 - s).powf(2.2);
            let tgt = lake_lvl + 0.9 + cd * CELL_BLOCKS * 0.60;
            if w > valley_weight[c] {
                valley_weight[c] = w;
                valley_target[c] = tgt;
            }
        }

        chosen.push((cand.px, cand.py));
        lakes_created += 1;
        total_cells += comp.len();
    }

    (lakes_created, total_cells)
}

struct LakeStats {
    flow_through_count: usize,
    karst_count: usize,
    mountain_count: usize,
    lake_cells: usize,
    basins_total: usize,
    basins_rejected: usize,
    time_ms: f64,
}

fn fill_3d_depressions(heights: &[f64]) -> (Vec<f64>, Vec<bool>) {
    let n = GRID * GRID;
    let mut is_ocean = vec![false; n];
    {
        let mut vis = vec![false; n];
        let mut q = Vec::new();
        for start in 0..n {
            if vis[start] || heights[start] >= SEA_LEVEL {
                continue;
            }
            q.clear();
            q.push(start);
            vis[start] = true;
            let mut head = 0;
            while head < q.len() {
                let cur = q[head];
                head += 1;
                let cx = (cur % GRID) as i32;
                let cy = (cur / GRID) as i32;
                for (dx, dy) in [(-1, 0), (1, 0), (0, -1), (0, 1)] {
                    let nx = cx + dx;
                    let ny = cy + dy;
                    if nx < 0 || ny < 0 || nx >= GRID as i32 || ny >= GRID as i32 {
                        continue;
                    }
                    let nidx = (ny as usize) * GRID + nx as usize;
                    if !vis[nidx] && heights[nidx] < SEA_LEVEL {
                        vis[nidx] = true;
                        q.push(nidx);
                    }
                }
            }
            if q.len() >= 200 {
                for &c in &q {
                    is_ocean[c] = true;
                }
            }
        }
    }

    let mut filled = heights.to_vec();
    let mut visited = vec![false; n];
    let mut heap: BinaryHeap<Reverse<(i64, usize)>> = BinaryHeap::new();

    for iy in 0..GRID {
        for ix in 0..GRID {
            let idx = iy * GRID + ix;
            let on_edge = ix == 0 || iy == 0 || ix + 1 == GRID || iy + 1 == GRID;
            if on_edge || is_ocean[idx] {
                let h = if is_ocean[idx] {
                    heights[idx].max(SEA_LEVEL)
                } else {
                    heights[idx]
                };
                filled[idx] = h;
                visited[idx] = true;
                heap.push(Reverse(((h * 1000.0).round() as i64, idx)));
            }
        }
    }

    while let Some(Reverse((_, cur))) = heap.pop() {
        let cur_h = filled[cur];
        let cx = (cur % GRID) as i32;
        let cy = (cur / GRID) as i32;
        for dy in -1_i32..=1 {
            for dx in -1_i32..=1 {
                if dx == 0 && dy == 0 {
                    continue;
                }
                let nx = cx + dx;
                let ny = cy + dy;
                if nx < 0 || ny < 0 || nx >= GRID as i32 || ny >= GRID as i32 {
                    continue;
                }
                let nidx = (ny as usize) * GRID + nx as usize;
                if visited[nidx] {
                    continue;
                }
                visited[nidx] = true;
                let nh = heights[nidx].max(cur_h);
                filled[nidx] = nh;
                heap.push(Reverse(((nh * 1000.0).round() as i64, nidx)));
            }
        }
    }

    (filled, is_ocean)
}

#[allow(clippy::too_many_arguments)]
fn build_3d_lakes(
    heights: &[f64],
    reaches: &[ReachAB],
    xmin: f64,
    zmin: f64,
    xmax: f64,
    zmax: f64,
    water: &mut [f64],
    bed: &mut [f64],
    new_kind: &mut [SurfaceKind],
    new_flow: &mut [FlowClass],
) -> LakeStats {
    let t0 = Instant::now();
    let n = GRID * GRID;
    let (filled, is_ocean) = fill_3d_depressions(heights);

    let on_border = |p: (f64, f64)| -> bool {
        (p.0 - xmin).abs() <= 10.0
            || (xmax - p.0).abs() <= 10.0
            || (p.1 - zmin).abs() <= 10.0
            || (zmax - p.1).abs() <= 10.0
    };
    let headwaters: Vec<(f64, f64)> = reaches
        .iter()
        .filter(|r| !on_border(r.a))
        .map(|r| r.a)
        .collect();

    let mut is_dep = vec![false; n];
    for idx in 0..n {
        if !is_ocean[idx] && filled[idx] > heights[idx] + 0.15 {
            is_dep[idx] = true;
        }
    }

    let mut vis = vec![false; n];
    let mut queue = Vec::new();
    let mut lake_level_grid = vec![f64::NAN; n];
    let mut karst_mask = vec![false; n];
    let mut flow_through_count = 0usize;
    let mut karst_count = 0usize;
    let mut mountain_count = 0usize;
    let mut basins_total = 0usize;
    let mut basins_rejected = 0usize;

    for start in 0..n {
        if vis[start] || !is_dep[start] {
            continue;
        }
        queue.clear();
        queue.push(start);
        vis[start] = true;
        let mut head = 0;
        let mut spill_level = filled[start];
        while head < queue.len() {
            let cur = queue[head];
            head += 1;
            spill_level = spill_level.min(filled[cur]);
            let cx = (cur % GRID) as i32;
            let cy = (cur / GRID) as i32;
            for (dx, dy) in [(-1, 0), (1, 0), (0, -1), (0, 1)] {
                let nx = cx + dx;
                let ny = cy + dy;
                if nx < 0 || ny < 0 || nx >= GRID as i32 || ny >= GRID as i32 {
                    continue;
                }
                let nidx = (ny as usize) * GRID + nx as usize;
                if !vis[nidx]
                    && is_dep[nidx]
                    && (filled[nidx] - filled[cur]).abs() <= 0.35
                {
                    vis[nidx] = true;
                    queue.push(nidx);
                }
            }
        }

        let size = queue.len();
        if size < 12 {
            continue;
        }
        basins_total += 1;

        let mut max_depth = 0.0_f64;
        let mut sum_depth = 0.0_f64;
        let mut touches_river = false;
        let mut river_min_level = f64::INFINITY;
        let mut has_karst_pit = false;
        let mut near_headwater = false;

        for &c in &queue {
            let d = (spill_level - heights[c]).max(0.0);
            max_depth = max_depth.max(d);
            sum_depth += d;
            if heights[c] < SEA_LEVEL {
                has_karst_pit = true;
            }
            let cx = (c % GRID) as i32;
            let cy = (c / GRID) as i32;
            if water[c].is_finite() {
                touches_river = true;
                river_min_level = river_min_level.min(water[c]);
            }
            for dy in -1_i32..=1 {
                for dx in -1_i32..=1 {
                    let nx = cx + dx;
                    let ny = cy + dy;
                    if nx < 0 || ny < 0 || nx >= GRID as i32 || ny >= GRID as i32 {
                        continue;
                    }
                    let nidx = (ny as usize) * GRID + nx as usize;
                    if water[nidx].is_finite() {
                        touches_river = true;
                        river_min_level = river_min_level.min(water[nidx]);
                    }
                }
            }
            if !near_headwater {
                let wx = xmin + (cx as f64 + 0.5) * CELL_BLOCKS;
                let wz = zmin + (cy as f64 + 0.5) * CELL_BLOCKS;
                for &(hx, hz) in &headwaters {
                    let dx = wx - hx;
                    let dz = wz - hz;
                    if dx * dx + dz * dz <= 24.0 * 24.0 {
                        near_headwater = true;
                        break;
                    }
                }
            }
        }
        let avg_depth = sum_depth / (size as f64);

        let mut is_river_karst = false;
        let _ = near_headwater;
        let chosen_level = if touches_river && has_karst_pit && size >= 45 && max_depth >= 4.5 {
            let lvl = spill_level.min(river_min_level + 0.25).max(SEA_LEVEL + 0.5);
            let sub_count = queue.iter().filter(|&&c| heights[c] < lvl - 0.05).count();
            if sub_count >= 35 {
                karst_count += 1;
                is_river_karst = true;
                Some(lvl)
            } else {
                None
            }
        } else if touches_river && size >= 400 && max_depth >= 2.2 {
            let lvl = spill_level.min(river_min_level + 0.25).max(SEA_LEVEL + 0.5);
            let sub_count = queue.iter().filter(|&&c| heights[c] < lvl - 0.05).count();
            if sub_count >= 300 {
                flow_through_count += 1;
                Some(lvl)
            } else {
                None
            }
        } else if !touches_river && size >= 620 && max_depth >= 3.5 && avg_depth >= 1.25 {
            mountain_count += 1;
            Some(spill_level.max(SEA_LEVEL + 0.5))
        } else {
            None
        };

        if let Some(lvl) = chosen_level {
            for &c in &queue {
                if heights[c] < lvl - 0.05 {
                    lake_level_grid[c] = lvl;
                    if is_river_karst {
                        karst_mask[c] = true;
                    }
                }
            }
        } else {
            basins_rejected += 1;
        }
    }

    let mut changed = true;
    while changed {
        changed = false;
        for idx in 0..n {
            let lvl = lake_level_grid[idx];
            if !lvl.is_finite() {
                continue;
            }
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
                        lake_level_grid[idx] = f64::NAN;
                        changed = true;
                        break 'nb;
                    }
                    let nidx = (ny as usize) * GRID + nx as usize;
                    if !lake_level_grid[nidx].is_finite()
                        && !water[nidx].is_finite()
                        && heights[nidx] >= SEA_LEVEL
                        && heights[nidx] < lvl - 0.5
                    {
                        lake_level_grid[idx] = f64::NAN;
                        changed = true;
                        break 'nb;
                    }
                }
            }
        }
    }

    // Remove tiny residual lake fragments (< 14 cells) left after leak trimming
    {
        let mut pvis = vec![false; n];
        let mut pcomp = Vec::new();
        for start in 0..n {
            if pvis[start] || !lake_level_grid[start].is_finite() {
                continue;
            }
            pcomp.clear();
            pcomp.push(start);
            pvis[start] = true;
            let mut h = 0;
            while h < pcomp.len() {
                let cur = pcomp[h];
                h += 1;
                let cx = (cur % GRID) as i32;
                let cy = (cur / GRID) as i32;
                for (dx, dy) in [(-1, 0), (1, 0), (0, -1), (0, 1)] {
                    let nx = cx + dx;
                    let ny = cy + dy;
                    if nx < 0 || ny < 0 || nx >= GRID as i32 || ny >= GRID as i32 {
                        continue;
                    }
                    let nidx = (ny as usize) * GRID + nx as usize;
                    if !pvis[nidx] && lake_level_grid[nidx].is_finite() {
                        pvis[nidx] = true;
                        pcomp.push(nidx);
                    }
                }
            }
            let is_k = pcomp.iter().any(|&c| karst_mask[c]);
            let min_keep = if is_k { 35 } else { 380 };
            if pcomp.len() < min_keep {
                for &c in &pcomp {
                    lake_level_grid[c] = f64::NAN;
                }
            }
        }
    }

    let mut shore_dist = vec![u32::MAX; n];
    let mut bfs = Vec::new();
    for idx in 0..n {
        if !lake_level_grid[idx].is_finite() {
            continue;
        }
        let ix = (idx % GRID) as i32;
        let iy = (idx / GRID) as i32;
        let mut is_shore = false;
        for (dx, dy) in [(-1, 0), (1, 0), (0, -1), (0, 1)] {
            let nx = ix + dx;
            let ny = iy + dy;
            if nx < 0 || ny < 0 || nx >= GRID as i32 || ny >= GRID as i32 {
                is_shore = true;
                break;
            }
            let nidx = (ny as usize) * GRID + nx as usize;
            if !lake_level_grid[nidx].is_finite() && !water[nidx].is_finite() {
                is_shore = true;
                break;
            }
        }
        if is_shore {
            shore_dist[idx] = 0;
            bfs.push(idx);
        }
    }
    let mut head = 0;
    while head < bfs.len() {
        let cur = bfs[head];
        head += 1;
        let cd = shore_dist[cur];
        let ix = (cur % GRID) as i32;
        let iy = (cur / GRID) as i32;
        for (dx, dy) in [(-1, 0), (1, 0), (0, -1), (0, 1)] {
            let nx = ix + dx;
            let ny = iy + dy;
            if nx < 0 || ny < 0 || nx >= GRID as i32 || ny >= GRID as i32 {
                continue;
            }
            let nidx = (ny as usize) * GRID + nx as usize;
            if lake_level_grid[nidx].is_finite() && shore_dist[nidx] > cd + 1 {
                shore_dist[nidx] = cd + 1;
                bfs.push(nidx);
            }
        }
    }

    let mut lake_cells = 0usize;
    for idx in 0..n {
        let lvl = lake_level_grid[idx];
        if !lvl.is_finite() {
            continue;
        }
        let sd = if shore_dist[idx] == u32::MAX { 0 } else { shore_dist[idx] };
        let target_depth = (1.0 + 0.55 * (sd as f64)).min(6.0);
        let target_bed = (lvl - target_depth).min(heights[idx]);
        if target_bed < bed[idx] {
            bed[idx] = target_bed;
        }
        if !water[idx].is_finite() {
            water[idx] = lvl;
            new_kind[idx] = SurfaceKind::Lake;
            new_flow[idx] = FlowClass::Calm;
        } else {
            water[idx] = water[idx].min(lvl);
            new_kind[idx] = SurfaceKind::Lake;
            new_flow[idx] = FlowClass::Calm;
        }
        lake_cells += 1;
    }

    LakeStats {
        flow_through_count,
        karst_count,
        mountain_count,
        lake_cells,
        basins_total,
        basins_rejected,
        time_ms: t0.elapsed().as_secs_f64() * 1000.0,
    }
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
    let g = Generator::new(SEED, Mode::Gameplay, GenVersion::V1DevW2)
        .map_err(|e| format!("generator: {e}"))?;
    println!(
        "[{region}] seed={SEED} mode=gameplay version=v1-dev-w2 center=({cx},{cz}) 1024x1024 blocks, 1 px = 2 blocks"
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
    let routing_heights = compute_smooth_heights(&heights, 11);
    let smooth_heights = compute_smooth_heights(&heights, 14);
    let mut water = vec![f64::NAN; n];
    let mut new_kind = vec![SurfaceKind::Land; n];
    let mut new_flow = vec![FlowClass::Calm; n];
    let mut is_path = vec![false; n];
    let mut river_next = vec![-1_i32; n];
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
    let _wp = &g.params().water;
    // Поле минимального расстояния до оси внутри одной реки (убирает «чешуйки» и «шары»).
    let mut reach_mark = vec![0u32; n];
    let mut reach_best_d = vec![f64::INFINITY; n];
    let mut reach_lvl = vec![0.0_f64; n];
    let mut reach_depth = vec![0.0_f64; n];
    let mut reach_flow = vec![FlowClass::Calm; n];
    let mut reach_touched: Vec<usize> = Vec::new();

    let xmax = cx + HALF;
    let zmax = cz + HALF;
    let on_border = |p: (f64, f64)| -> bool {
        (p.0 - xmin).abs() <= 10.0
            || (xmax - p.0).abs() <= 10.0
            || (p.1 - zmin).abs() <= 10.0
            || (zmax - p.1).abs() <= 10.0
    };
    let mut snapped_tributaries = 0usize;
    let mut rapid_cells_total = 0usize;
    let mut fall_cells_total = 0usize;
    let mut routed_rivers: Vec<RoutedRiver> = Vec::new();

    for (ri, reach) in reaches.iter().enumerate() {
        let mark_id = (ri as u32) + 1;
        let a_border = on_border(reach.a);
        let b_border = on_border(reach.b);
        let is_headwater = !a_border;
        match find_path(
            &routing_heights,
            &smooth_heights,
            &is_path,
            reach.a,
            reach.b,
            a_border,
            b_border,
            &reach.guide_pts,
            cx,
            cz,
        ) {
            Ok(pr) => {
                let end_idx = *pr.cells.last().unwrap() as usize;
                let mut cells_for_smooth = pr.cells.clone();
                let orig_cells_len = cells_for_smooth.len();
                let mut tail_end_idx = end_idx;
                let joined_river = is_path[end_idx] && water[end_idx].is_finite();
                if joined_river {
                    let mut cur_c = end_idx;
                    for _ in 0..14 {
                        let nxt = river_next[cur_c];
                        if nxt < 0 || nxt as usize == cur_c {
                            break;
                        }
                        let nu = nxt as usize;
                        if cells_for_smooth.iter().rev().take(18).any(|&c| c as usize == nu) {
                            break;
                        }
                        cells_for_smooth.push(nu as u32);
                        cur_c = nu;
                        tail_end_idx = nu;
                    }
                }
                let snapped_level = if joined_river && water[tail_end_idx].is_finite() {
                    snapped_tributaries += 1;
                    Some(water[tail_end_idx])
                } else {
                    None
                };
                lines_routed += 1;
                path_time_total += pr.time_ms;
                if pr.time_ms > path_time_max {
                    path_time_max = pr.time_ms;
                }
                path_cells_total += pr.cells.len();
                let smooth_pts = smooth_centerline(&cells_for_smooth, &routing_heights);
                let m = smooth_pts.len();
                let orig_m = (((m as f64) * (orig_cells_len as f64))
                    / (cells_for_smooth.len().max(1) as f64))
                    .round()
                    .max(2.0) as usize;
                let mut infos = Vec::with_capacity(m);
                let mut raw_levels = Vec::with_capacity(m);
                let mut running_half = 0.75_f64;
                let mut running_depth = 1.0_f64;
                for (k_pt, &(px_c, py_c)) in smooth_pts.iter().enumerate() {
                    let wx = xmin + px_c * CELL_BLOCKS;
                    let wz = zmin + py_c * CELL_BLOCKS;
                    let u = (k_pt as f64 / (orig_m.saturating_sub(1).max(1) as f64)).min(1.0);
                    let (q_here, half_raw, depth_raw) = sample_guide_profile_by_progress(reach, u);
                    running_half = running_half.max(half_raw.clamp(0.75, 18.0));
                    running_depth = running_depth.max(depth_raw.clamp(1.0, 5.5));
                    let half_b = running_half;
                    let depth_b = running_depth;
                    let mut info = station_info(&g, wx, wz, q_here);
                    info.half_blocks = half_b;
                    info.core_blocks = half_b * 2.0;
                    info.depth_blocks = depth_b;
                    info.braided = false;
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
                // Мягкое треугольное сглаживание ширины и глубины (без размазывания естественного роста).
                let raw_half: Vec<f64> = infos.iter().map(|i| i.half_blocks).collect();
                let raw_depth: Vec<f64> = infos.iter().map(|i| i.depth_blocks).collect();
                let win = 12usize;
                for k in 0..m {
                    let lo = k.saturating_sub(win);
                    let hi = (k + win).min(m - 1);
                    let mut wsum = 0.0_f64;
                    let mut sh = 0.0_f64;
                    let mut sd = 0.0_f64;
                    for j in lo..=hi {
                        let w = 1.0 - (k.abs_diff(j) as f64) / ((win + 1) as f64);
                        wsum += w;
                        sh += raw_half[j] * w;
                        sd += raw_depth[j] * w;
                    }
                    let mut h_smooth = sh / wsum;
                    let mut d_smooth = sd / wsum;
                    // Плавный заострённый кончик истока (дополняет естественный рост W2).
                    if is_headwater && k < 14 {
                        let t = (k as f64 / 14.0).clamp(0.0, 1.0);
                        let s = t * t * (3.0 - 2.0 * t);
                        h_smooth *= 0.55 + 0.45 * s;
                        d_smooth *= 0.65 + 0.35 * s;
                    }
                    infos[k].half_blocks = h_smooth.max(0.75);
                    infos[k].core_blocks = infos[k].half_blocks * 2.0;
                    infos[k].depth_blocks = d_smooth.max(1.0);
                }
                let mut levels = vec![0.0_f64; m];
                let mut running = f64::INFINITY;
                for k in 0..m {
                    let near_join = k + 10 >= m;
                    let r_lvl = if near_join {
                        if let Some(sl) = snapped_level {
                            raw_levels[k].max(sl)
                        } else {
                            raw_levels[k]
                        }
                    } else {
                        raw_levels[k]
                    };
                    running = running.min(r_lvl);
                    levels[k] = running;
                }
                for _ in 0..12 {
                    let prev = levels.clone();
                    for k in 1..(m.saturating_sub(1)) {
                        let avg = 0.25 * prev[k - 1] + 0.5 * prev[k] + 0.25 * prev[k + 1];
                        let near_join = k + 10 >= m;
                        let cap = if near_join {
                            if let Some(sl) = snapped_level {
                                raw_levels[k].max(sl)
                            } else {
                                raw_levels[k]
                            }
                        } else {
                            raw_levels[k]
                        };
                        levels[k] = avg.min(prev[k - 1]).min(cap).max(prev[k + 1]);
                    }
                }
                // Живые перепады по реальному 3D-уклону: пороги, перекаты и водопады.
                for k in 0..m {
                    let k0 = k.saturating_sub(4);
                    let k1 = (k + 4).min(m - 1);
                    let dx = (smooth_pts[k1].0 - smooth_pts[k0].0) * CELL_BLOCKS;
                    let dy = (smooth_pts[k1].1 - smooth_pts[k0].1) * CELL_BLOCKS;
                    let dist_b = (dx * dx + dy * dy).sqrt().max(2.0);
                    let slope_here = (levels[k0] - levels[k1]) / dist_b;
                    if slope_here >= 0.26 {
                        infos[k].flow = FlowClass::FallTop;
                        fall_cells_total += 1;
                    } else if slope_here >= 0.11 {
                        infos[k].flow = FlowClass::Rapid;
                        rapid_cells_total += 1;
                    } else {
                        infos[k].flow = FlowClass::Calm;
                    }
                }
                for k in 0..m.saturating_sub(1) {
                    if levels[k] + 1e-9 < levels[k + 1] {
                        monotonic_ok = false;
                    }
                }
                if m >= 52 {
                    routed_rivers.push(RoutedRiver {
                        pts: smooth_pts.clone(),
                        levels: levels.clone(),
                        half_blocks: infos.iter().map(|i| i.half_blocks).collect(),
                        discharge: reach.discharge,
                    });
                }
                // 1) Русло: считаем строго минимальное нормированное расстояние до оси
                // (идеально гладкий профиль дна без полукруглых чешуек и шаров).
                reach_touched.clear();
                for k in 0..m {
                    let (px_c, py_c) = smooth_pts[k];
                    let lvl = levels[k];
                    let info = infos[k];
                    let ix_c = px_c.floor() as i32;
                    let iy_c = py_c.floor() as i32;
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
                            if reach_mark[idx] != mark_id {
                                reach_mark[idx] = mark_id;
                                reach_best_d[idx] = d_norm;
                                reach_lvl[idx] = lvl;
                                reach_depth[idx] = info.depth_blocks;
                                reach_flow[idx] = info.flow;
                                reach_touched.push(idx);
                            } else if d_norm < reach_best_d[idx] {
                                reach_best_d[idx] = d_norm;
                                reach_lvl[idx] = lvl;
                                reach_depth[idx] = info.depth_blocks;
                                reach_flow[idx] = info.flow;
                            }
                        }
                    }
                }
                for &idx in &reach_touched {
                    let d_norm = reach_best_d[idx];
                    let lvl = reach_lvl[idx];
                    let profile = 0.20 + 0.80 * (1.0 - d_norm * d_norm);
                    let depth_here = (reach_depth[idx] * profile).max(1.0);
                    let target_bed = lvl - depth_here.min(10.0);
                    let cur = water[idx];
                    if !cur.is_finite() {
                        water[idx] = lvl;
                        bed[idx] = bed[idx].min(target_bed);
                        new_kind[idx] = SurfaceKind::River;
                        new_flow[idx] = reach_flow[idx];
                    } else {
                        // Плавное слияние: не рисуем «шар» торцом притока поверх главной реки.
                        let merged_lvl = cur.max(lvl);
                        let existing_depth = (cur - bed[idx]).max(1.0);
                        let merged_depth = existing_depth.max(depth_here);
                        water[idx] = merged_lvl;
                        bed[idx] = merged_lvl - merged_depth.min(10.0);
                    }
                    is_path[idx] = true;
                    if heights[idx] > lvl + 0.25 && d_norm <= 0.85 {
                        carve_events += 1;
                    }
                }
                for k in 0..m {
                    let (px_c, py_c) = smooth_pts[k];
                    let lvl = levels[k];
                    let info = infos[k];
                    let ix_c = px_c.floor() as i32;
                    let iy_c = py_c.floor() as i32;
                    let r_cells = (info.half_blocks / CELL_BLOCKS).max(0.75);
                    // 2) Минимальный бортик у самой воды (1–1.5 клетки = 2–3 блока): защищаем
                    // только кромку от протечек, а дальше сразу оставляем 100% дикий 3D-рельеф.
                    let ci_here = (iy_c.clamp(0, GRID as i32 - 1) as usize) * GRID
                        + ix_c.clamp(0, GRID as i32 - 1) as usize;
                    let local_relief = (smooth_heights[ci_here] - lvl).max(0.0);
                    let (feather_cells, slope) = if local_relief < 6.0 {
                        (1.5_f64, 0.95)
                    } else {
                        (1.2_f64, 1.60)
                    };
                    let r_val_cells = r_cells + feather_cells;
                    let r_pad_v = r_val_cells.ceil() as i32;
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
                            let w = (1.0 - s).powf(3.2);
                            if w > valley_weight[idx] {
                                valley_weight[idx] = w;
                                valley_target[idx] =
                                    lvl + 0.8 + (dist - r_cells) * CELL_BLOCKS * slope;
                            }
                        }
                    }
                }
                for j in 0..pr.cells.len().saturating_sub(1) {
                    let c_cur = pr.cells[j] as usize;
                    let c_nxt = pr.cells[j + 1] as i32;
                    let cx_i = (c_cur % GRID) as i32;
                    let cy_i = (c_cur / GRID) as i32;
                    for dy in -4_i32..=4 {
                        let gy = cy_i + dy;
                        if gy < 0 || gy >= GRID as i32 { continue; }
                        for dx in -4_i32..=4 {
                            let gx = cx_i + dx;
                            if gx < 0 || gx >= GRID as i32 { continue; }
                            let nidx = gy as usize * GRID + gx as usize;
                            if is_path[nidx] && river_next[nidx] < 0 {
                                river_next[nidx] = c_nxt;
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

    let old_lakes_kept = 0usize;
    let old_lakes_rejected = (0..n)
        .filter(|&idx| {
            let o = old[idx];
            o.fresh && o.kind != SurfaceKind::Land && o.kind != SurfaceKind::River
        })
        .count();
    let (river_lakes_count, river_lake_cells) = carve_river_lakes(
        &heights,
        &routed_rivers,
        xmin,
        zmin,
        &mut water,
        &mut bed,
        &mut new_kind,
        &mut new_flow,
        &mut valley_target,
        &mut valley_weight,
    );
    let lake_stats = build_3d_lakes(
        &heights,
        &reaches,
        xmin,
        zmin,
        xmax,
        zmax,
        &mut water,
        &mut bed,
        &mut new_kind,
        &mut new_flow,
    );
    let pond_cells = river_lake_cells + lake_stats.lake_cells;
    println!(
        "[{region}] 3D lakes ({:.1} ms): river_carved={} ({} cells) | passive_flow={} river_karst={} standalone={} | total_lake_cells={} | basins={} rejected={}",
        lake_stats.time_ms,
        river_lakes_count,
        river_lake_cells,
        lake_stats.flow_through_count,
        lake_stats.karst_count,
        lake_stats.mountain_count,
        pond_cells,
        lake_stats.basins_total,
        lake_stats.basins_rejected
    );
    let (leaks_after_ponds_cells, leaks_after_ponds_pairs, _) = leak_stats(&heights, &water);

    let detail_base = compute_smooth_heights(&heights, 5);
    let mut terrain_after = heights.clone();
    // Склоны долины: опускаем только базовый склон там, где профиль ниже земли,
    // но возвращаем живую 3D-неровность (detail_3d), чтобы не было «вылизанной»
    // бульдозерной полосы вдоль берега.
    for idx in 0..n {
        if heights[idx] < SEA_LEVEL {
            continue;
        }
        if water[idx].is_finite() {
            terrain_after[idx] = terrain_after[idx].min(bed[idx]);
            continue;
        }
        let w = valley_weight[idx];
        if w <= 1e-4 {
            continue;
        }
        let detail_3d = heights[idx] - detail_base[idx];
        let keep_3d = 0.92 + 0.08 * (1.0 - w);
        let target_3d = valley_target[idx] + detail_3d * keep_3d;
        if target_3d >= terrain_after[idx] {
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
        let blended = terrain_after[idx] + (target_3d - terrain_after[idx]) * (0.35 * w);
        terrain_after[idx] = blended.min(terrain_after[idx]).max(floor);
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

    let naive_blocked = (0..n)
        .filter(|&i| {
            old[i].overlay && {
                let lvl = if old[i].fresh { f64::from(old[i].level) } else { SEA_LEVEL };
                heights[i] >= lvl + 0.5
            }
        })
        .count();
    println!("[{region}] naive 3D (W2 без перекладки): blocked_cells={naive_blocked}, leaks={old_leaks_cells}");

    // Карты. BEFORE: W2 на гладкой основе.
    // NAIVE3D: W2 на 3D-рельефе без перекладки.
    // AFTER: W2 перепроложенная A -> B прямо по 3D-рельефу (с дном и берегами).
    let map_dry = render_map(
        &heights,
        &water,
        &bed,
        &new_kind,
        &new_flow,
        &old,
        &leaks_after_flags,
        Panel::Dry,
    );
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
    let map_naive3d = render_map(
        &heights,
        &water,
        &bed,
        &new_kind,
        &new_flow,
        &old,
        &leaks_after_flags,
        Panel::Naive3D,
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
    write_png(&dir.join(format!("{region}_dry.png")), &map_dry)?;
    write_png(&dir.join(format!("{region}_before.png")), &map_before)?;
    write_png(&dir.join(format!("{region}_naive3d.png")), &map_naive3d)?;
    write_png(&dir.join(format!("{region}_after.png")), &map_after)?;

    let metrics = format!(
        concat!(
            "{{\n",
            "  \"region\": \"{}\",\n",
            "  \"seed\": {},\n",
            "  \"mode\": \"gameplay\",\n",
            "  \"version\": \"v1-dev-w2\",\n",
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
