use std::collections::VecDeque;

use crate::db;

const MOMENTARY_BLOCKS: usize = 4;
const SHORT_BLOCKS: usize = 30;
const MIN_RATE: u32 = 16;

pub struct LoudnessReading {
    pub momentary_lufs: f32,
    pub short_term_lufs: f32,
    pub peak_db: f32,
}

impl LoudnessReading {
    pub fn silence() -> Self {
        Self {
            momentary_lufs: f32::NEG_INFINITY,
            short_term_lufs: f32::NEG_INFINITY,
            peak_db: f32::NEG_INFINITY,
        }
    }
}

pub fn format_lufs(lufs: f32) -> String {
    if !lufs.is_finite() {
        return "-inf".to_string();
    }
    if lufs == 0.0 {
        return "0.0".to_string();
    }
    if lufs > 0.0 {
        format!("+{lufs:.1}")
    } else {
        format!("{lufs:.1}")
    }
}

struct KWeight {
    b: [f64; 5],
    a: [f64; 5],
    v: [f64; 5],
}

impl KWeight {
    fn new(rate: u32) -> Self {
        let (b, a) = k_coefficients(rate as f64);
        Self { b, a, v: [0.0; 5] }
    }

    fn step(&mut self, sample: f64) -> f64 {
        self.v[0] = sample
            - self.a[1] * self.v[1]
            - self.a[2] * self.v[2]
            - self.a[3] * self.v[3]
            - self.a[4] * self.v[4];
        let out = self.b[0] * self.v[0]
            + self.b[1] * self.v[1]
            + self.b[2] * self.v[2]
            + self.b[3] * self.v[3]
            + self.b[4] * self.v[4];
        self.v[4] = self.v[3];
        self.v[3] = self.v[2];
        self.v[2] = self.v[1];
        self.v[1] = self.v[0];
        out
    }
}

fn k_coefficients(rate: f64) -> ([f64; 5], [f64; 5]) {
    let mut f0 = 1681.974450955533;
    let g = 3.999843853973347;
    let mut q = 0.7071752369554196;
    let mut k = (std::f64::consts::PI * f0 / rate).tan();
    let vh = 10.0f64.powf(g / 20.0);
    let vb = vh.powf(0.4996667741545416);
    let a0 = 1.0 + k / q + k * k;
    let pb0 = (vh + vb * k / q + k * k) / a0;
    let pb1 = 2.0 * (k * k - vh) / a0;
    let pb2 = (vh - vb * k / q + k * k) / a0;
    let pa0 = 1.0;
    let pa1 = 2.0 * (k * k - 1.0) / a0;
    let pa2 = (1.0 - k / q + k * k) / a0;

    f0 = 38.13547087602444;
    q = 0.5003270373238773;
    k = (std::f64::consts::PI * f0 / rate).tan();
    let rb0 = 1.0;
    let rb1 = -2.0;
    let rb2 = 1.0;
    let ra0 = 1.0;
    let denom = 1.0 + k / q + k * k;
    let ra1 = 2.0 * (k * k - 1.0) / denom;
    let ra2 = (1.0 - k / q + k * k) / denom;

    let b = [
        pb0 * rb0,
        pb0 * rb1 + pb1 * rb0,
        pb0 * rb2 + pb1 * rb1 + pb2 * rb0,
        pb1 * rb2 + pb2 * rb1,
        pb2 * rb2,
    ];
    let a = [
        pa0 * ra0,
        pa0 * ra1 + pa1 * ra0,
        pa0 * ra2 + pa1 * ra1 + pa2 * ra0,
        pa1 * ra2 + pa2 * ra1,
        pa2 * ra2,
    ];
    (b, a)
}

pub struct LoudnessReader {
    rate: u32,
    block: usize,
    filled: usize,
    sum_l: f64,
    sum_r: f64,
    blocks: VecDeque<f64>,
    left: Option<KWeight>,
    right: Option<KWeight>,
    peak: f32,
    momentary_lufs: f32,
    short_term_lufs: f32,
}

impl LoudnessReader {
    pub fn new() -> Self {
        Self {
            rate: 0,
            block: 0,
            filled: 0,
            sum_l: 0.0,
            sum_r: 0.0,
            blocks: VecDeque::new(),
            left: None,
            right: None,
            peak: 0.0,
            momentary_lufs: f32::NEG_INFINITY,
            short_term_lufs: f32::NEG_INFINITY,
        }
    }

    pub fn reset(&mut self) {
        *self = Self::new();
    }

    pub fn reading(&self) -> LoudnessReading {
        LoudnessReading {
            momentary_lufs: self.momentary_lufs,
            short_term_lufs: self.short_term_lufs,
            peak_db: if self.peak > 0.0 {
                db::linear_to_db(self.peak)
            } else {
                f32::NEG_INFINITY
            },
        }
    }

    pub fn push(&mut self, sample_rate: u32, left: &[f32], right: &[f32]) {
        if sample_rate < MIN_RATE {
            return;
        }
        if self.rate != sample_rate {
            self.reset();
            self.rate = sample_rate;
            self.block = (sample_rate as usize + 5) / 10;
            if self.block == 0 {
                self.block = 1;
            }
            self.left = Some(KWeight::new(sample_rate));
            self.right = Some(KWeight::new(sample_rate));
        }
        let frames = left.len().min(right.len());
        if frames == 0 {
            return;
        }
        let mut index = 0;
        while index < frames {
            let y_l;
            let y_r;
            {
                let Some(filter_l) = self.left.as_mut() else {
                    return;
                };
                let Some(filter_r) = self.right.as_mut() else {
                    return;
                };
                let l = finite_sample(left[index]);
                let r = finite_sample(right[index]);
                let abs = l.abs().max(r.abs());
                if abs > self.peak {
                    self.peak = abs;
                }
                y_l = filter_l.step(f64::from(l));
                y_r = filter_r.step(f64::from(r));
            }
            if y_l.is_finite() {
                self.sum_l += y_l * y_l;
            }
            if y_r.is_finite() {
                self.sum_r += y_r * y_r;
            }
            self.filled += 1;
            if self.filled >= self.block {
                self.close_block();
            }
            index += 1;
        }
    }

    fn close_block(&mut self) {
        self.blocks.push_back(self.sum_l + self.sum_r);
        if self.blocks.len() > SHORT_BLOCKS {
            self.blocks.pop_front();
        }
        self.sum_l = 0.0;
        self.sum_r = 0.0;
        self.filled = 0;
        self.momentary_lufs = window_lufs(&self.blocks, MOMENTARY_BLOCKS, self.block);
        self.short_term_lufs = window_lufs(&self.blocks, SHORT_BLOCKS, self.block);
    }
}

impl Default for LoudnessReader {
    fn default() -> Self {
        Self::new()
    }
}

fn window_lufs(blocks: &VecDeque<f64>, count: usize, block: usize) -> f32 {
    if blocks.len() < count || block == 0 {
        return f32::NEG_INFINITY;
    }
    let start = blocks.len() - count;
    let mut sum = 0.0;
    for value in blocks.iter().skip(start) {
        sum += *value;
    }
    let frames = (count * block) as f64;
    if frames <= 0.0 {
        return f32::NEG_INFINITY;
    }
    let energy = sum / frames;
    if energy <= 0.0 || !energy.is_finite() {
        return f32::NEG_INFINITY;
    }
    let lufs = 10.0 * energy.log10() - 0.691;
    if lufs.is_finite() {
        lufs as f32
    } else {
        f32::NEG_INFINITY
    }
}

fn finite_sample(sample: f32) -> f32 {
    if sample.is_finite() { sample } else { 0.0 }
}
