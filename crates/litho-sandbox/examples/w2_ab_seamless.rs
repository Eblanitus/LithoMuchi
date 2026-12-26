//! Песочница единого бесшовного движка рек и озёр (v10/v12).
//!
//! Вся гидрология и рельеф берутся из общих исходников мода:
//! `hmod/src/vanilla_terrain.rs` и `hmod/src/ab_water.rs`. Здесь остаются
//! только CLI, рендер PNG, честный аудит швов X/Z на пустых `WorldEngine`,
//! проверка протечек и запись метрик.

#[path = "../../../hmod/src/ab_water.rs"]
mod ab_water;
#[path = "../../../hmod/src/vanilla_noise_core.rs"]
mod vanilla_noise_core;
#[path = "../../../hmod/src/vanilla_terrain.rs"]
mod vanilla_terrain;

use ab_water::WorldEngine;
use litho_core::channel::{ReachKind, max_query_radius_l};
use litho_core::hydrology::SurfaceKind;
use litho_core::plates::plates_near;
use litho_core::water_profile::{BedMaterial, FlowClass, WaterBody};
use litho_core::{GenVersion, Generator, Mode, WaterColumn};

use std::fs;
use std::path::Path;
use std::time::Instant;

const TILE_BLOCKS: i32 = 256;
const TILE_CELLS: usize = 128;
const RASTER_HALO: usize = 20;
const BUF_SIDE: usize = TILE_CELLS + 2 * RASTER_HALO;
const SEA_LEVEL: f64 = 63.0;
const CELL_BLOCKS_F: f64 = 2.0;
const DEFAULT_VERSION: GenVersion = GenVersion::V1DevW2;

// ---------------------------------------------------------------------------
// PNG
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
            c = if c & 1 != 0 {
                0xEDB8_8320 ^ (c >> 1)
            } else {
                c >> 1
            };
        }
        *entry = c;
    }
    let mut crc = 0xFFFF_FFFF_u32;
    for byte in bytes {
        crc = table[((crc ^ u32::from(*byte)) & 0xFF) as usize] ^ (crc >> 8);
    }
    crc ^ 0xFFFF_FFFF
}

