use std::f32::consts::PI;

pub const SPECTRUM_FFT: usize = 1024;
const BAND_COUNT: usize = 32;
const MIN_DB: f32 = -90.0;
const FALL_DB_PER_SEC: f32 = 24.0;

pub struct Spectrum {
    history: [f32; SPECTRUM_FFT],
    filled: usize,
    write: usize,
    window: [f32; SPECTRUM_FFT],
    re: [f32; SPECTRUM_FFT],
    im: [f32; SPECTRUM_FFT],
    bands: [f32; BAND_COUNT],
    window_sum: f32,
}

impl Default for Spectrum {
    fn default() -> Self {
        Self::new()
    }
}

impl Spectrum {
    pub fn new() -> Self {
        let mut window = [0.0f32; SPECTRUM_FFT];
        let mut sum = 0.0f64;
        for (index, slot) in window.iter_mut().enumerate() {
            let w = 0.5 * (1.0 - (2.0 * PI * index as f32 / SPECTRUM_FFT as f32).cos());
            *slot = w;
            sum += f64::from(w);
        }
        let window_sum = sum.max(1.0e-12) as f32;
        Self {
            history: [0.0; SPECTRUM_FFT],
            filled: 0,
            write: 0,
            window,
            re: [0.0; SPECTRUM_FFT],
            im: [0.0; SPECTRUM_FFT],
            bands: [MIN_DB; BAND_COUNT],
            window_sum,
        }
    }

    pub fn push(&mut self, l: &[f32], r: &[f32]) {
        let count = l.len().min(r.len());
        for index in 0..count {
            let left = if l[index].is_finite() { l[index] } else { 0.0 };
            let right = if r[index].is_finite() { r[index] } else { 0.0 };
            let mono = 0.5 * (left + right);
            self.history[self.write] = mono;
            self.write = (self.write + 1) % SPECTRUM_FFT;
            if self.filled < SPECTRUM_FFT {
                self.filled += 1;
            }
        }
    }

    pub fn update(&mut self, sample_rate: u32, dt: f32) {
        let fall = FALL_DB_PER_SEC * dt.max(0.0);
        if sample_rate == 0 || self.filled < SPECTRUM_FFT {
            for band in &mut self.bands {
                *band = (*band - fall).max(MIN_DB);
            }
            return;
        }
        let edges = Self::band_edges_hz(sample_rate);
        for index in 0..SPECTRUM_FFT {
            let hist_index = (self.write + index) % SPECTRUM_FFT;
            self.re[index] = self.history[hist_index] * self.window[index];
            self.im[index] = 0.0;
        }
        fft_in_place(&mut self.re, &mut self.im);
        let window_sum = self.window_sum;
        let bin_hz = sample_rate as f32 / SPECTRUM_FFT as f32;
        let nyquist_bin = SPECTRUM_FFT / 2;
        let mut target = [MIN_DB; BAND_COUNT];
        for band in 0..BAND_COUNT {
            let low = edges[band];
            let high = edges[band + 1];
            if high <= low {
                continue;
            }
            let low_bin = (low / bin_hz).floor() as usize;
            let high_bin = ((high / bin_hz).ceil() as usize).min(nyquist_bin);
            let first = low_bin.min(nyquist_bin);
            let last = if high_bin <= low_bin {
                first
            } else {
                high_bin.saturating_sub(1).min(nyquist_bin)
            };
            let mut peak_amp = 0.0f32;
            for bin in first..=last {
                let amp =
                    scaled_amplitude(self.re[bin], self.im[bin], window_sum, bin, nyquist_bin);
                peak_amp = peak_amp.max(amp);
            }
            if peak_amp > 0.0 {
                target[band] = amplitude_db(f64::from(peak_amp));
            }
        }
        for (band, value) in self.bands.iter_mut().zip(target) {
            if value > *band {
                *band = value;
            } else {
                *band = (*band - fall).max(value).max(MIN_DB);
            }
        }
    }

    pub fn clear(&mut self) {
        self.history.fill(0.0);
        self.filled = 0;
        self.write = 0;
        self.bands.fill(MIN_DB);
    }

    pub fn bands(&self) -> &[f32] {
        &self.bands
    }

    pub fn band_edges_hz(sample_rate: u32) -> [f32; BAND_COUNT + 1] {
        let mut edges = [0.0f32; BAND_COUNT + 1];
        let nyquist = if sample_rate == 0 {
            20_000.0
        } else {
            (sample_rate as f32 * 0.5).min(20_000.0)
        };
        let low = 20.0f32;
        if nyquist <= low {
            edges.fill(nyquist);
            return edges;
        }
        let ratio = (nyquist / low).ln();
        for (index, edge) in edges.iter_mut().enumerate().take(BAND_COUNT + 1) {
            let t = index as f32 / BAND_COUNT as f32;
            *edge = low * (ratio * t).exp();
        }
        edges[BAND_COUNT] = nyquist;
        edges
    }
}

fn scaled_amplitude(re: f32, im: f32, window_sum: f32, bin: usize, nyquist_bin: usize) -> f32 {
    let mut amp = (re * re + im * im).sqrt() / window_sum.max(1.0e-12);
    if bin > 0 && bin < nyquist_bin {
        amp *= 2.0;
    }
    amp
}

fn amplitude_db(amp: f64) -> f32 {
    let amp = amp.max(1.0e-20);
    let db = 20.0 * amp.log10();
    db.clamp(f64::from(MIN_DB), 0.0) as f32
}

