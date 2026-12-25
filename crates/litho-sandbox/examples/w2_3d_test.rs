//! Тест варианта W2 (`GenVersion::V1DevW2`) с реальным игровым 3D-шумом
//! (`VanillaTerrain::surface_rect`, учитывающим `Field::Calm` у воды).
//!
//! Запуск:
//!   cargo run --release -p litho-sandbox --features vanilla-noise --example w2_3d_test -- \
//!       spawn 0 0 C:/Users/user/Projects/LithoMuchi/_tmp_w2_3d_test
//!   cargo run --release -p litho-sandbox --features vanilla-noise --example w2_3d_test -- \
//!       mountains 3300 -8200 C:/Users/user/Projects/LithoMuchi/_tmp_w2_3d_test

use litho_core::hydrology::SurfaceKind;
use litho_core::water_profile::FlowClass;
use litho_core::{Field, GenVersion, Generator, Mode, WaterColumn};

#[cfg(feature = "vanilla-noise")]
#[path = "../src/vanilla_noise.rs"]
mod vanilla_noise;

use std::fs;
use std::path::Path;
use std::time::Instant;

const GRID: usize = 512;
const STEP: i32 = 2;
const HALF: i32 = (GRID as i32 * STEP) / 2;
const SEA_LEVEL: f64 = 63.0;
const SEED: i64 = 42;

// ---------------------------------------------------------------------------
// Минимальный PNG-писатель (RGB8, stored DEFLATE).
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
        let len = (raw.len() - offset).min(65535);
        let is_last = u8::from(offset + len == raw.len());
        out.push(is_last);
        let len16 = len as u16;
        out.extend_from_slice(&len16.to_le_bytes());
        out.extend_from_slice(&(!len16).to_le_bytes());
        out.extend_from_slice(&raw[offset..offset + len]);
        offset += len;
    }
    out.extend_from_slice(&adler32(raw).to_be_bytes());
    out
}

fn write_png(path: &Path, img: &RgbImage) -> Result<(), String> {
    let mut raw = Vec::with_capacity((img.width * 3 + 1) * img.height);
    for y in 0..img.height {
        raw.push(0);
        let row = y * img.width * 3;
        raw.extend_from_slice(&img.data[row..row + img.width * 3]);
    }
    let mut png = Vec::with_capacity(raw.len() + 64);
    png.extend_from_slice(&[137, 80, 78, 71, 13, 10, 26, 10]);
    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&(img.width as u32).to_be_bytes());
    ihdr.extend_from_slice(&(img.height as u32).to_be_bytes());
    ihdr.extend_from_slice(&[8, 2, 0, 0, 0]);
    png_chunk(&mut png, b"IHDR", &ihdr);
    png_chunk(&mut png, b"IDAT", &zlib_stored(&raw));
    png_chunk(&mut png, b"IEND", &[]);
    fs::write(path, png).map_err(|e| format!("write {}: {e}", path.display()))
}

// ---------------------------------------------------------------------------
// Раскраска и hillshade (единые с песочницей).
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