fn adler32(bytes: &[u8]) -> u32 {
    let (mut a, mut b) = (1_u32, 0_u32);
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
// Рендер
// ---------------------------------------------------------------------------

fn mix(a: [f64; 3], b: [f64; 3], t: f64) -> [f64; 3] {
    let t = t.clamp(0.0, 1.0);
    [
        a[0] + (b[0] - a[0]) * t,
        a[1] + (b[1] - a[1]) * t,
        a[2] + (b[2] - a[2]) * t,
    ]
}

fn to_u8(c: [f64; 3]) -> [u8; 3] {
    [
        c[0].clamp(0.0, 255.0) as u8,
        c[1].clamp(0.0, 255.0) as u8,
        c[2].clamp(0.0, 255.0) as u8,
    ]
}

fn land_base(y: f64) -> [f64; 3] {
    if y < SEA_LEVEL {
        mix(
            [10.0, 30.0, 72.0],
            [32.0, 88.0, 150.0],
            ((y - 30.0) / 33.0).clamp(0.0, 1.0),
        )
    } else if y < 82.0 {
        mix([92.0, 142.0, 78.0], [132.0, 160.0, 88.0], (y - 63.0) / 19.0)
    } else if y < 118.0 {
        mix(
            [132.0, 160.0, 88.0],
            [166.0, 150.0, 106.0],
            (y - 82.0) / 36.0,
        )
    } else if y < 165.0 {
        mix(
            [166.0, 150.0, 106.0],
            [134.0, 122.0, 114.0],
            (y - 118.0) / 47.0,
        )
    } else if y < 220.0 {
        mix(
            [134.0, 122.0, 114.0],
            [234.0, 238.0, 244.0],
            (y - 165.0) / 55.0,
        )
    } else {
        [242.0, 246.0, 250.0]
    }
}

fn hillshade(heights: &[f64], side: usize, ix: usize, iy: usize) -> f64 {
    let (il, ir, iu, id) = (
        ix.saturating_sub(1),
        (ix + 1).min(side - 1),
        iy.saturating_sub(1),
        (iy + 1).min(side - 1),
    );
    let hx = (heights[iy * side + ir] - heights[iy * side + il]) / (2.0 * CELL_BLOCKS_F);
    let hy = (heights[id * side + ix] - heights[iu * side + ix]) / (2.0 * CELL_BLOCKS_F);
    let (nx, ny, nz) = (-hx, -hy, 1.0_f64);
    let nlen = (nx * nx + ny * ny + nz * nz).sqrt();
    let (lx, ly, lz) = (-0.55_f64, -0.55_f64, 0.63_f64);
    let llen = (lx * lx + ly * ly + lz * lz).sqrt();
    let dot = (nx * (lx / llen) + ny * (ly / llen) + nz * (lz / llen)) / nlen;
    (0.22 + 0.78 * (dot / (lz / llen))).clamp(0.35, 1.55)
}

fn is_3d_lake_body(body: WaterBody) -> bool {
    matches!(
        body,
        WaterBody::HighlandLake
            | WaterBody::GlacialLake
            | WaterBody::Tarn
            | WaterBody::GlacialPond
            | WaterBody::Thermokarst
            | WaterBody::SagPond
            | WaterBody::Crater
            | WaterBody::RiftLake
            | WaterBody::StrikeSlipLake
    )
}

fn is_estuary_cell(level: f64, body: WaterBody, kind: SurfaceKind) -> bool {
    body == WaterBody::River && kind == SurfaceKind::River && level <= SEA_LEVEL + 1e-6
}

fn water_color(
    level: f64,
    bed: f64,
    kind: SurfaceKind,
    body: WaterBody,
    flow: FlowClass,
) -> [f64; 3] {
    let depth_t = ((level - bed).clamp(0.8, 7.0) - 0.8) / 6.2;
    if is_estuary_cell(level, body, kind) {
        return mix([48.0, 214.0, 186.0], [16.0, 128.0, 126.0], depth_t);
    }
    if body == WaterBody::Oxbow {
        return mix([176.0, 104.0, 230.0], [104.0, 46.0, 168.0], depth_t);
    }
    if body == WaterBody::Swamp || kind == SurfaceKind::Swamp {
        return mix([72.0, 146.0, 102.0], [38.0, 94.0, 66.0], depth_t);
    }
    if body == WaterBody::SaltLake || kind == SurfaceKind::SaltLake {
        return mix([242.0, 234.0, 196.0], [198.0, 188.0, 132.0], depth_t);
    }
    if kind == SurfaceKind::Lake || body == WaterBody::Lake || is_3d_lake_body(body) {
        if is_3d_lake_body(body) {
            return mix([112.0, 118.0, 234.0], [58.0, 62.0, 174.0], depth_t);
        }
        if flow != FlowClass::Calm {
            return mix([42.0, 156.0, 226.0], [12.0, 88.0, 174.0], depth_t);
        }
        return mix([38.0, 120.0, 216.0], [14.0, 64.0, 154.0], depth_t);
    }
    match kind {
        SurfaceKind::River => match flow {
            FlowClass::FallTop | FlowClass::Plunge => {
                mix([242.0, 250.0, 255.0], [160.0, 220.0, 255.0], depth_t)
            }
            FlowClass::Rapid | FlowClass::Cascade => {
                mix([72.0, 226.0, 238.0], [24.0, 150.0, 206.0], depth_t)
            }
            FlowClass::Riffle => mix([78.0, 190.0, 246.0], [28.0, 118.0, 204.0], depth_t),
            FlowClass::Calm => mix([54.0, 162.0, 245.0], [16.0, 78.0, 178.0], depth_t),
        },
        _ => {
            if level <= SEA_LEVEL + 1e-9 {
                mix([48.0, 154.0, 242.0], [16.0, 78.0, 178.0], depth_t)
            } else {
                mix([42.0, 128.0, 218.0], [18.0, 68.0, 152.0], depth_t)
            }
        }
    }
}

fn wadi_color(shade: f64) -> [u8; 3] {
    to_u8([206.0 * shade, 172.0 * shade, 110.0 * shade])
}

#[allow(clippy::too_many_arguments)]
fn render_seamless(
    side: usize,
    heights: &[f64],
    water_lvl: &[f64],
    bed: &[f64],
    kind: &[SurfaceKind],
    body: &[WaterBody],
    flow: &[FlowClass],
    wadi: &[bool],
    leaks: &[bool],
    draw_water: bool,
    draw_grid: bool,
) -> RgbImage {
    let mut img = RgbImage::new(side, side);
    for iy in 0..side {
        for ix in 0..side {
            let idx = iy * side + ix;
            let h = heights[idx];
            let mut shade = hillshade(heights, side, ix, iy);
            if h >= SEA_LEVEL && (h - h.floor()).min(1.0 - (h - h.floor())) < 0.07 {
                shade *= 0.86;
            }
            let base = land_base(h);
            let mut rgb = to_u8([base[0] * shade, base[1] * shade, base[2] * shade]);
            if draw_water && water_lvl[idx].is_finite() {
                rgb = to_u8(water_color(
                    water_lvl[idx],
                    bed[idx],
                    kind[idx],
                    body[idx],
                    flow[idx],
                ));
            } else if draw_water && wadi[idx] {
                rgb = wadi_color(shade);
            }
            if draw_water && leaks[idx] {
                rgb = [255, 0, 230];
            }
            if draw_grid && (ix % TILE_CELLS == 0 || iy % TILE_CELLS == 0) {
                rgb = [
                    ((rgb[0] as u16 * 3 + 255) / 4) as u8,
                    ((rgb[1] as u16 * 3 + 80) / 4) as u8,
                    ((rgb[2] as u16 * 3 + 80) / 4) as u8,
                ];
            }
            img.set(ix, iy, rgb);
        }
    }
    img
}

fn material_color(mat: BedMaterial) -> [f64; 3] {
    match mat {
        BedMaterial::Sand => [236.0, 216.0, 150.0],
        BedMaterial::Gravel => [158.0, 158.0, 164.0],
        BedMaterial::Clay => [188.0, 118.0, 86.0],
        BedMaterial::Cobble => [112.0, 112.0, 126.0],
        BedMaterial::Mud => [102.0, 82.0, 62.0],
        BedMaterial::Moss => [86.0, 148.0, 78.0],
        BedMaterial::Tuff => [204.0, 186.0, 160.0],
        BedMaterial::Salt => [246.0, 244.0, 232.0],
        BedMaterial::Underwash => [92.0, 168.0, 176.0],
        BedMaterial::None => [130.0, 130.0, 130.0],
    }
}

#[allow(clippy::too_many_arguments)]
fn render_materials(
    seed: i64,
    tx0: i32,
    tz0: i32,
    side: usize,
    terrain: &[f64],
    water_lvl: &[f64],
    bed_lvl: &[f64],
    kind: &[SurfaceKind],
    body: &[WaterBody],
    flow: &[FlowClass],
    bed_mat: &[BedMaterial],
    shore_mat: &[BedMaterial],
    wadi: &[bool],
    leaks: &[bool],
) -> RgbImage {
    let mut img = RgbImage::new(side, side);
    for iy in 0..side {
        for ix in 0..side {
            let idx = iy * side + ix;
            let shade = hillshade(terrain, side, ix, iy);
            // Мировые координаты клетки — та же формула пятен, что в игре
            // (`ab_water::resolved_bed_and_shore_material`), поэтому PNG
            // показывает реальные блоки 1-в-1.
            let wx = tx0 * TILE_BLOCKS + ix as i32 * 2;
            let wz = tz0 * TILE_BLOCKS + iy as i32 * 2;
            let lvl = water_lvl[idx];
            let column = WaterColumn {
                level: if lvl.is_finite() {
                    lvl.round() as i32
                } else {
                    WaterColumn::NONE
                },
                bed: if lvl.is_finite() {
                    bed_lvl[idx].floor() as i32
                } else {
                    WaterColumn::NONE
                },
                surface: WaterColumn::NONE,
                kind: kind[idx],
                body: body[idx],
                flow: flow[idx],
                bed_mat: bed_mat[idx],
                shore_mat: shore_mat[idx],
                wall_exempt: false,
                shore_level: 0,
            };
            let mut rgb;
            if lvl.is_finite() {
                // Дно: `None` — родной грунт (серо-коричневая база).
                let resolved = ab_water::resolved_bed_material(seed as u64, wx, wz, &column);
                let mut c = match resolved {
                    Some(material) => material_color(material),
                    None => [124.0, 112.0, 92.0],
                };
                let k = 0.72 + 0.28 * shade;
                c = [c[0] * k, c[1] * k, c[2] * k];
                if is_estuary_cell(water_lvl[idx], body[idx], kind[idx]) {
                    c = mix(c, [48.0, 214.0, 186.0], 0.35);
                } else if body[idx] == WaterBody::Oxbow {
                    c = mix(c, [176.0, 104.0, 230.0], 0.35);
                } else if body[idx] == WaterBody::Swamp || kind[idx] == SurfaceKind::Swamp {
                    c = mix(c, [72.0, 146.0, 102.0], 0.35);
                } else if body[idx] == WaterBody::SaltLake || kind[idx] == SurfaceKind::SaltLake {
                    c = mix(c, [250.0, 246.0, 214.0], 0.35);
                } else if is_3d_lake_body(body[idx]) {
                    c = mix(c, [112.0, 118.0, 234.0], 0.30);
                } else if (kind[idx] == SurfaceKind::Lake || body[idx] == WaterBody::Lake)
                    && flow[idx] != FlowClass::Calm
                {
                    c = mix(c, [42.0, 156.0, 226.0], 0.30);
                }
                rgb = to_u8(c);
            } else if wadi[idx] {
                // Сухое вади: пятна гравия/песка/подмыва поверх грунта —
                // ровно те блоки, которые красит `litospherity:water`.
                rgb = match ab_water::resolved_bed_material(seed as u64, wx, wz, &column) {
                    Some(material) => {
                        let c = material_color(material);
                        let k = 0.62 + 0.38 * shade;
                        to_u8([c[0] * k, c[1] * k, c[2] * k])
                    }
                    None => wadi_color(shade),
                };
            } else {
                // Берег: та же пороговая формула, что в пляжном проходе
                // (`SPECIAL_SHORE_*`/`ORDINARY_SHORE_*`).
                rgb = match ab_water::resolved_shore_material(seed as u64, wx, wz, &column, false) {
                    Some(material) => {
                        let c = material_color(material);
                        let k = 0.55 * shade;
                        to_u8([c[0] * k, c[1] * k, c[2] * k])
                    }
                    None => {
                        let g = (112.0 * shade).clamp(0.0, 255.0) as u8;
                        [g, g, g]
                    }
                };
            }
            if leaks[idx] {
                rgb = [255, 0, 230];
            }
            img.set(ix, iy, rgb);
        }
    }
    img
}

// ---------------------------------------------------------------------------
// CLI
// ---------------------------------------------------------------------------

struct RegionArgs {
    region: String,
    cx: f64,
    cz: f64,
    out_dir: String,
    seed: i64,
    mode: Mode,
}

fn parse_region_args(args: &[String]) -> Result<RegionArgs, String> {
    let region = args.get(1).cloned().unwrap_or_else(|| "seam".to_string());
    let mut seed = 42_i64;
    let mut mode = Mode::Gameplay;
    let mut out_dir: Option<String> = None;
    let mut positionals: Vec<String> = Vec::new();
    let mut i = 2_usize;
    while i < args.len() {
        match args[i].as_str() {
            "--seed" => {
                i += 1;
                let v = args.get(i).ok_or("--seed требует число")?;
                seed = v.parse().map_err(|e| format!("seed: {e}"))?;
            }
            "--scientific" => mode = Mode::Scientific,
            "--gameplay" => mode = Mode::Gameplay,
            "--out" => {
                i += 1;
                let v = args.get(i).ok_or("--out требует путь")?;
                out_dir = Some(v.clone());
            }
            other => positionals.push(other.to_string()),
        }
        i += 1;
    }
    let cx: f64 = positionals
        .first()
        .map(|s| s.parse().map_err(|e| format!("cx: {e}")))
        .transpose()?
        .unwrap_or(0.0);
    let cz: f64 = positionals
        .get(1)
        .map(|s| s.parse().map_err(|e| format!("cz: {e}")))
        .transpose()?
        .unwrap_or(256.0);
    let out_dir = out_dir
        .or_else(|| positionals.get(2).cloned())
        .unwrap_or_else(|| "_tmp_w2_ab_seamless".to_string());
    Ok(RegionArgs {
        region,
        cx,
        cz,
        out_dir,
        seed,
        mode,
    })
}

fn run_region(args: RegionArgs) -> Result<(), String> {
    let RegionArgs {
        region,
        cx,
        cz,
        out_dir,
        seed,
        mode,
    } = args;
    let version = DEFAULT_VERSION;
    fs::create_dir_all(&out_dir).map_err(|e| format!("{out_dir}: {e}"))?;

    let t_all = Instant::now();
    let tx_center = (cx / f64::from(TILE_BLOCKS)).round() as i32;
    let tz_center = (cz / f64::from(TILE_BLOCKS)).round() as i32;
    let (tx0, tz0) = (tx_center - 2, tz_center - 2);
    let map_side = 4 * TILE_CELLS;
    let map_n = map_side * map_side;

    let mut engine = WorldEngine::new(seed, mode, version)?;
    ab_water::reset_profile();

    let (mut dry_map, mut terrain_map, mut water_map, mut bed_map) = (
        vec![SEA_LEVEL; map_n],
        vec![SEA_LEVEL; map_n],
        vec![f64::NAN; map_n],
        vec![SEA_LEVEL; map_n],
    );
    let (mut kind_map, mut body_map, mut flow_map) = (
        vec![SurfaceKind::Land; map_n],
        vec![WaterBody::Land; map_n],
        vec![FlowClass::Calm; map_n],
    );
    let (mut bed_mat_map, mut shore_mat_map) = (
        vec![BedMaterial::None; map_n],
        vec![BedMaterial::None; map_n],
    );
    let mut wadi_map = vec![false; map_n];
    let mut island_map = vec![false; map_n];
    let mut tile_times = Vec::with_capacity(16);
    let (mut sum_oxbows, mut sum_swamps, mut sum_salt, mut sum_wadi, mut sum_estuaries) =
        (0usize, 0usize, 0usize, 0usize, 0usize);
    let (mut sum_narrowed, mut sum_stations, mut sum_river_lakes) = (0usize, 0usize, 0usize);

    println!(
        "[{region}] seed={seed} mode={mode:?} tiles tx=[{}..{}] tz=[{}..{}] world X=[{}..{}] Z=[{}..{}]",
        tx0,
        tx0 + 3,
        tz0,
        tz0 + 3,
        tx0 * TILE_BLOCKS,
        (tx0 + 4) * TILE_BLOCKS,
        tz0 * TILE_BLOCKS,
        (tz0 + 4) * TILE_BLOCKS
    );

    for dtz in 0..4 {
        for dtx in 0..4 {
            let tile = engine.build_tile(tx0 + dtx, tz0 + dtz);
            tile_times.push(tile.build_ms);
            sum_oxbows += tile.oxbows;
            sum_swamps += tile.swamp_cells;
            sum_salt += tile.salt_lake_cells;
            sum_wadi += tile.wadi_cells;
            sum_estuaries += tile.estuaries;
            sum_narrowed += tile.narrowed_stations;
            sum_stations += tile.total_stations;
            sum_river_lakes += tile.river_lakes;
            for lz in 0..TILE_CELLS {
                let my = (dtz as usize) * TILE_CELLS + lz;
                for lx in 0..TILE_CELLS {
                    let mx = (dtx as usize) * TILE_CELLS + lx;
                    let (s, d) = (lz * TILE_CELLS + lx, my * map_side + mx);
                    dry_map[d] = tile.dry_h[s];
                    terrain_map[d] = tile.terrain_after[s];
                    water_map[d] = tile.water_lvl[s];
                    bed_map[d] = tile.bed[s];
                    kind_map[d] = tile.kind[s];
                    body_map[d] = tile.body[s];
                    flow_map[d] = tile.flow[s];
                    bed_mat_map[d] = tile.bed_mat[s];
                    shore_mat_map[d] = tile.shore_mat[s];
                    wadi_map[d] = tile.is_wadi[s];
                    island_map[d] = tile.is_island[s];
                }
            }
        }
    }

    // Честный аудит швов: три полностью новых пустых WorldEngine.
    let t_audit = Instant::now();
    let tile_left = WorldEngine::new(seed, mode, version)?.build_tile(tx_center - 1, tz_center);
    let tile_center = WorldEngine::new(seed, mode, version)?.build_tile(tx_center, tz_center);
    let tile_top = WorldEngine::new(seed, mode, version)?.build_tile(tx_center, tz_center - 1);
    let (mut seam_x_water, mut seam_x_terrain) = (0usize, 0usize);
    let (mut seam_z_water, mut seam_z_terrain) = (0usize, 0usize);
    let (mut seam_max_water_diff, mut seam_max_terrain_diff) = (0.0_f64, 0.0_f64);

    for lz in 0..TILE_CELLS {
        let bz = RASTER_HALO + lz;
        for dx in 0..8usize {
            let l_idx = bz * BUF_SIDE + (RASTER_HALO + TILE_CELLS + dx);
            let r_idx = bz * BUF_SIDE + (RASTER_HALO + dx);
            let (wl, wr) = (tile_left.buf_water[l_idx], tile_center.buf_water[r_idx]);
            let w_diff = match (wl.is_finite(), wr.is_finite()) {
                (false, false) => 0.0,
                (true, true) => (wl - wr).abs(),
                _ => 999.0,
            };
            if w_diff > 1e-4 || tile_left.buf_kind[l_idx] != tile_center.buf_kind[r_idx] {
                seam_x_water += 1;
                if w_diff < 500.0 {
                    seam_max_water_diff = seam_max_water_diff.max(w_diff);
                }
            }
            let t_diff = (tile_left.buf_terrain[l_idx] - tile_center.buf_terrain[r_idx]).abs();
            if t_diff > 1e-3 {
                seam_x_terrain += 1;
                seam_max_terrain_diff = seam_max_terrain_diff.max(t_diff);
            }
        }
    }
    for lx in 0..TILE_CELLS {
        let bx = RASTER_HALO + lx;
        for dz in 0..8usize {
            let t_idx = (RASTER_HALO + TILE_CELLS + dz) * BUF_SIDE + bx;
            let c_idx = (RASTER_HALO + dz) * BUF_SIDE + bx;
            let (wt, wc) = (tile_top.buf_water[t_idx], tile_center.buf_water[c_idx]);
            let w_diff = match (wt.is_finite(), wc.is_finite()) {
                (false, false) => 0.0,
                (true, true) => (wt - wc).abs(),
                _ => 999.0,
            };
            if w_diff > 1e-4 || tile_top.buf_kind[t_idx] != tile_center.buf_kind[c_idx] {
                seam_z_water += 1;
                if w_diff < 500.0 {
                    seam_max_water_diff = seam_max_water_diff.max(w_diff);
                }
            }
            let t_diff = (tile_top.buf_terrain[t_idx] - tile_center.buf_terrain[c_idx]).abs();
            if t_diff > 1e-3 {
                seam_z_terrain += 1;
                seam_max_terrain_diff = seam_max_terrain_diff.max(t_diff);
            }
        }
    }
    let seam_mismatches_water = seam_x_water + seam_z_water;
    let seam_mismatches_terrain = seam_x_terrain + seam_z_terrain;

    let mut leak_flags = vec![false; map_n];
    let (mut leak_cells, mut leak_pairs) = (0usize, 0usize);
    for idx in 0..map_n {
        let lvl = water_map[idx];
        if !lvl.is_finite() {
            continue;
        }
        let (ix, iy) = ((idx % map_side) as i32, (idx / map_side) as i32);
        let mut step = flow_map[idx] != FlowClass::Calm;
        if !step {
            for &(dx, dz) in &[(1_i32, 0), (-1, 0), (0, 1), (0, -1)] {
                let (nx, nz) = (ix + dx, iy + dz);
                if nx < 0 || nz < 0 || nx >= map_side as i32 || nz >= map_side as i32 {
                    continue;
                }
                let m = nz as usize * map_side + nx as usize;
                if water_map[m].is_finite() && water_map[m].round() as i32 > lvl.round() as i32 {
                    step = true;
                    break;
                }
            }
        }
        let req = if step { lvl } else { lvl - 1.0 };
        for dz in -1_i32..=1 {
            for dx in -1_i32..=1 {
                if dx == 0 && dz == 0 {
                    continue;
                }
                let (nx, nz) = (ix + dx, iy + dz);
                if nx < 0 || nz < 0 || nx >= map_side as i32 || nz >= map_side as i32 {
                    continue;
                }
                let nidx = nz as usize * map_side + nx as usize;
                if !water_map[nidx].is_finite()
                    && terrain_map[nidx] >= SEA_LEVEL - 1.0
                    && terrain_map[nidx] < req - 1e-9
                {
                    leak_pairs += 1;
                    if !leak_flags[nidx] {
                        leak_flags[nidx] = true;
                        leak_cells += 1;
                    }
                }
            }
        }
    }

    if leak_cells > 0 {
        let mut shown = 0usize;
        for idx in 0..map_n {
            if !leak_flags[idx] {
                continue;
            }
            let (ix, iy) = ((idx % map_side) as i32, (idx / map_side) as i32);
            let mut best_lvl = f64::NEG_INFINITY;
            let mut best_nb = 0usize;
            for dz in -1_i32..=1 {
                for dx in -1_i32..=1 {
                    let (nx, nz) = (ix + dx, iy + dz);
                    if nx < 0 || nz < 0 || nx >= map_side as i32 || nz >= map_side as i32 {
                        continue;
                    }
                    let nidx = nz as usize * map_side + nx as usize;
                    if water_map[nidx].is_finite() && water_map[nidx] > best_lvl {
                        best_lvl = water_map[nidx];
                        best_nb = nidx;
                    }
                }
            }
            let wx = (tx0 * TILE_BLOCKS) + ix * 2;
            let wz = (tz0 * TILE_BLOCKS) + iy * 2;
            println!(
                "[{region}] LEAK cell world=({wx},{wz}) terrain={:.2} dry={:.2} | nb kind={:?} body={:?} lvl={:.2} bed={:.2}",
                terrain_map[idx],
                dry_map[idx],
                kind_map[best_nb],
                body_map[best_nb],
                best_lvl,
                bed_map[best_nb]
            );
            shown += 1;
            if shown >= 12 {
                break;
            }
        }
    }

    // Берега рек (аудит 0_5_2): высота самой крутой стены у каждой водной
    // клетки реки, риск земляного потолка (исходная поверхность намного
    // выше зеркала) и сухие разрывы русла.
    let (mut bank_n, mut bank_ge6, mut bank_ge9, mut bank_sum) = (0usize, 0usize, 0usize, 0.0_f64);
    let (mut roof_risk_cells, mut dry_gap_cells, mut well_cells) = (0usize, 0usize, 0usize);
    for idx in 0..map_n {
        let lvl = water_map[idx];
        if lvl.is_finite() && dry_map[idx] >= SEA_LEVEL {
            let (ix, iy) = ((idx % map_side) as i32, (idx / map_side) as i32);
            let mut wall = 0.0_f64;
            for dz in -1_i32..=1 {
                for dx in -1_i32..=1 {
                    if dx == 0 && dz == 0 {
                        continue;
                    }
                    let (nx, nz) = (ix + dx, iy + dz);
                    if nx < 0 || nz < 0 || nx >= map_side as i32 || nz >= map_side as i32 {
                        continue;
                    }
                    let nidx = nz as usize * map_side + nx as usize;
                    if !water_map[nidx].is_finite() && terrain_map[nidx] >= SEA_LEVEL {
                        wall = wall.max(terrain_map[nidx] - lvl);
                    }
                }
            }
            if kind_map[idx] == SurfaceKind::River {
                bank_n += 1;
                bank_sum += wall;
                if wall >= 6.0 {
                    bank_ge6 += 1;
                }
                if wall >= 9.0 {
                    bank_ge9 += 1;
                }
                if dry_map[idx] - lvl > 7.0 {
                    roof_risk_cells += 1;
                }
                if lvl <= SEA_LEVEL + 1e-6 {
                    // Река на уровне моря — кандидат в «колодцы» из аудита.
                    well_cells += 1;
                }
            }
        } else if !wadi_map[idx]
            && !island_map[idx]
            && dry_map[idx] >= SEA_LEVEL
            && terrain_map[idx] >= SEA_LEVEL
        {
            // Сухая клетка между двумя клетками речного воды — разрыв русла.
            let (ix, iy) = ((idx % map_side) as i32, (idx / map_side) as i32);
            let river_at = |x: i32, z: i32| -> Option<f64> {
                if x < 0 || z < 0 || x >= map_side as i32 || z >= map_side as i32 {
                    return None;
                }
                let nidx = z as usize * map_side + x as usize;
                let l = water_map[nidx];
                if l.is_finite() && kind_map[nidx] == SurfaceKind::River {
                    Some(l)
                } else {
                    None
                }
            };
            let ew = river_at(ix - 1, iy).zip(river_at(ix + 1, iy));
            let ns = river_at(ix, iy - 1).zip(river_at(ix, iy + 1));
            let is_gap = ew.is_some_and(|(a, b)| (a - b).abs() < 4.0)
                || ns.is_some_and(|(a, b)| (a - b).abs() < 4.0);
            if is_gap {
                if dry_gap_cells < 5 {
                    let wx = (tx0 * TILE_BLOCKS) + ix * 2;
                    let wz = (tz0 * TILE_BLOCKS) + iy * 2;
                    println!(
                        "[{region}] DRY_GAP world=({wx},{wz}) dry={:.2} terrain={:.2} ew={ew:?} ns={ns:?}",
                        dry_map[idx], terrain_map[idx]
                    );
                }
                dry_gap_cells += 1;
            }
        }
    }
    let bank_avg = if bank_n > 0 {
        bank_sum / bank_n as f64
    } else {
        0.0
    };
    let bank_ge6_pct = if bank_n > 0 {
        bank_ge6 as f64 / bank_n as f64 * 100.0
    } else {
        0.0
    };
    let bank_ge9_pct = if bank_n > 0 {
        bank_ge9 as f64 / bank_n as f64 * 100.0
    } else {
        0.0
    };
    println!(
        "[{region}] BANKS: river_cells={} wall_avg={bank_avg:.2} wall>=6: {bank_ge6} ({bank_ge6_pct:.2}%) wall>=9: {bank_ge9} ({bank_ge9_pct:.2}%) | roof_risk={roof_risk_cells} dry_gaps={dry_gap_cells} sea_level_river={well_cells}",
        bank_n
    );

    // Визуальные метрики на уровне блоков (для сравнения с .mca 0_5_4_2 / 0_5_4_3).
    let print_visual_stats = |label: &str, bx0: i32, bz0: i32, bx1: i32, bz1: i32| {
        let mut wet_pairs = 0usize;
        let mut wet_steps = 0usize;
        let mut river_pairs = 0usize;
        let mut river_steps = 0usize;
        let mut humps = 0usize;
        let mut bank_edges = 0usize;
        let mut wall_ge2 = 0usize;
        let mut calm_bank_edges = 0usize;
        let mut calm_wall_ge2 = 0usize;
        let mut edge_total = 0usize;
        let mut edge_d1 = 0usize;
        let mut calm_edge_total = 0usize;
        let mut calm_edge_d1 = 0usize;
        let mut calm_levels = std::collections::BTreeMap::<i32, usize>::new();
        let mut bed_counts = std::collections::BTreeMap::<&'static str, usize>::new();
        let mut shore_counts = std::collections::BTreeMap::<&'static str, usize>::new();
        let mut calm_bed_n = 0usize;
        let mut calm_shore_n = 0usize;

        let world_x0 = tx0 * TILE_BLOCKS;
        let world_z0 = tz0 * TILE_BLOCKS;
        let in_box = |ix: i32, iy: i32| -> bool {
            let wx = world_x0 + ix * 2;
            let wz = world_z0 + iy * 2;
            wx >= bx0 && wx <= bx1 && wz >= bz0 && wz <= bz1
        };
        let mat_name = |m: BedMaterial| -> &'static str {
            match m {
                BedMaterial::None => "dirt",
                BedMaterial::Sand => "sand",
                BedMaterial::Gravel => "gravel",
                BedMaterial::Clay => "clay",
                BedMaterial::Cobble => "cobble",
                BedMaterial::Mud => "mud",
                BedMaterial::Moss => "moss",
                BedMaterial::Tuff => "tuff",
                BedMaterial::Salt => "salt",
                BedMaterial::Underwash => "underwash",
            }
        };

        for iy in 0..(map_side as i32) {
            for ix in 0..(map_side as i32) {
                if !in_box(ix, iy) {
                    continue;
                }
                let idx = iy as usize * map_side + ix as usize;
                let lvl = water_map[idx];
                if !lvl.is_finite() || dry_map[idx] < SEA_LEVEL {
                    continue;
                }
                let li = lvl.round() as i32;
                let bi = (bed_map[idx].floor() as i32).min(li - 1);
                let is_river =
                    kind_map[idx] == SurfaceKind::River && body_map[idx] == WaterBody::River;
                let is_calm_low = is_river && flow_map[idx] == FlowClass::Calm && lvl < 125.0;
                let wx = world_x0 + ix * 2;
                let wz = world_z0 + iy * 2;
                if is_calm_low {
                    *calm_levels.entry(li).or_default() += 1;
                    let col = WaterColumn {
                        level: li,
                        bed: bi,
                        kind: kind_map[idx],
                        body: body_map[idx],
                        flow: flow_map[idx],
                        bed_mat: bed_mat_map[idx],
                        shore_mat: shore_mat_map[idx],
                        shore_level: li as u16,
                        ..WaterColumn::default()
                    };
                    let bm = ab_water::resolved_bed_material(seed as u64, wx, wz, &col)
                        .unwrap_or(BedMaterial::None);
                    *bed_counts.entry(mat_name(bm)).or_default() += 1;
                    calm_bed_n += 1;
                }
                // Neighbor steps & humps
                for &(dx, dz) in &[(1, 0), (0, 1)] {
                    let (nx, nz) = (ix + dx, iy + dz);
                    if nx >= 0 && nz >= 0 && nx < map_side as i32 && nz < map_side as i32 {
                        let nidx = nz as usize * map_side + nx as usize;
                        let nl = water_map[nidx];
                        if nl.is_finite() && dry_map[nidx] >= SEA_LEVEL {
                            let nli = nl.round() as i32;
                            wet_pairs += 1;
                            if nli != li {
                                wet_steps += 1;
                            }
                            if is_river && kind_map[nidx] == SurfaceKind::River {
                                river_pairs += 1;
                                if nli != li {
                                    river_steps += 1;
                                }
                            }
                        }
                    }
                    let (px, pz) = (ix - dx, iy - dz);
                    if px >= 0 && pz >= 0 && nx < map_side as i32 && nz < map_side as i32 {
                        let pidx = pz as usize * map_side + px as usize;
                        let nidx = nz as usize * map_side + nx as usize;
                        if water_map[pidx].is_finite() && water_map[nidx].is_finite() {
                            let pli = water_map[pidx].round() as i32;
                            let nli = water_map[nidx].round() as i32;
                            if li > pli && li > nli {
                                humps += 1;
                            }
                        }
                    }
                }
                // Edge depth & banks
                let mut is_edge = false;
                for &(dx, dz) in &[(1, 0), (-1, 0), (0, 1), (0, -1)] {
                    let (nx, nz) = (ix + dx, iy + dz);
                    if nx < 0 || nz < 0 || nx >= map_side as i32 || nz >= map_side as i32 {
                        continue;
                    }
                    let nidx = nz as usize * map_side + nx as usize;
                    if water_map[nidx].is_finite() || terrain_map[nidx] < SEA_LEVEL {
                        continue;
                    }
                    is_edge = true;
                    let ti = terrain_map[nidx].round() as i32;
                    if is_river {
                        bank_edges += 1;
                        if ti - li >= 2 {
                            wall_ge2 += 1;
                        }
                    }
                    if is_calm_low {
                        calm_bank_edges += 1;
                        if ti - li >= 2 {
                            calm_wall_ge2 += 1;
                        }
                        if ti <= li {
                            let nwx = world_x0 + nx * 2;
                            let nwz = world_z0 + nz * 2;
                            let scol = WaterColumn {
                                level: WaterColumn::NONE,
                                bed: 0,
                                kind: SurfaceKind::Land,
                                body: WaterBody::Land,
                                flow: FlowClass::Calm,
                                bed_mat: bed_mat_map[idx],
                                shore_mat: shore_mat_map[idx],
                                shore_level: li as u16,
                                ..WaterColumn::default()
                            };
                            let sm = ab_water::resolved_shore_material(
                                seed as u64,
                                nwx,
                                nwz,
                                &scol,
                                false,
                            );
                            let label = match sm {
                                Some(m) => mat_name(m),
                                None => "grass/native",
                            };
                            *shore_counts.entry(label).or_default() += 1;
                        } else {
                            *shore_counts.entry("grass/native").or_default() += 1;
                        }
                        calm_shore_n += 1;
                    }
                }
                if is_edge && is_river {
                    edge_total += 1;
                    if li - bi == 1 {
                        edge_d1 += 1;
                    }
                    if is_calm_low {
                        calm_edge_total += 1;
                        if li - bi == 1 {
                            calm_edge_d1 += 1;
                        }
                    }
                }
            }
        }
        let fmt_pct = |a: usize, b: usize| {
            if b > 0 {
                100.0 * a as f64 / b as f64
            } else {
                0.0
            }
        };
        let bed_str: Vec<String> = bed_counts
            .iter()
            .map(|(k, v)| format!("{k}:{:.1}%", fmt_pct(*v, calm_bed_n)))
            .collect();
        let shore_str: Vec<String> = shore_counts
            .iter()
            .map(|(k, v)| format!("{k}:{:.1}%", fmt_pct(*v, calm_shore_n)))
            .collect();
        println!(
            "[{region}][{label}] wet_steps={}/{} ({:.2}%) river_steps={}/{} ({:.2}%) humps={} | wall>=2: river={:.1}% calm={:.1}% | edge_d1: river={:.1}% calm={:.1}% | calm_lvls={}",
            wet_steps,
            wet_pairs,
            fmt_pct(wet_steps, wet_pairs),
            river_steps,
            river_pairs,
            fmt_pct(river_steps, river_pairs),
            humps,
            fmt_pct(wall_ge2, bank_edges),
            fmt_pct(calm_wall_ge2, calm_bank_edges),
            fmt_pct(edge_d1, edge_total),
            fmt_pct(calm_edge_d1, calm_edge_total),
            calm_levels.len(),
        );
        println!(
            "[{region}][{label}] calm_bed(n={})=[{}] | calm_shore(n={})=[{}]",
            calm_bed_n,
            bed_str.join(" "),
            calm_shore_n,
            shore_str.join(" "),
        );
    };
    print_visual_stats(
        "full",
        tx0 * TILE_BLOCKS,
        tz0 * TILE_BLOCKS,
        (tx0 + 4) * TILE_BLOCKS - 1,
        (tz0 + 4) * TILE_BLOCKS - 1,
    );
    if tx0 * TILE_BLOCKS <= -128
        && (tx0 + 4) * TILE_BLOCKS >= 192
        && tz0 * TILE_BLOCKS <= -256
        && (tz0 + 4) * TILE_BLOCKS >= 64
    {
        print_visual_stats("spawn_mca", -128, -256, 192, 64);
    }
    if tx0 * TILE_BLOCKS <= 0
        && (tx0 + 4) * TILE_BLOCKS >= 120
        && tz0 * TILE_BLOCKS <= -200
        && (tz0 + 4) * TILE_BLOCKS >= -80
    {
        print_visual_stats("view_58_-131", -6, -195, 122, -67);
    }

    let (
        mut fresh_cells,
        mut river_cells,
        mut lake_cells,
        mut oxbow_cells,
        mut swamp_cells,
        mut salt_cells,
        mut estuary_cells,
        mut wadi_cells,
        mut rapid_cells,
        mut carved_cells,
    ) = (
        0usize, 0usize, 0usize, 0usize, 0usize, 0usize, 0usize, 0usize, 0usize, 0usize,
    );
    let (mut carved_sum, mut carved_max) = (0.0_f64, 0.0_f64);
    let (mut plunge_cells, mut island_cells, mut braided_cells, mut cascade_cells) =
        (0usize, 0usize, 0usize, 0usize);
    for i in 0..map_n {
        if dry_map[i] >= SEA_LEVEL && terrain_map[i] < dry_map[i] - 1e-6 {
            let d = dry_map[i] - terrain_map[i];
            carved_cells += 1;
            carved_sum += d;
            carved_max = carved_max.max(d);
        }
        if wadi_map[i] && !water_map[i].is_finite() {
            wadi_cells += 1;
        }
        // Низкие островки/косы: устьевые песчаные и гравийные косы
        // переплетённых рек (верх выше моря + 1.5 — это бары предгорий).
        if island_map[i] && !water_map[i].is_finite() {
            island_cells += 1;
            if terrain_map[i] > SEA_LEVEL + 1.5 {
                braided_cells += 1;
            }
        }
        if water_map[i].is_finite() && dry_map[i] >= SEA_LEVEL {
            fresh_cells += 1;
            if is_estuary_cell(water_map[i], body_map[i], kind_map[i]) {
                estuary_cells += 1;
            }
            match body_map[i] {
                WaterBody::Oxbow => oxbow_cells += 1,
                WaterBody::Swamp => swamp_cells += 1,
                WaterBody::SaltLake => salt_cells += 1,
                WaterBody::River => {
                    river_cells += 1;
                    match flow_map[i] {
                        FlowClass::Plunge => {
                            plunge_cells += 1;
                            rapid_cells += 1;
                        }
                        FlowClass::Cascade => {
                            cascade_cells += 1;
                            rapid_cells += 1;
                        }
                        FlowClass::Rapid | FlowClass::FallTop => {
                            rapid_cells += 1;
                        }
                        _ => {}
                    }
                }
                _ => {
                    if kind_map[i] == SurfaceKind::Swamp {
                        swamp_cells += 1;
                    } else if kind_map[i] == SurfaceKind::SaltLake {
                        salt_cells += 1;
                    } else {
                        lake_cells += 1;
                    }
                }
            }
        }
    }
    if carved_cells > 0 {
        let mut mi = 0usize;
        let mut md = 0.0_f64;
        for i in 0..map_n {
            if dry_map[i] >= SEA_LEVEL && terrain_map[i] < dry_map[i] - 1e-6 {
                let d = dry_map[i] - terrain_map[i];
                if d > md {
                    md = d;
                    mi = i;
                }
            }
        }
        let (mix_i, miy) = ((mi % map_side) as i32, (mi / map_side) as i32);
        let wx = (tx0 * TILE_BLOCKS) + mix_i * 2;
        let wz = (tz0 * TILE_BLOCKS) + miy * 2;
        println!(
            "[{region}] MAX CARVE at world=({wx},{wz}) depth={:.2} dry={:.2} terrain={:.2} water={:.2} kind={:?} body={:?} flow={:?} bed={:.2} bed_mat={:?}",
            md,
            dry_map[mi],
            terrain_map[mi],
            water_map[mi],
            kind_map[mi],
            body_map[mi],
            flow_map[mi],
            bed_map[mi],
            bed_mat_map[mi]
        );
    }
    let warm_avg = tile_times[1..].iter().sum::<f64>() / (tile_times.len() - 1).max(1) as f64;
    let pct = |n: usize| n as f64 / map_n as f64 * 100.0;
    let carved_avg = if carved_cells > 0 {
        carved_sum / carved_cells as f64
    } else {
        0.0
    };

    println!(
        "[{region}] SEAM AUDIT (fresh empty WorldEngine): X={} water={} terrain={} | Z={} water={} terrain={} | max_w_diff={:.4} max_t_diff={:.4} ({:.0} ms)",
        tx_center * TILE_BLOCKS,
        seam_x_water,
        seam_x_terrain,
        tz_center * TILE_BLOCKS,
        seam_z_water,
        seam_z_terrain,
        seam_max_water_diff,
        seam_max_terrain_diff,
        t_audit.elapsed().as_secs_f64() * 1000.0
    );
    println!(
        "[{region}] LEAKS={} (pairs={}) | fresh={:.2}% (river={} estuary={} lake={} oxbow={} swamp={} salt={} wadi={} rapid={} plunge={} cascade={}) | islands={} (braided={}) | carve: avg={:.2}b max={:.2}b (cells={})",
        leak_cells,
        leak_pairs,
        pct(fresh_cells),
        river_cells,
        estuary_cells,
        lake_cells,
        oxbow_cells,
        swamp_cells,
        salt_cells,
        wadi_cells,
        rapid_cells,
        plunge_cells,
        cascade_cells,
        island_cells,
        braided_cells,
        carved_avg,
        carved_max,
        carved_cells
    );
    println!(
        "[{region}] watersheds: narrowed={}/{} river_lakes={} | tile stats: oxbows={} swamps={} salt={} wadi={} estuaries={} | tiles: first={:.1}ms warm_avg={:.1}ms | total={:.2}s",
        sum_narrowed,
        sum_stations,
        sum_river_lakes,
        sum_oxbows,
        sum_swamps,
        sum_salt,
        sum_wadi,
        sum_estuaries,
        tile_times[0],
        warm_avg,
        t_all.elapsed().as_secs_f64()
    );
    println!("[{region}] PROFILE: {}", ab_water::profile_summary());

    let dir = Path::new(&out_dir);
    write_png(
        &dir.join(format!("{region}_dry.png")),
        &render_seamless(
            map_side,
            &dry_map,
            &water_map,
            &bed_map,
            &kind_map,
            &body_map,
            &flow_map,
            &wadi_map,
            &leak_flags,
            false,
            false,
        ),
    )?;
    write_png(
        &dir.join(format!("{region}_seamless.png")),
        &render_seamless(
            map_side,
            &terrain_map,
            &water_map,
            &bed_map,
            &kind_map,
            &body_map,
            &flow_map,
            &wadi_map,
            &leak_flags,
            true,
            false,
        ),
    )?;
    write_png(
        &dir.join(format!("{region}_seamless_grid.png")),
        &render_seamless(
            map_side,
            &terrain_map,
            &water_map,
            &bed_map,
            &kind_map,
            &body_map,
            &flow_map,
            &wadi_map,
            &leak_flags,
            true,
            true,
        ),
    )?;
    write_png(
        &dir.join(format!("{region}_materials.png")),
        &render_materials(
            seed,
            tx0,
            tz0,
            map_side,
            &terrain_map,
            &water_map,
            &bed_map,
            &kind_map,
            &body_map,
            &flow_map,
            &bed_mat_map,
            &shore_mat_map,
            &wadi_map,
            &leak_flags,
        ),
    )?;

    let mode_str = match mode {
        Mode::Gameplay => "gameplay",
        Mode::Scientific => "scientific",
    };
    let metrics = format!(
        "{{\n  \"region\": \"{region}\",\n  \"seed\": {seed},\n  \"mode\": \"{mode_str}\",\n  \"seam_x\": {},\n  \"seam_z\": {},\n  \"seam_x_mismatches_water\": {seam_x_water},\n  \"seam_x_mismatches_terrain\": {seam_x_terrain},\n  \"seam_z_mismatches_water\": {seam_z_water},\n  \"seam_z_mismatches_terrain\": {seam_z_terrain},\n  \"seam_mismatches_water\": {seam_mismatches_water},\n  \"seam_mismatches_terrain\": {seam_mismatches_terrain},\n  \"leaks_cells\": {leak_cells},\n  \"leaks_pairs\": {leak_pairs},\n  \"fresh_water_pct\": {:.3},\n  \"river_cells\": {river_cells},\n  \"estuary_cells\": {estuary_cells},\n  \"lake_cells\": {lake_cells},\n  \"oxbow_cells\": {oxbow_cells},\n  \"swamp_cells\": {swamp_cells},\n  \"salt_lake_cells\": {salt_cells},\n  \"wadi_cells\": {wadi_cells},\n  \"rapid_cells\": {rapid_cells},\n  \"plunge_cells\": {plunge_cells},\n  \"cascade_cells\": {cascade_cells},\n  \"island_cells\": {island_cells},\n  \"braided_cells\": {braided_cells},\n  \"river_pct\": {:.3},\n  \"lake_pct\": {:.3},\n  \"swamp_pct\": {:.3},\n  \"salt_pct\": {:.3},\n  \"oxbow_pct\": {:.3},\n  \"wadi_pct\": {:.3},\n  \"carved_avg_depth\": {:.3},\n  \"carved_max_depth\": {:.3},\n  \"bank_wall_avg\": {bank_avg:.3},\n  \"bank_wall_ge6\": {bank_ge6},\n  \"bank_wall_ge6_pct\": {bank_ge6_pct:.3},\n  \"bank_wall_ge9\": {bank_ge9},\n  \"bank_wall_ge9_pct\": {bank_ge9_pct:.3},\n  \"bank_river_cells\": {bank_n},\n  \"roof_risk_cells\": {roof_risk_cells},\n  \"dry_gap_cells\": {dry_gap_cells},\n  \"sea_level_river_cells\": {well_cells},\n  \"narrowed_stations\": {sum_narrowed},\n  \"total_stations\": {sum_stations},\n  \"river_lakes\": {sum_river_lakes},\n  \"first_tile_ms\": {:.1},\n  \"warm_tile_avg_ms\": {:.1},\n  \"total_ms\": {:.1}\n}}\n",
        tx_center * TILE_BLOCKS,
        tz_center * TILE_BLOCKS,
        pct(fresh_cells),
        pct(river_cells),
        pct(lake_cells),
        pct(swamp_cells),
        pct(salt_cells),
        pct(oxbow_cells),
        pct(wadi_cells),
        carved_avg,
        carved_max,
        tile_times[0],
        warm_avg,
        t_all.elapsed().as_secs_f64() * 1000.0
    );
    fs::write(dir.join(format!("{region}_metrics.json")), metrics)
        .map_err(|e| format!("metrics: {e}"))?;
    Ok(())
}

