//! Self-contained bit-exact vanilla 26.3 noise & RNG core for `vanilla_terrain.rs`.
//!
//! Zero external crate dependencies: avoids referencing `horizon-core` by path in
//! `hmod/Cargo.toml` (which breaks Horizon Launcher's prebuilt native mod route).

use std::fmt;

#[inline(always)]
fn floor_i32(value: f64) -> i32 {
    value.floor() as i32
}

// ---------------------------------------------------------------------------
// MD5 (RFC 1321) for deterministic vanilla name-derived seeds
// ---------------------------------------------------------------------------

const MD5_K: [u32; 64] = [
    0xd76aa478, 0xe8c7b756, 0x242070db, 0xc1bdceee, 0xf57c0faf, 0x4787c62a, 0xa8304613, 0xfd469501,
    0x698098d8, 0x8b44f7af, 0xffff5bb1, 0x895cd7be, 0x6b901122, 0xfd987193, 0xa679438e, 0x49b40821,
    0xf61e2562, 0xc040b340, 0x265e5a51, 0xe9b6c7aa, 0xd62f105d, 0x02441453, 0xd8a1e681, 0xe7d3fbc8,
    0x21e1cde6, 0xc33707d6, 0xf4d50d87, 0x455a14ed, 0xa9e3e905, 0xfcefa3f8, 0x676f02d9, 0x8d2a4c8a,
    0xfffa3942, 0x8771f681, 0x6d9d6122, 0xfde5380c, 0xa4beea44, 0x4bdecfa9, 0xf6bb4b60, 0xbebfbc70,
    0x289b7ec6, 0xeaa127fa, 0xd4ef3085, 0x04881d05, 0xd9d4d039, 0xe6db99e5, 0x1fa27cf8, 0xc4ac5665,
    0xf4292244, 0x432aff97, 0xab9423a7, 0xfc93a039, 0x655b59c3, 0x8f0ccc92, 0xffeff47d, 0x85845dd1,
    0x6fa87e4f, 0xfe2ce6e0, 0xa3014314, 0x4e0811a1, 0xf7537e82, 0xbd3af235, 0x2ad7d2bb, 0xeb86d391,
];

const MD5_SHIFT: [[u32; 4]; 4] = [
    [7, 12, 17, 22],
    [5, 9, 14, 20],
    [4, 11, 16, 23],
    [6, 10, 15, 21],
];

struct Md5 {
    state: [u32; 4],
    buffer: [u8; 64],
    used: usize,
    bytes: u64,
}

impl Md5 {
    fn new() -> Self {
        Self {
            state: [0x67452301, 0xefcdab89, 0x98badcfe, 0x10325476],
            buffer: [0; 64],
            used: 0,
            bytes: 0,
        }
    }

    fn block(&mut self, block: &[u8; 64]) {
        let words = std::array::from_fn::<_, 16, _>(|i| {
            u32::from_le_bytes(block[i * 4..i * 4 + 4].try_into().unwrap())
        });
        let [mut a, mut b, mut c, mut d] = self.state;
        for (i, constant) in MD5_K.iter().enumerate() {
            let (mix, index) = match i / 16 {
                0 => ((b & c) | (!b & d), i),
                1 => ((d & b) | (!d & c), (5 * i + 1) % 16),
                2 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | !d), (7 * i) % 16),
            };
            let next = b.wrapping_add(
                a.wrapping_add(mix)
                    .wrapping_add(*constant)
                    .wrapping_add(words[index])
                    .rotate_left(MD5_SHIFT[i / 16][i % 4]),
            );
            a = d;
            d = c;
            c = b;
            b = next;
        }
        for (old, value) in self.state.iter_mut().zip([a, b, c, d]) {
            *old = old.wrapping_add(value);
        }
    }

    fn update(&mut self, mut input: &[u8]) {
        self.bytes = self.bytes.wrapping_add(input.len() as u64);
        if self.used != 0 {
            let count = (64 - self.used).min(input.len());
            self.buffer[self.used..self.used + count].copy_from_slice(&input[..count]);
            self.used += count;
            input = &input[count..];
            if self.used != 64 {
                return;
            }
            let block = self.buffer;
            self.block(&block);
            self.used = 0;
        }
        while input.len() >= 64 {
            self.block(input[..64].try_into().unwrap());
            input = &input[64..];
        }
        self.buffer[..input.len()].copy_from_slice(input);
        self.used = input.len();
    }

    fn finish(mut self) -> [u8; 16] {
        let length = self.bytes.wrapping_mul(8).to_le_bytes();
        let count = if self.used < 56 {
            56 - self.used
        } else {
            120 - self.used
        };
        let mut padding = [0; 64];
        padding[0] = 0x80;
        self.update(&padding[..count]);
        self.update(&length);
        std::array::from_fn(|i| self.state[i / 4].to_le_bytes()[i % 4])
    }
}