fn hillshade(heights: &[f64], ix: usize, iy: usize) -> f64 {
    let il = ix.saturating_sub(1);
    let ir = (ix + 1).min(GRID - 1);
    let iu = iy.saturating_sub(1);
    let id = (iy + 1).min(GRID - 1);
    let hx = (heights[iy * GRID + ir] - heights[iy * GRID + il]) / (2.0 * STEP as f64);
    let hy = (heights[id * GRID + ix] - heights[iu * GRID + ix]) / (2.0 * STEP as f64);
    let nx = -hx;
    let ny = -hy;
    let nz = 1.0_f64;
    let nlen = (nx * nx + ny * ny + nz * nz).sqrt();
    let (lx, ly, lz) = (-0.55_f64, -0.55_f64, 0.63_f64);
    let llen = (lx * lx + ly * ly + lz * lz).sqrt();
    let (lx, ly, lz) = (lx / llen, ly / llen, lz / llen);
    let dot = (nx * lx + ny * ly + nz * lz) / nlen;
    let ratio = dot / lz;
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

fn render_map(
    heights: &[f64],
    cols: &[WaterColumn],
    check_blockage: bool,
) -> RgbImage {
    let mut img = RgbImage::new(GRID, GRID);
    for iy in 0..GRID {
        for ix in 0..GRID {
            let idx = iy * GRID + ix;
            let col = cols[idx];
            let y = heights[idx];
            let has_fresh = col.has_water();
            let has_sea_river = col.has_sea_river();
            let show_water = if has_fresh {
                if check_blockage {
                    y < f64::from(col.level) + 0.5
                } else {
                    true
                }
            } else if has_sea_river {
                if check_blockage {
                    y < SEA_LEVEL + 0.5
                } else {
                    true
                }
            } else {
                false
            };

            let rgb = if show_water {
                let level = if has_fresh {
                    f64::from(col.level)
                } else {
                    SEA_LEVEL
                };
                let bed = if check_blockage {
                    y.min(level - 1.0)
                } else {
                    f64::from(col.bed)
                };
                water_color(level, bed, col.kind, col.flow, !has_fresh && has_sea_river)
            } else {
                let base = land_base(y);
                let shade = hillshade(heights, ix, iy);
                [
                    (base[0] * shade).clamp(0.0, 255.0) as u8,
                    (base[1] * shade).clamp(0.0, 255.0) as u8,
                    (base[2] * shade).clamp(0.0, 255.0) as u8,
                ]
            };
            img.set(ix, iy, rgb);
        }
    }
    img
}

struct Metrics {
    water_cells: usize,
    visible_water_cells: usize,
    blocked_cells: usize,
    leak_cells: usize,
    bank_cells: usize,
    bank_max_diff: f64,
    bank_avg_diff: f64,
    far_avg_diff: f64,
    far_max_diff: f64,
    calm_active_cells: usize,
    calm_zero_cells: usize,
}

fn compute_metrics(
    smooth: &[f64],
    h3d: &[f64],
    cols: &[WaterColumn],
    calms: &[f64],
) -> Metrics {
    let n = GRID * GRID;
    let mut water_cells = 0usize;
    let mut visible_water_cells = 0usize;
    let mut blocked_cells = 0usize;
    let mut leak_flags = vec![false; n];
    let mut bank_flags = vec![false; n];
    let mut calm_active_cells = 0usize;
    let mut calm_zero_cells = 0usize;

    for idx in 0..n {
        if calms[idx] < 0.99 {
            calm_active_cells += 1;
        }
        if calms[idx] < 0.05 {
            calm_zero_cells += 1;
        }
        let col = cols[idx];
        if col.has_water() || col.has_sea_river() {
            water_cells += 1;
            let level = if col.has_water() {
                f64::from(col.level)
            } else {
                SEA_LEVEL
            };
            if h3d[idx] < level + 0.5 {
                visible_water_cells += 1;
            } else {
                blocked_cells += 1;
            }
        }
        if !col.has_water() {
            continue;
        }
        let level = f64::from(col.level);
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
                let ncol = cols[nidx];
                if !ncol.has_water() && !ncol.has_sea_river() && h3d[nidx] >= SEA_LEVEL {
                    bank_flags[nidx] = true;
                    if h3d[nidx] < level - 0.5 {
                        leak_flags[nidx] = true;
                    }
                }
            }
        }
    }

    let mut bank_cells = 0usize;
    let mut bank_sum = 0.0_f64;
    let mut bank_max = 0.0_f64;
    let mut far_cells = 0usize;
    let mut far_sum = 0.0_f64;
    let mut far_max = 0.0_f64;
    for idx in 0..n {
        let diff = (h3d[idx] - smooth[idx]).abs();
        if bank_flags[idx] {
            bank_cells += 1;
            bank_sum += diff;
            if diff > bank_max {
                bank_max = diff;
            }
        } else if calms[idx] >= 0.99 && smooth[idx] >= SEA_LEVEL {
            far_cells += 1;
            far_sum += diff;
            if diff > far_max {
                far_max = diff;
            }
        }
    }

    Metrics {
        water_cells,
        visible_water_cells,
        blocked_cells,
        leak_cells: leak_flags.iter().filter(|v| **v).count(),
        bank_cells,
        bank_max_diff: bank_max,
        bank_avg_diff: if bank_cells > 0 {
            bank_sum / bank_cells as f64
        } else {
            0.0
        },
        far_avg_diff: if far_cells > 0 {
            far_sum / far_cells as f64
        } else {
            0.0
        },
        far_max_diff: far_max,
        calm_active_cells,
        calm_zero_cells,
    }
}