// ---------------------------------------------------------------------------
// scan-biomes
// ---------------------------------------------------------------------------

fn scan_biomes() -> Result<(), String> {
    let seed = 42_i64;
    let g = Generator::new(seed, Mode::Gameplay, DEFAULT_VERSION)
        .map_err(|e| format!("generator: {e}"))?;
    let mut desert: Option<(i32, i32, f64, f64, f64)> = None;
    let mut snow: Option<(i32, i32, f64, f64, f64)> = None;
    let mut plain_candidates: Vec<(i32, i32, f64, f64, f64)> = Vec::new();

    let range = 10240_i32;
    let step = 512_i32;
    let mut x = -range;
    while x <= range {
        let mut z = -range;
        while z <= range {
            if let Some(cl) = g.climate_sample(f64::from(x), f64::from(z)) {
                let h = g
                    .dry_surface_at(f64::from(x), f64::from(z))
                    .ok()
                    .flatten()
                    .unwrap_or(SEA_LEVEL);
                let land = h >= SEA_LEVEL + 0.5;
                if land {
                    let t = cl.temperature.t_c;
                    let ratio = cl.precip.ratio;
                    let p = cl.precip.p_mm;
                    if ratio >= 2.0 && t >= 12.0 && h >= SEA_LEVEL + 2.0 {
                        let score = ratio + 0.002 * p;
                        if desert.is_none_or(|d| score > d.4) {
                            desert = Some((x, z, t, ratio, score));
                        }
                    }
                    if t <= -2.0 && h >= SEA_LEVEL + 1.0 && p >= 250.0 {
                        let score = -t;
                        if snow.is_none_or(|s| score > s.4) {
                            snow = Some((x, z, t, p, score));
                        }
                    }
                    if t >= 4.0
                        && ratio < 0.88
                        && p >= 650.0
                        && h >= SEA_LEVEL
                        && h <= SEA_LEVEL + 4.5
                    {
                        plain_candidates.push((x, z, t, ratio, p));
                    }
                }
            }
            z += step;
        }
        x += step;
    }

    println!("[scan-biomes] seed={seed} mode=gameplay");
    match desert {
        Some((x, z, t, ratio, _)) => {
            println!("[scan-biomes] desert: {x} {z}  (t_c={t:.1}, ratio={ratio:.2})")
        }
        None => println!("[scan-biomes] desert: NOT FOUND"),
    }
    match snow {
        Some((x, z, t, p, _)) => println!("[scan-biomes] snow: {x} {z}  (t_c={t:.1}, p_mm={p:.0})"),
        None => println!("[scan-biomes] snow: NOT FOUND"),
    }
    plain_candidates.sort_by(|a, b| b.4.total_cmp(&a.4));
    let vt = vanilla_terrain::VanillaTerrain::new(seed)?;
    let mut plains: Vec<(i32, i32, f64, f64, f64, usize)> = Vec::new();
    let side = 64usize;
    let pad = 8i32;
    for (x, z, _t, _ratio, _p) in plain_candidates.iter().take(80) {
        if plains.len() >= 5 {
            break;
        }
        let gx_center = x.div_euclid(2);
        let gz_center = z.div_euclid(2);
        let x0 = (gx_center - 32) * 2;
        let z0 = (gz_center - 32) * 2;
        let ys = vt.surface_rect_dry(&g, Mode::Gameplay, x0, z0, side, side, 2);
        let mut good: Vec<(usize, usize)> = Vec::new();
        for lz in pad as usize..(side - pad as usize) {
            for lx in pad as usize..(side - pad as usize) {
                let h = f64::from(ys[lz * side + lx]);
                if h < SEA_LEVEL || h > SEA_LEVEL + 4.5 {
                    continue;
                }
                let mut lo = h;
                let mut hi = h;
                for dz in -pad..=pad {
                    let row = (lz as i32 + dz) as usize * side;
                    for dx in -pad..=pad {
                        let v = f64::from(ys[row + (lx as i32 + dx) as usize]);
                        lo = lo.min(v);
                        hi = hi.max(v);
                    }
                }
                if hi - lo <= 2.5 {
                    good.push((lx, lz));
                }
            }
        }
        if good.is_empty() {
            continue;
        }
        let (lx, lz) = good[good.len() / 2];
        let cell_gx = gx_center - 32 + lx as i32;
        let cell_gz = gz_center - 32 + lz as i32;
        let wx = cell_gx * 2 + 1;
        let wz = cell_gz * 2 + 1;
        if let Some(cl) = g.climate_sample(f64::from(wx), f64::from(wz))
            && cl.temperature.t_c >= 4.0
            && cl.precip.ratio < 0.88
            && cl.precip.p_mm >= 650.0
        {
            plains.push((
                wx,
                wz,
                cl.temperature.t_c,
                cl.precip.ratio,
                cl.precip.p_mm,
                good.len(),
            ));
        }
    }
    if plains.is_empty() {
        println!("[scan-biomes] plain_swamp: NOT FOUND");
    } else {
        for (x, z, t, ratio, p, good) in plains {
            println!(
                "[scan-biomes] plain_swamp: {x} {z}  (t_c={t:.1}, ratio={ratio:.2}, p_mm={p:.0}, flat_cells={good})"
            );
        }
    }

    for (label, s, mode) in [
        ("seed1337", 1337_i64, Mode::Gameplay),
        ("scientific", 42_i64, Mode::Scientific),
    ] {
        match find_river_point(s, mode) {
            Some((wx, wz, q)) => {
                println!(
                    "[scan-biomes] {label}: {wx:.0} {wz:.0}  (seed={s}, mode={mode:?}, q={q:.1})"
                );
            }
            None => println!("[scan-biomes] {label}: NOT FOUND"),
        }
    }
    Ok(())
}