fn seed_from_hash(name: &str) -> [u64; 2] {
    let mut digest = Md5::new();
    digest.update(name.as_bytes());
    let out = digest.finish();
    [
        u64::from_be_bytes(out[..8].try_into().unwrap()),
        u64::from_be_bytes(out[8..].try_into().unwrap()),
    ]
}

// ---------------------------------------------------------------------------
// Xoroshiro128++ RNG + PositionalRandom
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InvalidBound;

impl fmt::Display for InvalidBound {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("bound must be positive")
    }
}

pub trait PositionalRandom {
    type Source: RandomSource;
    #[allow(clippy::wrong_self_convention)]
    fn from_hash_of(&self, name: &str) -> Self::Source;
}

pub trait RandomSource: Sized {
    type Positional: PositionalRandom<Source = Self>;
    fn next_int(&mut self) -> i32;
    fn next_int_bound(&mut self, bound: i32) -> Result<i32, InvalidBound>;
    fn next_long(&mut self) -> i64;
    fn next_double(&mut self) -> f64;
    fn fork_positional(&mut self) -> Self::Positional;
}

const fn mix_stafford13(mut value: u64) -> u64 {
    value = (value ^ (value >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    value = (value ^ (value >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    value ^ (value >> 31)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct XoroshiroPositionalRandom {
    lo: u64,
    hi: u64,
}

impl XoroshiroPositionalRandom {
    pub const fn new(lo: u64, hi: u64) -> Self {
        Self { lo, hi }
    }
}

impl PositionalRandom for XoroshiroPositionalRandom {
    type Source = XoroshiroRandom;

    fn from_hash_of(&self, name: &str) -> Self::Source {
        let [lo, hi] = seed_from_hash(name);
        XoroshiroRandom::from_state(lo ^ self.lo, hi ^ self.hi)
    }
}

#[derive(Clone, Debug)]
pub struct XoroshiroRandom {
    lo: u64,
    hi: u64,
}

impl XoroshiroRandom {
    const GOLDEN_RATIO: u64 = 0x9e37_79b9_7f4a_7c15;
    const SILVER_RATIO: u64 = 0x6a09_e667_f3bc_c909;

    pub fn new(seed: i64) -> Self {
        let lo = seed as u64 ^ Self::SILVER_RATIO;
        Self::from_state(
            mix_stafford13(lo),
            mix_stafford13(lo.wrapping_add(Self::GOLDEN_RATIO)),
        )
    }

    pub fn from_state(lo: u64, hi: u64) -> Self {
        if lo | hi == 0 {
            Self {
                lo: Self::GOLDEN_RATIO,
                hi: Self::SILVER_RATIO,
            }
        } else {
            Self { lo, hi }
        }
    }
}

impl RandomSource for XoroshiroRandom {
    type Positional = XoroshiroPositionalRandom;

    fn fork_positional(&mut self) -> Self::Positional {
        let lo = self.next_long() as u64;
        let hi = self.next_long() as u64;
        XoroshiroPositionalRandom::new(lo, hi)
    }

    fn next_int(&mut self) -> i32 {
        self.next_long() as i32
    }

    fn next_int_bound(&mut self, bound: i32) -> Result<i32, InvalidBound> {
        if bound <= 0 {
            return Err(InvalidBound);
        }
        let bound = bound as u32;
        let threshold = bound.wrapping_neg() % bound;
        loop {
            let product = u64::from(self.next_int() as u32) * u64::from(bound);
            if product as u32 >= threshold {
                return Ok((product >> 32) as i32);
            }
        }
    }

    fn next_long(&mut self) -> i64 {
        let lo = self.lo;
        let hi = self.hi ^ lo;
        let result = lo.wrapping_add(self.hi).rotate_left(17).wrapping_add(lo);
        self.lo = lo.rotate_left(49) ^ hi ^ (hi << 21);
        self.hi = hi.rotate_left(28);
        result as i64
    }

    fn next_double(&mut self) -> f64 {
        ((self.next_long() as u64) >> 11) as f64 * (1.0 / 9_007_199_254_740_992.0)
    }
}

// ---------------------------------------------------------------------------
// PerlinNoise / SmearedPerlinNoise / NoiseStack / NormalNoise
// ---------------------------------------------------------------------------

const PERLIN_GRADIENTS: [[f32; 3]; 16] = [
    [1.0, 1.0, 0.0],
    [-1.0, 1.0, 0.0],
    [1.0, -1.0, 0.0],
    [-1.0, -1.0, 0.0],
    [1.0, 0.0, 1.0],
    [-1.0, 0.0, 1.0],
    [1.0, 0.0, -1.0],
    [-1.0, 0.0, -1.0],
    [0.0, 1.0, 1.0],
    [0.0, -1.0, 1.0],
    [0.0, 1.0, -1.0],
    [0.0, -1.0, -1.0],
    [1.0, 1.0, 0.0],
    [0.0, -1.0, 1.0],
    [-1.0, 1.0, 0.0],
    [0.0, -1.0, -1.0],
];

#[inline]
fn wrap(value: f64) -> f64 {
    let half = f64::from_bits(16_777_216.0_f64.to_bits() - 1);
    if value >= -half && value < half {
        value
    } else {
        value - (value / 33_554_432.0 + 0.5).floor() * 33_554_432.0
    }
}

#[inline(always)]
fn smoothstep(value: f32) -> f32 {
    value * value * value * (value * (value * 6.0 - 15.0) + 10.0)
}

#[inline(always)]
fn lerp(delta: f32, start: f32, end: f32) -> f32 {
    start + delta * (end - start)
}

#[inline(always)]
fn lerp2(a: f32, b: f32, values: [f32; 4]) -> f32 {
    lerp(
        b,
        lerp(a, values[0], values[1]),
        lerp(a, values[2], values[3]),
    )
}

#[inline(always)]
fn lerp3(fade: [f32; 3], values: [f32; 8]) -> f32 {
    lerp(
        fade[2],
        lerp2(
            fade[0],
            fade[1],
            [values[0], values[1], values[2], values[3]],
        ),
        lerp2(
            fade[0],
            fade[1],
            [values[4], values[5], values[6], values[7]],
        ),
    )
}

#[derive(Clone, Debug)]
struct GradientTable {
    offsets: [f64; 3],
    permutations: [u8; 256],
}

impl GradientTable {
    fn new(random: &mut impl RandomSource, offset_scale: f64) -> Self {
        let offsets = std::array::from_fn(|_| random.next_double() * offset_scale);
        let mut permutations = std::array::from_fn(|i| i as u8);
        for i in 0..256 {
            let other = i + random.next_int_bound((256 - i) as i32).unwrap() as usize;
            permutations.swap(i, other);
        }
        Self {
            offsets,
            permutations,
        }
    }
}

#[derive(Clone, Debug)]
struct PerlinNoise {
    offsets: [f64; 3],
    perm: [u8; 257],
    perm_grad: [u8; 257],
    perm_y0_lo: [u8; 257],
    perm_y0_hi: [u8; 257],
    y0_gy_dy: [f32; 16],
    y0_gy_dy1: [f32; 16],
    y0_fade_y: f32,
}

impl PerlinNoise {
    fn new(random: &mut impl RandomSource) -> Self {
        let table = GradientTable::new(random, 256.0);
        let raw = &table.permutations;
        let perm: [u8; 257] = std::array::from_fn(|i| raw[i & 255]);
        let perm_grad: [u8; 257] = std::array::from_fn(|i| perm[i] & 15);
        let shifted_y0 = 0.0 + table.offsets[1];
        let cell_y0 = floor_i32(shifted_y0);
        let dy0 = (shifted_y0 - f64::from(cell_y0)) as f32;
        let dy1 = dy0 - 1.0;
        let y0_fade_y = smoothstep(dy0);
        let perm_y0_lo: [u8; 257] = std::array::from_fn(|i| {
            let p = i32::from(perm[i]);
            perm[(p.wrapping_add(cell_y0) & 255) as usize]
        });
        let perm_y0_hi: [u8; 257] = std::array::from_fn(|i| {
            let p = i32::from(perm[i]);
            perm[(p.wrapping_add(cell_y0).wrapping_add(1) & 255) as usize]
        });
        let y0_gy_dy: [f32; 16] = std::array::from_fn(|g| PERLIN_GRADIENTS[g][1] * dy0);
        let y0_gy_dy1: [f32; 16] = std::array::from_fn(|g| PERLIN_GRADIENTS[g][1] * dy1);
        Self {
            offsets: table.offsets,
            perm,
            perm_grad,
            perm_y0_lo,
            perm_y0_hi,
            y0_gy_dy,
            y0_gy_dy1,
            y0_fade_y,
        }
    }

    #[inline(always)]
    #[allow(clippy::too_many_arguments)]
    fn sample_fast(
        &self,
        cell_x: i32,
        cell_y: i32,
        cell_z: i32,
        dx: f32,
        dy: f32,
        dz: f32,
        interpolation_y: f32,
    ) -> f32 {
        let cx = (cell_x & 255) as usize;
        let p = i32::from(self.perm[cx]);
        let q = i32::from(self.perm[cx + 1]);
        let py = (p.wrapping_add(cell_y) & 255) as usize;
        let qy = (q.wrapping_add(cell_y) & 255) as usize;
        let lower = i32::from(self.perm[py]);
        let upper = i32::from(self.perm[py + 1]);
        let lower_x = i32::from(self.perm[qy]);
        let upper_x = i32::from(self.perm[qy + 1]);

        let z0 = (lower.wrapping_add(cell_z) & 255) as usize;
        let z1 = (lower_x.wrapping_add(cell_z) & 255) as usize;
        let z2 = (upper.wrapping_add(cell_z) & 255) as usize;
        let z3 = (upper_x.wrapping_add(cell_z) & 255) as usize;

        let g0 = usize::from(self.perm_grad[z0]);
        let g4 = usize::from(self.perm_grad[z0 + 1]);
        let g1 = usize::from(self.perm_grad[z1]);
        let g5 = usize::from(self.perm_grad[z1 + 1]);
        let g2 = usize::from(self.perm_grad[z2]);
        let g6 = usize::from(self.perm_grad[z2 + 1]);
        let g3 = usize::from(self.perm_grad[z3]);
        let g7 = usize::from(self.perm_grad[z3 + 1]);

        let dx1 = dx - 1.0;
        let dy1 = dy - 1.0;
        let dz1 = dz - 1.0;
        let cdot = |g: usize, px: f32, py: f32, pz: f32| {
            let grad = PERLIN_GRADIENTS[g];
            grad[0] * px + grad[1] * py + grad[2] * pz
        };
        let values = [
            cdot(g0, dx, dy, dz),
            cdot(g1, dx1, dy, dz),
            cdot(g2, dx, dy1, dz),
            cdot(g3, dx1, dy1, dz),
            cdot(g4, dx, dy, dz1),
            cdot(g5, dx1, dy, dz1),
            cdot(g6, dx, dy1, dz1),
            cdot(g7, dx1, dy1, dz1),
        ];
        lerp3(
            [smoothstep(dx), smoothstep(interpolation_y), smoothstep(dz)],
            values,
        )
    }

    #[inline]
    fn get3_y0(&self, x: f64, z: f64) -> f32 {
        let shifted_x = wrap(x) + self.offsets[0];
        let shifted_z = wrap(z) + self.offsets[2];
        let cell_x = floor_i32(shifted_x);
        let cell_z = floor_i32(shifted_z);
        let dx = (shifted_x - f64::from(cell_x)) as f32;
        let dz = (shifted_z - f64::from(cell_z)) as f32;
        let dx1 = dx - 1.0;
        let dz1 = dz - 1.0;
        let cx = (cell_x & 255) as usize;
        let lower = i32::from(self.perm_y0_lo[cx]);
        let lower_x = i32::from(self.perm_y0_lo[cx + 1]);
        let upper = i32::from(self.perm_y0_hi[cx]);
        let upper_x = i32::from(self.perm_y0_hi[cx + 1]);
        let z0 = (lower.wrapping_add(cell_z) & 255) as usize;
        let z1 = (lower_x.wrapping_add(cell_z) & 255) as usize;
        let z2 = (upper.wrapping_add(cell_z) & 255) as usize;
        let z3 = (upper_x.wrapping_add(cell_z) & 255) as usize;
        let g0 = usize::from(self.perm_grad[z0]);
        let g4 = usize::from(self.perm_grad[z0 + 1]);
        let g1 = usize::from(self.perm_grad[z1]);
        let g5 = usize::from(self.perm_grad[z1 + 1]);
        let g2 = usize::from(self.perm_grad[z2]);
        let g6 = usize::from(self.perm_grad[z2 + 1]);
        let g3 = usize::from(self.perm_grad[z3]);
        let g7 = usize::from(self.perm_grad[z3 + 1]);
        let dot_lo = |g: usize, px: f32, pz: f32| {
            let grad = PERLIN_GRADIENTS[g];
            grad[0] * px + self.y0_gy_dy[g] + grad[2] * pz
        };
        let dot_hi = |g: usize, px: f32, pz: f32| {
            let grad = PERLIN_GRADIENTS[g];
            grad[0] * px + self.y0_gy_dy1[g] + grad[2] * pz
        };
        let values = [
            dot_lo(g0, dx, dz),
            dot_lo(g1, dx1, dz),
            dot_hi(g2, dx, dz),
            dot_hi(g3, dx1, dz),
            dot_lo(g4, dx, dz1),
            dot_lo(g5, dx1, dz1),
            dot_hi(g6, dx, dz1),
            dot_hi(g7, dx1, dz1),
        ];
        lerp3([smoothstep(dx), self.y0_fade_y, smoothstep(dz)], values)
    }

    #[inline]
    fn get3(&self, x: f64, y: f64, z: f64) -> f32 {
        if y == 0.0
            && !(y.to_bits() == (-0.0_f64).to_bits()
                && self.offsets[1].to_bits() == (-0.0_f64).to_bits())
        {
            return self.get3_y0(x, z);
        }
        let shifted_x = wrap(x) + self.offsets[0];
        let shifted_y = wrap(y) + self.offsets[1];
        let shifted_z = wrap(z) + self.offsets[2];
        let cell_x = floor_i32(shifted_x);
        let cell_y = floor_i32(shifted_y);
        let cell_z = floor_i32(shifted_z);
        let dx = (shifted_x - f64::from(cell_x)) as f32;
        let dy = (shifted_y - f64::from(cell_y)) as f32;
        let dz = (shifted_z - f64::from(cell_z)) as f32;
        self.sample_fast(cell_x, cell_y, cell_z, dx, dy, dz, dy)
    }
}

#[derive(Clone, Debug)]
struct SmearedPerlinNoise {
    base: PerlinNoise,
    fudge_y_scale: f64,
}

impl SmearedPerlinNoise {
    fn new(random: &mut impl RandomSource, fudge_y_scale: f64) -> Self {
        Self {
            base: PerlinNoise::new(random),
            fudge_y_scale,
        }
    }

    #[inline]
    fn get3(&self, x: f64, y: f64, z: f64) -> f32 {
        let shifted_x = wrap(x) + self.base.offsets[0];
        let shifted_y = wrap(y) + self.base.offsets[1];
        let shifted_z = wrap(z) + self.base.offsets[2];
        let cell_x = floor_i32(shifted_x);
        let cell_y = floor_i32(shifted_y);
        let cell_z = floor_i32(shifted_z);
        let rx = shifted_x - f64::from(cell_x);
        let ry = shifted_y - f64::from(cell_y);
        let rz = shifted_z - f64::from(cell_z);
        let limited_y = if y >= 0.0 && y < ry { y } else { ry };
        let fudge = f64::from(floor_i32(
            limited_y / self.fudge_y_scale + f64::from(1e-7_f32),
        )) * self.fudge_y_scale;
        self.base.sample_fast(
            cell_x,
            cell_y,
            cell_z,
            rx as f32,
            (ry - fudge) as f32,
            rz as f32,
            ry as f32,
        )
    }
}

pub trait Noise {
    fn get3(&self, x: f64, y: f64, z: f64) -> f32;
}

#[derive(Clone, Debug)]
enum StackLayers {
    Perlin(Vec<(PerlinNoise, f64, f32)>),
    Smeared(Vec<(SmearedPerlinNoise, f64, f32)>),
}

#[derive(Clone, Debug)]
pub struct NoiseStack {
    layers: StackLayers,
}

impl Noise for NoiseStack {
    #[inline]
    fn get3(&self, x: f64, y: f64, z: f64) -> f32 {
        let mut value = 0.0_f32;
        match &self.layers {
            StackLayers::Perlin(layers) => {
                if y == 0.0 && y.to_bits() != (-0.0_f64).to_bits() {
                    for (noise, freq, amp) in layers {
                        value += *amp * noise.get3_y0(x * *freq, z * *freq);
                    }
                } else {
                    for (noise, freq, amp) in layers {
                        value += *amp * noise.get3(x * *freq, y * *freq, z * *freq);
                    }
                }
            }
            StackLayers::Smeared(layers) => {
                for (noise, freq, amp) in layers {
                    value += *amp * noise.get3(x * *freq, y * *freq, z * *freq);
                }
            }
        }
        value
    }
}

const MAX_BUILDER_OCTAVES: i32 = 4096;

#[derive(Clone, Copy, Debug)]
struct OctaveInfo {
    octave_index: i32,
    frequency: f64,
    amplitude: f64,
}

#[derive(Clone, Debug)]
pub struct NormalNoise {
    octaves: Vec<OctaveInfo>,
    normalization_factor: f64,
}

impl NormalNoise {
    pub fn builder() -> NormalNoiseBuilder {
        NormalNoiseBuilder::default()
    }

    pub fn create(&self, random: &mut impl RandomSource) -> Result<NoiseStack, String> {
        let first = random.fork_positional();
        let second = random.fork_positional();
        let mut layers = Vec::with_capacity(self.octaves.len() * 2);
        for octave in &self.octaves {
            let name = format!("octave_{}", octave.octave_index);
            let a = PerlinNoise::new(&mut first.from_hash_of(&name));
            let b = PerlinNoise::new(&mut second.from_hash_of(&name));
            let amplitude = (self.normalization_factor * octave.amplitude) as f32;
            layers.push((a, octave.frequency, amplitude));
            layers.push((b, octave.frequency * 1.018_126_888_217_522_7, amplitude));
        }
        Ok(NoiseStack {
            layers: StackLayers::Perlin(layers),
        })
    }
}

#[derive(Clone, Debug)]
pub struct NormalNoiseBuilder {
    base_amplitude: f64,
    base_octave: i32,
    octave_count: i32,
    modifiers: Vec<f64>,
}

impl Default for NormalNoiseBuilder {
    fn default() -> Self {
        Self {
            base_amplitude: 1.0,
            base_octave: 0,
            octave_count: 1,
            modifiers: Vec::new(),
        }
    }
}

impl NormalNoiseBuilder {
    pub fn set_base_amplitude(&mut self, amplitude: f64) -> &mut Self {
        self.base_amplitude = amplitude;
        self
    }

    pub fn set_base_octave(&mut self, octave: i32) -> &mut Self {
        self.base_octave = octave;
        self
    }

    pub fn set_octave_count(&mut self, count: i32) -> Result<&mut Self, String> {
        if !self.modifiers.is_empty() {
            return Err("cannot change octave count after setting amplitude modifiers".to_owned());
        }
        self.octave_count = count;
        Ok(self)
    }

    pub fn set_amplitude_modifier(&mut self, index: i32, value: f64) -> Result<&mut Self, String> {
        if index < 0 || index >= self.octave_count {
            return Err("amplitude modifier index is outside the octave range".to_owned());
        }
        if self.octave_count > MAX_BUILDER_OCTAVES {
            return Err("octave count exceeds the 4096-layer allocation bound".to_owned());
        }
        if self.modifiers.is_empty() {
            self.modifiers.resize(self.octave_count as usize, 1.0);
        }
        self.modifiers[index as usize] = value;
        Ok(self)
    }

    pub fn build(&self) -> Result<NormalNoise, String> {
        if self.octave_count < 0 {
            return Err("octave count cannot be negative".to_owned());
        }
        if self.octave_count > MAX_BUILDER_OCTAVES {
            return Err("octave count exceeds the 4096-layer allocation bound".to_owned());
        }
        let octaves = build_octaves(
            self.base_octave,
            self.base_amplitude,
            self.octave_count,
            &self.modifiers,
        );
        let sum = sum_abs(&octaves);
        let factor = normalization_factor(sum, &octaves);
        Ok(NormalNoise {
            octaves,
            normalization_factor: factor,
        })
    }
}

fn modifier(modifiers: &[f64], index: usize) -> f64 {
    if modifiers.is_empty() {
        1.0
    } else {
        modifiers[index]
    }
}

fn power_of_two(exponent: i32) -> f64 {
    match exponent {
        ..=-1075 => 0.0,
        -1074..=-1023 => f64::from_bits(1_u64 << (exponent + 1074)),
        -1022..=1023 => f64::from_bits(((exponent + 1023) as u64) << 52),
        _ => f64::INFINITY,
    }
}

fn build_octaves(base: i32, amplitude: f64, count: i32, modifiers: &[f64]) -> Vec<OctaveInfo> {
    let mut frequency = power_of_two(base);
    let mut amplitude = amplitude * (power_of_two(count - 1) / (power_of_two(count) - 1.0));
    let mut result = Vec::with_capacity(count as usize);
    for index in 0..count {
        let mult = modifier(modifiers, index as usize);
        if mult != 0.0 {
            result.push(OctaveInfo {
                octave_index: base.wrapping_add(index),
                frequency,
                amplitude: amplitude * mult,
            });
        }
        frequency *= 2.0;
        amplitude *= 0.5;
    }
    result
}

fn sum_abs(octaves: &[OctaveInfo]) -> f64 {
    let (mut sum, mut correction, mut simple) = (0.0, 0.0, 0.0);
    for octave in octaves {
        let value = octave.amplitude.abs();
        let adjusted = value - correction;
        let next = sum + adjusted;
        correction = (next - sum) - adjusted;
        sum = next;
        simple += value;
    }
    let result = sum - correction;
    if result.is_nan() && simple.is_infinite() {
        simple
    } else {
        result
    }
}

fn normalization_factor(sum: f64, octaves: &[OctaveInfo]) -> f64 {
    let mut variance = 0.0;
    for octave in octaves {
        let deviation = 0.270_224_783_124_521_1 * octave.amplitude.abs();
        variance += deviation * deviation;
    }
    let deviation = variance.sqrt();
    if deviation == 0.0 {
        0.0
    } else {
        (sum * (1.0 / 3.0)) / (deviation * 2.0_f64.sqrt())
    }
}

// ---------------------------------------------------------------------------
// BlendedNoise / LerpSampler / SamplerContext / DensitySampler
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, Default)]
pub struct SamplerContext;

pub trait DensitySampler {
    fn sample_value(&self, ctx: &mut SamplerContext, position: [i32; 3]) -> Result<f32, String>;
}

#[derive(Clone, Debug)]
pub struct LerpSampler {
    min_limit: NoiseStack,
    max_limit: NoiseStack,
    main: NoiseStack,
    xz_scale: f64,
    y_scale: f64,
    main_xz_scale: f64,
    main_y_scale: f64,
}

impl DensitySampler for LerpSampler {
    #[inline]
    fn sample_value(&self, _ctx: &mut SamplerContext, [x, y, z]: [i32; 3]) -> Result<f32, String> {
        let xf = x as f64;
        let yf = y as f64;
        let zf = z as f64;
        let main_val = self.main.get3(
            xf * self.main_xz_scale,
            yf * self.main_y_scale,
            zf * self.main_xz_scale,
        );
        let alpha = (main_val + 0.5).clamp(0.0, 1.0);
        let sx = xf * self.xz_scale;
        let sy = yf * self.y_scale;
        let sz = zf * self.xz_scale;
        if alpha == 0.0 {
            return Ok(self.min_limit.get3(sx, sy, sz));
        }
        if alpha == 1.0 {
            return Ok(self.max_limit.get3(sx, sy, sz));
        }
        let first = self.min_limit.get3(sx, sy, sz);
        let second = self.max_limit.get3(sx, sy, sz);
        Ok(first + alpha * (second - first))
    }
}

#[derive(Clone, Copy, Debug)]
pub struct BlendedNoise {
    pub xz_scale: f64,
    pub y_scale: f64,
    pub xz_factor: f64,
    pub y_factor: f64,
    pub smear_scale_multiplier: f64,
}

fn create_blended_fbm(
    random: &mut impl RandomSource,
    first_octave: i32,
    smear: f64,
    amplitude: f64,
) -> Result<NoiseStack, String> {
    if first_octave > 0 {
        return Err("positive legacy octaves are disabled".to_owned());
    }
    if first_octave < -4095 {
        return Err("too many octaves".to_owned());
    }
    let count = 1 - first_octave;
    let power = if count > 1023 {
        f64::INFINITY
    } else {
        f64::from_bits(((count + 1023) as u64) << 52)
    };
    let mut amplitude = amplitude / (power - 1.0);
    let mut frequency = 1.0;
    let mut layers = Vec::with_capacity(count as usize);
    for _ in 0..count {
        layers.push((
            SmearedPerlinNoise::new(random, smear * frequency),
            frequency,
            amplitude as f32,
        ));
        frequency /= 2.0;
        amplitude *= 2.0;
    }
    Ok(NoiseStack {
        layers: StackLayers::Smeared(layers),
    })
}

impl BlendedNoise {
    pub fn compile(&self, random: &mut impl RandomSource) -> Result<LerpSampler, String> {
        let smear = (684.412 * self.y_scale) * self.smear_scale_multiplier;
        let main_smear = smear / self.y_factor;
        let min_limit = create_blended_fbm(random, -15, smear, 0.9999847412109375)?;
        let max_limit = create_blended_fbm(random, -15, smear, 0.9999847412109375)?;
        let main = create_blended_fbm(random, -7, main_smear, 12.75)?;
        let xz_scale = 684.412 * self.xz_scale;
        let y_scale = 684.412 * self.y_scale;
        Ok(LerpSampler {
            min_limit,
            max_limit,
            main,
            xz_scale,
            y_scale,
            main_xz_scale: xz_scale / self.xz_factor,
            main_y_scale: y_scale / self.y_factor,
        })
    }
}