fn main() -> Result<(), String> {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 5 {
        return Err("Usage: w2_3d_test <name> <cx> <cz> <out_dir>".to_string());
    }
    let name = &args[1];
    let cx: i32 = args[2].parse().map_err(|e| format!("cx: {e}"))?;
    let cz: i32 = args[3].parse().map_err(|e| format!("cz: {e}"))?;
    let out_dir = Path::new(&args[4]);
    fs::create_dir_all(out_dir).map_err(|e| format!("mkdir {}: {e}", out_dir.display()))?;

    let x0 = cx - HALF;
    let z0 = cz - HALF;
    let g = Generator::new(SEED, Mode::Gameplay, GenVersion::V1DevW2)
        .map_err(|e| format!("Generator::new: {e:?}"))?;

    let t0 = Instant::now();
    let n = GRID * GRID;
    let mut smooth = vec![SEA_LEVEL; n];
    let mut cols = vec![WaterColumn::default(); n];
    let mut calms = vec![1.0_f64; n];

    let threads = std::thread::available_parallelism()
        .map(|v| v.get())
        .unwrap_or(4)
        .min(8);
    let rows_per = GRID.div_ceil(threads);

    std::thread::scope(|scope| {
        let smooth_chunks = smooth.chunks_mut(rows_per * GRID);
        let col_chunks = cols.chunks_mut(rows_per * GRID);
        let calm_chunks = calms.chunks_mut(rows_per * GRID);
        for (chunk_idx, ((s_chunk, w_chunk), c_chunk)) in
            smooth_chunks.zip(col_chunks).zip(calm_chunks).enumerate()
        {
            let row_start = chunk_idx * rows_per;
            let g_ref = &g;
            scope.spawn(move || {
                let rows_in_chunk = s_chunk.len() / GRID;
                for r in 0..rows_in_chunk {
                    let py = row_start + r;
                    let z = f64::from(z0 + (py as i32) * STEP);
                    for px in 0..GRID {
                        let x = f64::from(x0 + (px as i32) * STEP);
                        let off = r * GRID + px;
                        let col = g_ref.water_column(x, z);
                        w_chunk[off] = col;
                        c_chunk[off] = g_ref.field_column(Field::Calm, x, z);
                        let sy = if col.surface != i32::MIN {
                            f64::from(col.surface)
                        } else {
                            g_ref
                                .sample(x, z)
                                .map(|s| s.world.height.surface_y)
                                .unwrap_or(SEA_LEVEL)
                        };
                        s_chunk[off] = sy;
                    }
                }
            });
        }
    });
    let smooth_ms = t0.elapsed().as_secs_f64() * 1000.0;

    #[cfg(not(feature = "vanilla-noise"))]
    return Err("Compile with --features vanilla-noise".to_string());

    #[cfg(feature = "vanilla-noise")]
    let (h3d, noise_ms) = {
        let t1 = Instant::now();
        let vt = vanilla_noise::VanillaTerrain::new(SEED)?;
        let ys = vt.surface_rect(&g, x0, z0, GRID, GRID, STEP);
        let ms = t1.elapsed().as_secs_f64() * 1000.0;
        let h: Vec<f64> = ys.into_iter().map(f64::from).collect();
        (h, ms)
    };

    let m_smooth = compute_metrics(&smooth, &smooth, &cols, &calms);
    let m_3d = compute_metrics(&smooth, &h3d, &cols, &calms);

    let img_smooth = render_map(&smooth, &cols, false);
    let img_3d = render_map(&h3d, &cols, true);

    let p_smooth = out_dir.join(format!("w2_smooth_{name}.png"));
    let p_3d = out_dir.join(format!("w2_3d_{name}.png"));
    write_png(&p_smooth, &img_smooth)?;
    write_png(&p_3d, &img_3d)?;

    let total = n as f64;
    println!("=== W2 + 3D TEST: {name} center=({cx}, {cz}) ===");
    println!("Timing: smooth={smooth_ms:.0}ms, 3d={noise_ms:.0}ms");
    println!(
        "Calm: active={:.2}% ({}), zero={:.2}% ({})",
        100.0 * m_3d.calm_active_cells as f64 / total,
        m_3d.calm_active_cells,
        100.0 * m_3d.calm_zero_cells as f64 / total,
        m_3d.calm_zero_cells
    );
    println!(
        "W2 SMOOTH: water={:.2}% ({} cells), leaks={}",
        100.0 * m_smooth.water_cells as f64 / total,
        m_smooth.water_cells,
        m_smooth.leak_cells
    );
    println!(
        "W2 + 3D:   water_visible={:.2}% ({}/{} cells), blocked={}, leaks={}, bank_diff_avg={:.2}bl (max={:.2}bl), far_3d_avg={:.2}bl (max={:.2}bl)",
        100.0 * m_3d.visible_water_cells as f64 / total,
        m_3d.visible_water_cells,
        m_3d.water_cells,
        m_3d.blocked_cells,
        m_3d.leak_cells,
        m_3d.bank_avg_diff,
        m_3d.bank_max_diff,
        m_3d.far_avg_diff,
        m_3d.far_max_diff
    );
    Ok(())
}