fn find_river_point(seed: i64, mode: Mode) -> Option<(f64, f64, f64)> {
    let g = Generator::new(seed, mode, DEFAULT_VERSION).ok()?;
    let l = g.params().block.l_blocks;
    let shift = g.spawn_shift();
    let center_l = g.macro_point(0.0, 0.0);
    let radius_l = 9000.0 / l + max_query_radius_l(g.params()) + 2.0;
    let plates = plates_near(center_l, radius_l, g.seed(), g.params());
    let mut best: Option<(f64, f64, f64)> = None;
    for plate in &plates {
        let Ok(net) = g.drainage_network(plate) else {
            continue;
        };
        let channels = net.channels();
        for ri in 0..channels.reaches().len() {
            let reach = &channels.reaches()[ri];
            if reach.kind != ReachKind::Channel {
                continue;
            }
            let segs = channels.reach_segments(ri);
            if segs.is_empty() {
                continue;
            }
            let seg = &segs[segs.len() / 2];
            let px = 0.5 * (seg.a.point.x + seg.b.point.x);
            let pz = 0.5 * (seg.a.point.z + seg.b.point.z);
            let wx = (px - shift.x) * l;
            let wz = (pz - shift.z) * l;
            if wx.abs() > 12000.0 || wz.abs() > 12000.0 {
                continue;
            }
            let q = seg.a.discharge_mm_l2.max(seg.b.discharge_mm_l2);
            if best.is_none_or(|b| q > b.2) {
                best = Some((wx, wz, q));
            }
        }
    }
    best
}