fn fft_in_place(re: &mut [f32], im: &mut [f32]) {
    let n = re.len();
    debug_assert!(n.is_power_of_two());
    bit_reverse_permute(re, im);
    let mut size = 2;
    while size <= n {
        let half = size / 2;
        let step = n / size;
        for chunk in (0..n).step_by(size) {
            for index in 0..half {
                let twiddle = -2.0 * PI * (index * step) as f32 / n as f32;
                let wr = twiddle.cos();
                let wi = twiddle.sin();
                let even = chunk + index;
                let odd = even + half;
                let tr = re[odd] * wr - im[odd] * wi;
                let ti = re[odd] * wi + im[odd] * wr;
                re[odd] = re[even] - tr;
                im[odd] = im[even] - ti;
                re[even] += tr;
                im[even] += ti;
            }
        }
        size *= 2;
    }
}

fn bit_reverse_permute(re: &mut [f32], im: &mut [f32]) {
    let n = re.len();
    let bits = n.trailing_zeros() as usize;
    for index in 0..n {
        let rev = index.reverse_bits() >> (usize::BITS as usize - bits);
        if rev > index {
            re.swap(index, rev);
            im.swap(index, rev);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_alloc::{arm, disarm};

    fn push_sine(spec: &mut Spectrum, rate: u32, freq: f32, amp: f32, frames: usize) {
        let step = freq / rate as f32;
        let mut phase = 0.0f32;
        let mut left = Vec::with_capacity(frames);
        let mut right = Vec::with_capacity(frames);
        for _ in 0..frames {
            let sample = (phase * 2.0 * PI).sin() * amp;
            left.push(sample);
            right.push(sample);
            phase += step;
            if phase >= 1.0 {
                phase -= 1.0;
            }
        }
        spec.push(&left, &right);
    }

    fn peak_db_near_freq(spec: &Spectrum, rate: u32, hz: f32) -> f32 {
        let edges = Spectrum::band_edges_hz(rate);
        let mut peak = MIN_DB;
        for (index, &db) in spec.bands().iter().enumerate() {
            if edges[index] <= hz && hz < edges[index + 1] {
                peak = peak.max(db);
            }
        }
        peak
    }

    #[test]
    fn sine_peak_near_0_dbfs() {
        let rate = 48_000u32;
        let mut spec = Spectrum::new();
        push_sine(&mut spec, rate, 1000.0, 1.0, SPECTRUM_FFT * 3);
        spec.update(rate, 0.1);
        let peak = peak_db_near_freq(&spec, rate, 1000.0);
        assert!(peak > -3.0, "peak {peak}");
        assert!(peak < 0.5, "peak {peak}");
    }

    #[test]
    fn sine_peak_near_minus_20_dbfs() {
        let rate = 48_000u32;
        let mut spec = Spectrum::new();
        push_sine(&mut spec, rate, 1000.0, 0.1, SPECTRUM_FFT * 3);
        spec.update(rate, 0.1);
        let peak = peak_db_near_freq(&spec, rate, 1000.0);
        assert!(peak > -23.0, "peak {peak}");
        assert!(peak < -17.0, "peak {peak}");
    }

    #[test]
    fn sine_on_bin_low_band_near_minus_20_dbfs() {
        let rate = 48_000u32;
        let freq = rate as f32 / SPECTRUM_FFT as f32;
        let mut spec = Spectrum::new();
        push_sine(&mut spec, rate, freq, 0.1, SPECTRUM_FFT * 3);
        spec.update(rate, 0.1);
        let peak = peak_db_near_freq(&spec, rate, freq);
        assert!(peak > -22.0, "peak {peak}");
        assert!(peak < -18.0, "peak {peak}");
    }

    #[test]
    fn silence_reads_min_db() {
        let mut spec = Spectrum::new();
        spec.update(48_000, 0.5);
        assert!(spec.bands().iter().all(|&db| (db - MIN_DB).abs() < 0.01));
    }

    #[test]
    fn nan_and_inf_safe() {
        let mut spec = Spectrum::new();
        spec.push(&[f32::NAN, f32::INFINITY], &[f32::NEG_INFINITY, 1.0]);
        spec.update(48_000, 0.0);
        assert!(spec.bands().iter().all(|db| db.is_finite()));
    }

    #[test]
    fn sample_rate_zero_safe() {
        let mut spec = Spectrum::new();
        push_sine(&mut spec, 48_000, 440.0, 0.1, SPECTRUM_FFT);
        spec.update(0, 0.1);
        assert!(spec.bands().iter().all(|&db| (db - MIN_DB).abs() < 0.01));
    }

    #[test]
    fn edges_monotonic_and_capped_at_nyquist() {
        for rate in [44_100u32, 48_000, 96_000] {
            let edges = Spectrum::band_edges_hz(rate);
            let nyquist = rate as f32 * 0.5;
            for pair in edges.windows(2) {
                assert!(pair[0] <= pair[1]);
            }
            assert!((edges[BAND_COUNT] - nyquist.min(20_000.0)).abs() < 0.5);
        }
    }

    #[test]
    fn update_allocates_nothing_after_construction() {
        let rate = 48_000u32;
        let mut spec = Spectrum::new();
        push_sine(&mut spec, rate, 500.0, 0.25, SPECTRUM_FFT * 2);
        arm();
        spec.update(rate, 1.0 / 60.0);
        let count = disarm();
        assert_eq!(count, 0);
    }
}
