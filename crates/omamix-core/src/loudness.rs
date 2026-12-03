use std::collections::VecDeque;

use crate::db;

const MOMENTARY_BLOCKS: usize = 4;
const SHORT_BLOCKS: usize = 30;
const MIN_RATE: u32 = 16;
pub const INTEGRATED_HIST_MIN_LUFS: f64 = -70.0;
pub const INTEGRATED_HIST_MAX_LUFS: f64 = 10.0;
pub const INTEGRATED_HIST_STEP_LU: f64 = 0.1;
pub const INTEGRATED_HIST_BINS: usize = 801;
const RELATIVE_GATE_LU: f64 = 10.0;

const _: () = assert!(INTEGRATED_HIST_BINS == 801);
const _: () = assert!(std::mem::size_of::<[GateBin; INTEGRATED_HIST_BINS]>() <= 16 * 1024);

pub struct LoudnessReading {
    pub momentary_lufs: f32,
    pub short_term_lufs: f32,
    pub integrated_lufs: Option<f32>,
    pub peak_db: f32,
}

impl LoudnessReading {
    pub fn silence() -> Self {
        Self {
            momentary_lufs: f32::NEG_INFINITY,
            short_term_lufs: f32::NEG_INFINITY,
            integrated_lufs: None,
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

#[derive(Clone, Copy)]
struct GateBin {
    count: u64,
    energy: f64,
}

impl GateBin {
    const EMPTY: Self = Self {
        count: 0,
        energy: 0.0,
    };
}

pub struct LoudnessReader {
    rate: u32,
    block: usize,
    filled: usize,
    sum_l: f64,
    sum_r: f64,
    blocks: VecDeque<f64>,
    gates: [GateBin; INTEGRATED_HIST_BINS],
    gate_blocks: u32,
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
            gates: [GateBin::EMPTY; INTEGRATED_HIST_BINS],
            gate_blocks: 0,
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

    pub fn reset_integrated(&mut self) {
        self.gates = [GateBin::EMPTY; INTEGRATED_HIST_BINS];
        self.gate_blocks = 0;
    }

    pub fn reading(&self) -> LoudnessReading {
        LoudnessReading {
            momentary_lufs: self.momentary_lufs,
            short_term_lufs: self.short_term_lufs,
            integrated_lufs: self.integrated_lufs(),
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
        self.gate_blocks = self.gate_blocks.saturating_add(1);
        if self.gate_blocks >= MOMENTARY_BLOCKS as u32
            && let Some(energy) = gating_energy(&self.blocks, self.block)
        {
            self.note_gate(energy);
        }
    }

    fn note_gate(&mut self, energy: f64) {
        if energy <= 0.0 || !energy.is_finite() {
            return;
        }
        let lufs = 10.0 * energy.log10() - 0.691;
        if !lufs.is_finite() || lufs <= INTEGRATED_HIST_MIN_LUFS {
            return;
        }
        let index = if lufs >= INTEGRATED_HIST_MAX_LUFS {
            INTEGRATED_HIST_BINS - 1
        } else {
            let scaled = ((lufs - INTEGRATED_HIST_MIN_LUFS) / INTEGRATED_HIST_STEP_LU).floor();
            if !scaled.is_finite() || scaled < 0.0 || scaled >= INTEGRATED_HIST_BINS as f64 {
                INTEGRATED_HIST_BINS - 1
            } else {
                scaled as usize
            }
        };
        let bin = &mut self.gates[index];
        bin.count = bin.count.saturating_add(1);
        bin.energy += energy;
    }

    fn integrated_lufs(&self) -> Option<f32> {
        let mut abs_energy = 0.0;
        let mut abs_count = 0u64;
        for bin in &self.gates {
            abs_energy += bin.energy;
            abs_count += bin.count;
        }
        if abs_count == 0 || abs_energy <= 0.0 || !abs_energy.is_finite() {
            return None;
        }
        let threshold = (abs_energy / abs_count as f64) * 10f64.powf(-RELATIVE_GATE_LU / 10.0);
        if threshold <= 0.0 || !threshold.is_finite() {
            return None;
        }
        let mut rel_energy = 0.0;
        let mut rel_count = 0u64;
        for (index, bin) in self.gates.iter().enumerate() {
            if bin.count == 0 || bin.energy <= 0.0 || !bin.energy.is_finite() {
                continue;
            }
            if gate_bin_passes(index, bin, threshold) {
                rel_energy += bin.energy;
                rel_count += bin.count;
            }
        }
        if rel_count == 0 || rel_energy <= 0.0 || !rel_energy.is_finite() {
            return None;
        }
        let lufs = 10.0 * (rel_energy / rel_count as f64).log10() - 0.691;
        if lufs.is_finite() {
            Some(lufs as f32)
        } else {
            None
        }
    }
}

impl Default for LoudnessReader {
    fn default() -> Self {
        Self::new()
    }
}

fn gating_energy(blocks: &VecDeque<f64>, block: usize) -> Option<f64> {
    if blocks.len() < MOMENTARY_BLOCKS || block == 0 {
        return None;
    }
    let start = blocks.len() - MOMENTARY_BLOCKS;
    let mut sum = 0.0;
    for value in blocks.iter().skip(start) {
        sum += *value;
    }
    let frames = (MOMENTARY_BLOCKS * block) as f64;
    if frames <= 0.0 || !sum.is_finite() {
        return None;
    }
    let energy = sum / frames;
    if energy.is_finite() {
        Some(energy)
    } else {
        None
    }
}

fn lufs_to_energy(lufs: f64) -> f64 {
    10f64.powf((lufs + 0.691) / 10.0)
}

fn gate_bin_passes(index: usize, bin: &GateBin, threshold: f64) -> bool {
    let low = INTEGRATED_HIST_MIN_LUFS + index as f64 * INTEGRATED_HIST_STEP_LU;
    let low_energy = lufs_to_energy(low);
    if low_energy > threshold {
        return true;
    }
    if index + 1 < INTEGRATED_HIST_BINS {
        let high = low + INTEGRATED_HIST_STEP_LU;
        if lufs_to_energy(high) <= threshold {
            return false;
        }
    }
    let mean = bin.energy / bin.count as f64;
    mean > threshold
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

#[cfg(test)]
mod integrated_tests {
    use super::*;

    fn amp(db: f32) -> f32 {
        10f32.powf(db / 20.0)
    }

    fn stereo(rate: u32, freq: f32, amplitude: f32, seconds: f32) -> (Vec<f32>, Vec<f32>) {
        let frames = (rate as f32 * seconds).round() as usize;
        let mut left = Vec::with_capacity(frames);
        let mut right = Vec::with_capacity(frames);
        let step = freq / rate as f32;
        let mut phase = 0.0f32;
        for _ in 0..frames {
            let sample = (phase * std::f32::consts::TAU).sin() * amplitude;
            left.push(sample);
            right.push(sample);
            phase += step;
            if phase >= 1.0 {
                phase -= 1.0;
            }
        }
        (left, right)
    }

    fn feed(reader: &mut LoudnessReader, rate: u32, left: &[f32], right: &[f32]) {
        let mut index = 0;
        while index < left.len() {
            let end = (index + 480).min(left.len());
            reader.push(rate, &left[index..end], &right[index..end]);
            index = end;
        }
    }

    fn integrated_of(rate: u32, parts: &[(f32, f32)]) -> Option<f32> {
        let mut reader = LoudnessReader::new();
        for (db, seconds) in parts {
            if db.is_finite() {
                let (left, right) = stereo(rate, 1000.0, amp(*db), *seconds);
                feed(&mut reader, rate, &left, &right);
            } else {
                let frames = (rate as f32 * seconds).round() as usize;
                let zeros = vec![0.0f32; frames];
                feed(&mut reader, rate, &zeros, &zeros);
            }
        }
        reader.reading().integrated_lufs
    }

    fn within(actual: f32, expected: f32, tol: f32) -> bool {
        (actual - expected).abs() < tol
    }

    #[test]
    fn integrated_histogram_size_is_fixed() {
        assert_eq!(INTEGRATED_HIST_BINS, 801);
        let span = ((INTEGRATED_HIST_MAX_LUFS - INTEGRATED_HIST_MIN_LUFS) / INTEGRATED_HIST_STEP_LU)
            .round() as usize;
        assert_eq!(span + 1, INTEGRATED_HIST_BINS);
        let mut reader = LoudnessReader::new();
        assert_eq!(reader.gates.len(), INTEGRATED_HIST_BINS);
        let bytes = std::mem::size_of_val(&reader.gates);
        assert!(bytes <= 16 * 1024, "{bytes}");
        let (left, right) = stereo(48_000, 1000.0, 0.1, 8.0);
        feed(&mut reader, 48_000, &left, &right);
        let blocks: u64 = reader.gates.iter().map(|bin| bin.count).sum();
        assert!(blocks > 70, "{blocks}");
        assert_eq!(reader.gates.len(), INTEGRATED_HIST_BINS);
        assert_eq!(std::mem::size_of_val(&reader.gates), bytes);
        let (more_l, more_r) = stereo(48_000, 1000.0, 0.1, 8.0);
        feed(&mut reader, 48_000, &more_l, &more_r);
        let later: u64 = reader.gates.iter().map(|bin| bin.count).sum();
        assert!(later > blocks, "{later} {blocks}");
        assert_eq!(reader.gates.len(), INTEGRATED_HIST_BINS);
        assert_eq!(std::mem::size_of_val(&reader.gates), bytes);
    }

    #[test]
    fn integrated_1khz_minus_23_dbfs_is_within_a_tenth() {
        let value = integrated_of(48_000, &[(-23.0, 20.0)]).expect("integrated");
        assert!(
            within(value, -23.0, 0.1),
            "integrated {value} is not within 0.1 LU of -23.0"
        );
        assert!(
            !within(value, -22.0, 0.1),
            "a 1 dB miss must fail the 0.1 check, got {value}"
        );
        let hot = integrated_of(48_000, &[(-22.0, 20.0)]).expect("hot");
        assert!(
            !within(hot, -23.0, 0.1),
            "1 dB hotter must miss -23.0, got {hot}"
        );
        assert!(
            within(hot, -22.0, 0.1),
            "1 dB hotter should read near -22.0, got {hot}"
        );
    }

    #[test]
    fn integrated_absolute_gate_ignores_silence() {
        let loud = integrated_of(48_000, &[(-20.0, 10.0)]).expect("loud");
        assert!(within(loud, -20.0, 0.15), "loud only {loud}");
        let gated =
            integrated_of(48_000, &[(-20.0, 10.0), (f32::NEG_INFINITY, 10.0)]).expect("gated");
        assert!(
            within(gated, -20.0, 0.15),
            "silence must stay near -20, got {gated}"
        );
        assert!(
            (gated - (loud - 3.0)).abs() > 1.0,
            "averaging the silence would sit about 3 LU lower, got {gated} from {loud}"
        );
        assert!(integrated_of(48_000, &[(-80.0, 2.0)]).is_none());
        let above = integrated_of(48_000, &[(-60.0, 2.0)]).expect("above the absolute gate");
        assert!(
            within(above, -60.0, 0.2),
            "a block above -70 LUFS must count, got {above}"
        );
    }

    #[test]
    fn integrated_relative_gate_drops_the_quiet_passage() {
        let loud = integrated_of(48_000, &[(-20.0, 10.0)]).expect("loud");
        let gated = integrated_of(48_000, &[(-20.0, 10.0), (-40.0, 10.0)]).expect("gated");
        assert!(
            within(gated, loud, 0.15),
            "the quiet passage must drop, gated {gated} loud {loud}"
        );
        let kept = integrated_of(48_000, &[(-20.0, 10.0), (-26.0, 10.0)]).expect("kept");
        assert!(
            (kept - loud).abs() > 1.0,
            "6 LU down must stay in the average, kept {kept} loud {loud}"
        );
        assert!(
            (kept - gated).abs() > 1.0,
            "the relative gate must separate 6 LU from 20 LU, kept {kept} gated {gated}"
        );
    }

    #[test]
    fn reset_integrated_clears_to_none_and_keeps_momentary() {
        let (left, right) = stereo(48_000, 1000.0, 0.1, 2.0);
        let mut reader = LoudnessReader::new();
        assert!(reader.reading().integrated_lufs.is_none());
        feed(&mut reader, 48_000, &left, &right);
        let before = reader.reading();
        assert!(before.integrated_lufs.is_some());
        assert!(before.momentary_lufs.is_finite());
        assert!(before.short_term_lufs.is_infinite());
        reader.reset_integrated();
        let cleared = reader.reading();
        assert!(cleared.integrated_lufs.is_none());
        assert_eq!(
            cleared.momentary_lufs.to_bits(),
            before.momentary_lufs.to_bits()
        );
        assert_eq!(
            cleared.short_term_lufs.to_bits(),
            before.short_term_lufs.to_bits()
        );
        let (short_l, short_r) = stereo(48_000, 1000.0, 0.1, 0.3);
        feed(&mut reader, 48_000, &short_l, &short_r);
        assert!(reader.reading().integrated_lufs.is_none());
        assert!(reader.reading().momentary_lufs.is_finite());
        let (rest_l, rest_r) = stereo(48_000, 1000.0, 0.1, 0.2);
        feed(&mut reader, 48_000, &rest_l, &rest_r);
        assert!(reader.reading().integrated_lufs.is_some());
        reader.reset();
        assert!(reader.reading().integrated_lufs.is_none());
        assert!(reader.reading().momentary_lufs.is_infinite());
    }
}