// ---------------------------------------------------------------------------
// probe: точечная диагностика водных клеток в прямоугольнике мировых блоков
// ---------------------------------------------------------------------------

fn run_probe(args: &[String]) -> Result<(), String> {
    let mut seed = 42_i64;
    let mut mode = Mode::Gameplay;
    let mut verbose = false;
    let mut positionals: Vec<i64> = Vec::new();
    let mut i = 2_usize;
    while i < args.len() {
        match args[i].as_str() {
            "--seed" => {
                i += 1;
                let v = args.get(i).ok_or("probe: --seed требует значение")?;
                seed = v.parse().map_err(|e| format!("seed: {e}"))?;
            }
            "--scientific" => mode = Mode::Scientific,
            "--gameplay" => mode = Mode::Gameplay,
            "--verbose" => verbose = true,
            other => positionals.push(
                other
                    .parse()
                    .map_err(|e| format!("probe: не число '{other}': {e}"))?,
            ),
        }
        i += 1;
    }
    if positionals.len() < 2 {
        return Err("probe X0 Z0 [X1 Z1] [--verbose] [--seed S]".to_owned());
    }
    let x0 = positionals[0];
    let z0 = positionals[1];
    let x1 = *positionals.get(2).unwrap_or(&positionals[0]);
    let z1 = *positionals.get(3).unwrap_or(&positionals[1]);
    let (x0, x1) = if x0 <= x1 { (x0, x1) } else { (x1, x0) };
    let (z0, z1) = if z0 <= z1 { (z0, z1) } else { (z1, z0) };
    if x1 - x0 > 1024 || z1 - z0 > 1024 {
        return Err("probe: окно больше 1024 блоков".to_owned());
    }
    let version = DEFAULT_VERSION;
    let mut engine = WorldEngine::new(seed, mode, version)?;
    ab_water::reset_profile();

    let (tx0, tx1) = (
        x0.div_euclid(i64::from(TILE_BLOCKS)),
        x1.div_euclid(i64::from(TILE_BLOCKS)),
    );
    let (tz0, tz1) = (
        z0.div_euclid(i64::from(TILE_BLOCKS)),
        z1.div_euclid(i64::from(TILE_BLOCKS)),
    );
    let mut tiles: std::collections::HashMap<(i64, i64), _> = std::collections::HashMap::new();
    for tz in tz0..=tz1 {
        for tx in tx0..=tx1 {
            tiles.insert((tx, tz), engine.build_tile(tx as i32, tz as i32));
        }
    }

    println!(
        "[probe] seed={seed} mode={mode:?} box X=[{x0}..{x1}] Z=[{z0}..{z1}] tiles {}",
        tiles.len()
    );
    let (mut wet, mut dry, mut wadi_n, mut island_n) = (0usize, 0usize, 0usize, 0usize);
    let (mut lvl_min, mut lvl_max, mut lvl_sum) = (f64::INFINITY, f64::NEG_INFINITY, 0.0_f64);
    let (mut well_river, mut bank_ge6, mut bank_n, mut bank_sum) = (0usize, 0usize, 0usize, 0.0);
    let mut kinds: Vec<((SurfaceKind, WaterBody), usize)> = Vec::new();
    let bank_wall_at = |wx: i64, wz: i64, lvl: f64| -> f64 {
        let mut wall = 0.0_f64;
        for dz in -2_i64..=2 {
            for dx in -2_i64..=2 {
                if dx == 0 && dz == 0 {
                    continue;
                }
                let (cx, cz) = ((wx + dx * 2).div_euclid(2), (wz + dz * 2).div_euclid(2));
                let tx = (cx * 2).div_euclid(i64::from(TILE_BLOCKS));
                let tz = (cz * 2).div_euclid(i64::from(TILE_BLOCKS));
                let Some(tile) = tiles.get(&(tx, tz)) else {
                    continue;
                };
                let lx = (cx - tx * TILE_CELLS as i64) as usize;
                let lz = (cz - tz * TILE_CELLS as i64) as usize;
                let s = lz * TILE_CELLS + lx;
                if tile.water_lvl[s].is_finite() {
                    continue;
                }
                if tile.terrain_after[s] >= SEA_LEVEL {
                    wall = wall.max(tile.terrain_after[s] - lvl);
                }
            }
        }
        wall
    };
    let mut wz = z0;
    while wz <= z1 {
        let mut wx = x0;
        while wx <= x1 {
            let (cx, cz) = (wx.div_euclid(2), wz.div_euclid(2));
            let tx = (cx * 2).div_euclid(i64::from(TILE_BLOCKS));
            let tz = (cz * 2).div_euclid(i64::from(TILE_BLOCKS));
            let tile = tiles
                .get(&(tx, tz))
                .ok_or("probe: клетка вне построенных тайлов")?;
            let lx = (cx - tx * TILE_CELLS as i64) as usize;
            let lz = (cz - tz * TILE_CELLS as i64) as usize;
            let s = lz * TILE_CELLS + lx;
            let lvl = tile.water_lvl[s];
            match kinds
                .iter_mut()
                .find(|(k, _)| *k == (tile.kind[s], tile.body[s]))
            {
                Some((_, n)) => *n += 1,
                None => kinds.push(((tile.kind[s], tile.body[s]), 1)),
            }
            if verbose {
                println!(
                    "[probe] ({wx},{wz}) kind={:?} body={:?} lvl={} bed={:.2} dry={:.2} terrain={:.2} wadi={} island={} cave={:?} bed_mat={:?} flow={:?}",
                    tile.kind[s],
                    tile.body[s],
                    if lvl.is_finite() {
                        format!("{lvl:.2}")
                    } else {
                        "dry".to_owned()
                    },
                    tile.bed[s],
                    tile.dry_h[s],
                    tile.terrain_after[s],
                    tile.is_wadi[s],
                    tile.is_island[s],
                    tile.cave_band[s],
                    tile.bed_mat[s],
                    tile.flow[s],
                );
            }
            if lvl.is_finite() && tile.dry_h[s] >= SEA_LEVEL {
                wet += 1;
                lvl_min = lvl_min.min(lvl);
                lvl_max = lvl_max.max(lvl);
                lvl_sum += lvl;
                if tile.kind[s] == SurfaceKind::River {
                    bank_n += 1;
                    let wall = bank_wall_at(wx, wz, lvl);
                    bank_sum += wall;
                    if wall >= 6.0 {
                        bank_ge6 += 1;
                    }
                    if lvl <= SEA_LEVEL + 1e-6 {
                        well_river += 1;
                    }
                }
            } else if tile.is_wadi[s] {
                wadi_n += 1;
            } else if tile.is_island[s] {
                island_n += 1;
            } else {
                dry += 1;
            }
            wx += 2;
        }
        wz += 2;
    }
    let lvl_avg = if wet > 0 { lvl_sum / wet as f64 } else { 0.0 };
    println!(
        "[probe] wet={wet} dry={dry} wadi={wadi_n} island={island_n} | lvl min/avg/max = {lvl_min:.2}/{lvl_avg:.2}/{lvl_max:.2}",
    );
    println!(
        "[probe] river banks: n={bank_n} wall_avg={:.2} wall_ge6={bank_ge6} | sea_level_river (колодцы у моря)={well_river}",
        if bank_n > 0 {
            bank_sum / bank_n as f64
        } else {
            0.0
        }
    );
    for ((kind, body), n) in &kinds {
        if *n >= 4 || verbose {
            println!("[probe] kind={kind:?} body={body:?}: {n}");
        }
    }
    println!("[probe] PROFILE: {}", ab_water::profile_summary());
    {
        use std::sync::atomic::Ordering;
        let f = vanilla_terrain::DBG_FIELDS_NS.swap(0, Ordering::Relaxed) as f64 / 1e6;
        let s = vanilla_terrain::DBG_SCAN_NS.swap(0, Ordering::Relaxed) as f64 / 1e6;
        let r = vanilla_terrain::DBG_RAW_CALLS.swap(0, Ordering::Relaxed);
        let k = vanilla_terrain::DBG_SKIP_CELLS.swap(0, Ordering::Relaxed);
        let lc = vanilla_terrain::DBG_LATTICE_COMPLETE_NS.swap(0, Ordering::Relaxed) as f64 / 1e6;
        let ld = vanilla_terrain::DBG_LATTICE_DRY_NS.swap(0, Ordering::Relaxed) as f64 / 1e6;
        println!(
            "[probe] TERRAIN: fields={f:.1}ms scan={s:.1}ms raw_calls={r} skip_cells={k} | lattice_complete={lc:.1}ms lattice_dry={ld:.1}ms"
        );
    }
    Ok(())
}

fn run_check_ground(path: &str, seed: i64) -> Result<(), String> {
    let text = fs::read_to_string(path).map_err(|e| format!("{path}: {e}"))?;
    let generator = Generator::new(seed, Mode::Gameplay, DEFAULT_VERSION)
        .map_err(|e| format!("generator: {e}"))?;
    let terrain = vanilla_terrain::VanillaTerrain::new(seed)?;
    let (mut n, mut ok0, mut ok1, mut ok2, mut sum_diff, mut max_abs) =
        (0usize, 0usize, 0usize, 0usize, 0_i64, 0_i32);
    let mut worst = Vec::new();
    for line in text.lines() {
        let mut it = line.split_whitespace();
        let (Some(xs), Some(zs), Some(ys)) = (it.next(), it.next(), it.next()) else {
            continue;
        };
        let (x, z, gy): (i32, i32, i32) = (
            xs.parse().map_err(|e| format!("x: {e}"))?,
            zs.parse().map_err(|e| format!("z: {e}"))?,
            ys.parse().map_err(|e| format!("y: {e}"))?,
        );
        let pred = terrain.real_surface_y(&generator, Mode::Gameplay, x, z);
        let d = pred - gy;
        let ad = d.abs();
        n += 1;
        if ad == 0 {
            ok0 += 1;
        }
        if ad <= 1 {
            ok1 += 1;
        }
        if ad <= 2 {
            ok2 += 1;
        }
        sum_diff += i64::from(d);
        if ad > max_abs {
            max_abs = ad;
        }
        if ad >= 4 && worst.len() < 12 {
            worst.push((x, z, gy, pred, d));
        }
    }
    println!(
        "[check-ground] n={n} exact={ok0} ({:.1}%) |d|<=1={ok1} ({:.1}%) |d|<=2={ok2} ({:.1}%) mean_diff={:.2} max|d|={max_abs}",
        100.0 * ok0 as f64 / n.max(1) as f64,
        100.0 * ok1 as f64 / n.max(1) as f64,
        100.0 * ok2 as f64 / n.max(1) as f64,
        sum_diff as f64 / n.max(1) as f64,
    );
    for (x, z, gy, pred, d) in worst {
        let calm = generator.field_column(litho_core::Field::Calm, f64::from(x), f64::from(z));
        let dry_s = generator
            .dry_surface_at(f64::from(x), f64::from(z))
            .ok()
            .flatten()
            .unwrap_or(f64::NAN);
        let factor = generator.field_column(litho_core::Field::Factor, f64::from(x), f64::from(z));
        println!(
            "  diff ({x},{z}): save={gy} pred={pred} d={d:+} dry_s={dry_s:.2} factor={factor:.2} calm={calm:.3}"
        );
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// bigmap: огромная карта, 1 пиксель = 1 блок (без уменьшения)
// ---------------------------------------------------------------------------

/// `ext_terrain` — реальный рельеф (полный 3D-шум) клеток `-1..=TILE_CELLS`
/// с одно-клеточным ореолом со всех сторон (`EXT_SIDE = TILE_CELLS + 2`).
const BIGMAP_EXT_SIDE: usize = TILE_CELLS + 2;

fn bigmap_ext_bilinear(grid: &[f32], fx: f64, fz: f64) -> f32 {
    let fx = fx.clamp(0.0, (BIGMAP_EXT_SIDE - 1) as f64);
    let fz = fz.clamp(0.0, (BIGMAP_EXT_SIDE - 1) as f64);
    let ix = fx.floor() as usize;
    let iz = fz.floor() as usize;
    let ix1 = (ix + 1).min(BIGMAP_EXT_SIDE - 1);
    let iz1 = (iz + 1).min(BIGMAP_EXT_SIDE - 1);
    let tx = (fx - ix as f64) as f32;
    let tz = (fz - iz as f64) as f32;
    let a = grid[iz * BIGMAP_EXT_SIDE + ix];
    let b = grid[iz * BIGMAP_EXT_SIDE + ix1];
    let c = grid[iz1 * BIGMAP_EXT_SIDE + ix];
    let d = grid[iz1 * BIGMAP_EXT_SIDE + ix1];
    a + (b - a) * tx + (c - a) * tz + (a - b - c + d) * tx * tz
}

/// Позиция блока `lx` в координатах клеток `ext_terrain`: клетка `cx = -1`
/// имеет центр в блоке `-1.0` (индекс 0), `cx = 0` — в `+1.0` (индекс 1).
fn bigmap_ext_coord(lx: i32) -> f64 {
    (f64::from(lx) + 1.5) / CELL_BLOCKS_F
}

fn bigmap_hillshade(hx: f64, hy: f64) -> f64 {
    let (nx, ny, nz) = (-hx, -hy, 1.0_f64);
    let nlen = (nx * nx + ny * ny + nz * nz).sqrt();
    let (lx, ly, lz) = (-0.55_f64, -0.55_f64, 0.63_f64);
    let llen = (lx * lx + ly * ly + lz * lz).sqrt();
    let dot = (nx * (lx / llen) + ny * (ly / llen) + nz * (lz / llen)) / nlen;
    (0.22 + 0.78 * (dot / (lz / llen))).clamp(0.35, 1.55)
}

fn run_bigmap(args: &[String]) -> Result<(), String> {
    let mut seed = 42_i64;
    let mut mode = Mode::Gameplay;
    let mut positionals: Vec<String> = Vec::new();
    let mut i = 2_usize;
    while i < args.len() {
        match args[i].as_str() {
            "--seed" => {
                i += 1;
                let v = args.get(i).ok_or("bigmap: --seed требует число")?;
                seed = v.parse().map_err(|e| format!("seed: {e}"))?;
            }
            "--scientific" => mode = Mode::Scientific,
            "--gameplay" => mode = Mode::Gameplay,
            other => positionals.push(other.to_string()),
        }
        i += 1;
    }
    let tiles_side: i64 = positionals
        .first()
        .map(|s| s.parse().map_err(|e| format!("tiles_side: {e}")))
        .transpose()?
        .unwrap_or(16);
    let cx: i64 = positionals
        .get(1)
        .map(|s| s.parse().map_err(|e| format!("cx: {e}")))
        .transpose()?
        .unwrap_or(0);
    let cz: i64 = positionals
        .get(2)
        .map(|s| s.parse().map_err(|e| format!("cz: {e}")))
        .transpose()?
        .unwrap_or(0);
    let out_dir = positionals
        .get(3)
        .cloned()
        .unwrap_or_else(|| "_tmp_bigmap".to_string());
    if tiles_side < 1 || tiles_side > 64 {
        return Err("bigmap: tiles_side должен быть в 1..=64".to_owned());
    }
    let tiles_side_u = tiles_side as usize;
    let side = tiles_side_u * TILE_BLOCKS as usize;
    let tx0 = cx - tiles_side / 2;
    let tz0 = cz - tiles_side / 2;
    let version = DEFAULT_VERSION;
    fs::create_dir_all(&out_dir).map_err(|e| format!("{out_dir}: {e}"))?;
    let t_all = Instant::now();

    println!(
        "[bigmap] seed={seed} mode={mode:?} tiles={tiles_side}x{tiles_side} side={side}px (1px=1block) tiles tx=[{tx0}..{}] tz=[{tz0}..{}] world X=[{}..{}] Z=[{}..{}]",
        tx0 + tiles_side - 1,
        tz0 + tiles_side - 1,
        tx0 * i64::from(TILE_BLOCKS),
        (tx0 + tiles_side) * i64::from(TILE_BLOCKS),
        tz0 * i64::from(TILE_BLOCKS),
        (tz0 + tiles_side) * i64::from(TILE_BLOCKS),
    );

    let mut engine = WorldEngine::new(seed, mode, version)?;
    ab_water::reset_profile();
    let mut img = RgbImage::new(side, side);
    let blocks_n = side * side;
    let (mut wet_blocks, mut river_blocks, mut estuary_blocks) = (0usize, 0usize, 0usize);
    let (mut lake_blocks, mut ocean_blocks, mut swamp_blocks, mut salt_blocks) =
        (0usize, 0usize, 0usize, 0usize);
    let (mut oxbow_blocks, mut wadi_blocks, mut island_blocks) = (0usize, 0usize, 0usize);
    let (mut tiles_n, mut tile_ms_sum, mut tile_ms_max) = (0usize, 0.0_f64, 0.0_f64);

    for dtz in 0..tiles_side {
        let t_row = Instant::now();
        for dtx in 0..tiles_side {
            let tile = engine.build_tile((tx0 + dtx) as i32, (tz0 + dtz) as i32);
            tiles_n += 1;
            tile_ms_sum += tile.build_ms;
            tile_ms_max = tile_ms_max.max(tile.build_ms);

            // 1-блочная поверхность тайла: честный рельеф `ext_terrain`
            // (полный 3D-шум, без «пластика» `surface_grid`), поверх — только
            // два законных исключения из речной 1-блочной поправки: дно мокрой
            // реки и обрезанный берег (блок, который 2×2-клетка считала мокрым,
            // а 1-блочная колонка сделала сухим).
            let mut surf = vec![0.0_f32; TILE_BLOCKS as usize * TILE_BLOCKS as usize];
            for bz in 0..TILE_BLOCKS as usize {
                for bx in 0..TILE_BLOCKS as usize {
                    let bi = bz * TILE_BLOCKS as usize + bx;
                    let s = (bz / 2) * TILE_CELLS + (bx / 2);
                    let ocean_cell = tile.dry_h[s] < SEA_LEVEL && !tile.is_inland_pit[s];
                    let col = tile.river_block_cols.get(&(bi as u32));
                    let river_wet = col.is_some_and(|c| c.level != WaterColumn::NONE);
                    let river_dry_override = col.is_some_and(|c| c.level == WaterColumn::NONE)
                        && !ocean_cell
                        && tile.kind[s] == SurfaceKind::River;
                    let base_h = bigmap_ext_bilinear(
                        &tile.ext_terrain,
                        bigmap_ext_coord(bx as i32),
                        bigmap_ext_coord(bz as i32),
                    );
                    surf[bi] = if river_wet {
                        // Речное дно (там calm == 0, без вычитания 3D-шума).
                        let t = tile.river_block_terrain[bi];
                        if t.is_finite() { t } else { base_h }
                    } else if river_dry_override {
                        // Обрезанный берег: в ext_terrain ещё лежит дно (~61),
                        // а river_block_terrain держит честную высоту берега.
                        let c = col.expect("checked above");
                        let t = tile.river_block_terrain[bi];
                        if t.is_finite() {
                            t
                        } else {
                            f64::from(c.surface).max(SEA_LEVEL) as f32
                        }
                    } else {
                        base_h
                    };
                }
            }
            let h_at = |lx: i32, lz: i32| -> f64 {
                let (okx, okz) = (lx >= 0 && lx < TILE_BLOCKS, lz >= 0 && lz < TILE_BLOCKS);
                if okx && okz {
                    f64::from(surf[lz as usize * TILE_BLOCKS as usize + lx as usize])
                } else {
                    // За кромкой тайла — та же общая решётка ext_terrain
                    // (клетки -1..=TILE_CELLS), бесшовно совпадающая с
                    // соседним тайлом, включая градиент для hillshade.
                    f64::from(bigmap_ext_bilinear(
                        &tile.ext_terrain,
                        bigmap_ext_coord(lx),
                        bigmap_ext_coord(lz),
                    ))
                }
            };

            for bz in 0..TILE_BLOCKS as usize {
                let py = dtz as usize * TILE_BLOCKS as usize + bz;
                for bx in 0..TILE_BLOCKS as usize {
                    let px = dtx as usize * TILE_BLOCKS as usize + bx;
                    let bi = bz * TILE_BLOCKS as usize + bx;
                    let s = (bz / 2) * TILE_CELLS + (bx / 2);
                    let h = f64::from(surf[bi]);
                    let hx = (h_at(bx as i32 + 1, bz as i32) - h_at(bx as i32 - 1, bz as i32))
                        / (2.0 * 1.0);
                    let hy = (h_at(bx as i32, bz as i32 + 1) - h_at(bx as i32, bz as i32 - 1))
                        / (2.0 * 1.0);
                    let mut shade = bigmap_hillshade(hx, hy);
                    let frac = h - h.floor();
                    if h >= SEA_LEVEL && frac.min(1.0 - frac) < 0.07 {
                        shade *= 0.86;
                    }
                    // Суша: кламп на уровень моря, чтобы билинейка у кромки
                    // берега (62.99) никогда не красила сушу океанским синим.
                    let base = land_base(h.max(SEA_LEVEL));
                    let mut rgb = to_u8([base[0] * shade, base[1] * shade, base[2] * shade]);

                    // Вода: 1-блочная речная колонка важнее клетки, но океан
                    // (сухая поверхность ниже уровня моря, кроме внутренних
                    // чаш) перекрывает реку. Сухой берег из river_block_cols
                    // (level == NONE) перекрывает грубую 2×2-воду клетки.
                    let cell_lvl = tile.water_lvl[s];
                    let cell_wet = cell_lvl.is_finite();
                    // Ванильный океан часто держит water_lvl = NaN, поэтому
                    // признак моря — только сухая поверхность ниже уровня
                    // моря (кроме внутренних чаш).
                    let ocean_cell = tile.dry_h[s] < SEA_LEVEL && !tile.is_inland_pit[s];
                    let river_col = tile.river_block_cols.get(&(bi as u32));
                    let river_wet = river_col.is_some_and(|c| c.level != WaterColumn::NONE);
                    let river_dry_override = river_col
                        .is_some_and(|c| c.level == WaterColumn::NONE)
                        && !ocean_cell
                        && tile.kind[s] == SurfaceKind::River;
                    if river_wet && !ocean_cell {
                        let c = river_col.expect("checked above");
                        let lvl = f64::from(c.level);
                        let bed_v = f64::from(c.bed);
                        rgb = to_u8(water_color(
                            lvl,
                            bed_v,
                            SurfaceKind::River,
                            WaterBody::River,
                            c.flow,
                        ));
                        wet_blocks += 1;
                        river_blocks += 1;
                        if lvl <= SEA_LEVEL + 1e-6 {
                            estuary_blocks += 1;
                        }
                    } else if cell_wet && !river_dry_override {
                        rgb = to_u8(water_color(
                            cell_lvl,
                            tile.bed[s],
                            tile.kind[s],
                            tile.body[s],
                            tile.flow[s],
                        ));
                        wet_blocks += 1;
                        if ocean_cell {
                            ocean_blocks += 1;
                        } else if tile.body[s] == WaterBody::Oxbow {
                            oxbow_blocks += 1;
                        } else if tile.body[s] == WaterBody::Swamp
                            || tile.kind[s] == SurfaceKind::Swamp
                        {
                            swamp_blocks += 1;
                        } else if tile.body[s] == WaterBody::SaltLake
                            || tile.kind[s] == SurfaceKind::SaltLake
                        {
                            salt_blocks += 1;
                        } else if tile.is_inland_pit[s] {
                            // Глубокая внутренняя чаша озера/карста (не океан).
                            lake_blocks += 1;
                        } else {
                            lake_blocks += 1;
                        }
                    } else if tile.is_wadi[s] {
                        rgb = wadi_color(shade);
                        wadi_blocks += 1;
                    } else if ocean_cell {
                        // Ванильный океан/залив: water_lvl клетки NaN, глубина
                        // лежит в dry_h/ext_terrain. Красим морской синий по
                        // реальной глубине дна (с рельефом), граница с сушей
                        // чёткая за счёт min(SEA_LEVEL - 0.1).
                        let ocean_base = land_base(h.min(SEA_LEVEL - 0.1));
                        rgb = to_u8([
                            ocean_base[0] * shade,
                            ocean_base[1] * shade,
                            ocean_base[2] * shade,
                        ]);
                        wet_blocks += 1;
                        ocean_blocks += 1;
                    } else if tile.is_island[s] {
                        island_blocks += 1;
                    }
                    img.set(px, py, rgb);
                }
            }
        }
        println!(
            "[bigmap] row {}/{} готово за {:.2} c (всего {:.1} c)",
            dtz + 1,
            tiles_side,
            t_row.elapsed().as_secs_f64(),
            t_all.elapsed().as_secs_f64(),
        );
    }

    let path = Path::new(&out_dir).join(format!("bigmap_{side}x{side}_seed{seed}.png"));
    write_png(&path, &img)?;
    let file_bytes = fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
    let pct = |n: usize| n as f64 / blocks_n as f64 * 100.0;
    let total_s = t_all.elapsed().as_secs_f64();
    println!(
        "[bigmap] ИТОГО: тайлов={tiles_n} tile_ms avg={:.1} max={:.1} | генерация+PNG={total_s:.2} c",
        tile_ms_sum / tiles_n.max(1) as f64,
        tile_ms_max,
    );
    println!(
        "[bigmap] БЛОКИ (всего {blocks_n}): wet={:.3}% (river={} estuary={} lake={} ocean={} swamp={} salt={} oxbow={}) wadi={} islands={}",
        pct(wet_blocks),
        river_blocks,
        estuary_blocks,
        lake_blocks,
        ocean_blocks,
        swamp_blocks,
        salt_blocks,
        oxbow_blocks,
        wadi_blocks,
        island_blocks,
    );
    println!(
        "[bigmap] PNG: {} ({:.1} МБ) | world X=[{}..{}] Z=[{}..{}] | 1 пиксель = 1 блок",
        path.display(),
        file_bytes as f64 / (1024.0 * 1024.0),
        tx0 * i64::from(TILE_BLOCKS),
        (tx0 + tiles_side) * i64::from(TILE_BLOCKS) - 1,
        tz0 * i64::from(TILE_BLOCKS),
        (tz0 + tiles_side) * i64::from(TILE_BLOCKS) - 1,
    );
    Ok(())
}

fn main() -> Result<(), String> {
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) == Some("scan-biomes") {
        return scan_biomes();
    }
    if args.get(1).map(String::as_str) == Some("bigmap") {
        return run_bigmap(&args);
    }
    if args.get(1).map(String::as_str) == Some("probe") {
        return run_probe(&args);
    }
    if args.get(1).map(String::as_str) == Some("check-ground") {
        let path = args.get(2).ok_or("check-ground <path>")?;
        return run_check_ground(path, 42);
    }
    let region_args = parse_region_args(&args)?;
    run_region(region_args)
}
