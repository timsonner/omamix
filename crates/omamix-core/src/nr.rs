use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Once, OnceLock};

use crate::params::STRIP_SLOT_COUNT;

pub const NR_RATE: u32 = 48_000;
pub const NR_FRAME: usize = nnnoiseless::DenoiseState::FRAME_SIZE;
const SCALE: f32 = 32_768.0;
const HIST: usize = 8;
const MAX_DELAY: usize = 8_192;
const WET_CAP: usize = 4_096;
const RATE_MIN: u32 = 8_000;
const RATE_MAX: u32 = 384_000;

pub fn clamp_rate(rate: u32) -> u32 {
    if (RATE_MIN..=RATE_MAX).contains(&rate) {
        rate
    } else {
        NR_RATE
    }
}

pub fn clamp_mix(mix: f32) -> f32 {
    if mix.is_finite() {
        mix.clamp(0.0, 1.0)
    } else {
        1.0
    }
}

pub fn delay_samples(rate: u32) -> u32 {
    scaled_samples(DELAY_AT_48K, rate)
}

fn library_delay_samples(rate: u32) -> u32 {
    scaled_samples(LIB_AT_48K, rate)
}

const FADE_MS: u32 = 15;

pub fn fade_samples(rate: u32) -> u32 {
    let rate = clamp_rate(rate);
    let num = u64::from(FADE_MS) * u64::from(rate);
    u32::try_from(num.div_ceil(1_000))
        .unwrap_or(u32::MAX)
        .max(1)
}

fn fade_step(rate: u32) -> f32 {
    1.0 / fade_samples(rate) as f32
}

fn equal_power(gain: f32) -> (f32, f32) {
    let gain = gain.clamp(0.0, 1.0);
    let theta = gain * std::f32::consts::FRAC_PI_2;
    let (dry, wet) = (theta.cos(), theta.sin());
    if dry.is_finite() && wet.is_finite() {
        (dry, wet)
    } else {
        (1.0, 0.0)
    }
}

fn finite_sample(sample: f32) -> f32 {
    if sample.is_finite() { sample } else { 0.0 }
}

fn scaled_samples(at_48k: u32, rate: u32) -> u32 {
    let rate = clamp_rate(rate);
    let num = u64::from(at_48k) * u64::from(rate);
    let den = u64::from(NR_RATE);
    let samples = num.div_ceil(den);
    u32::try_from(samples).unwrap_or(u32::MAX).max(1)
}

const LIB_AT_48K: u32 = NR_FRAME as u32;
const DELAY_AT_48K: u32 = LIB_AT_48K * 2;

fn model() -> &'static nnnoiseless::RnnModel {
    static MODEL: OnceLock<nnnoiseless::RnnModel> = OnceLock::new();
    MODEL.get_or_init(nnnoiseless::RnnModel::default)
}

fn warm_library() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let mut state = nnnoiseless::DenoiseState::with_model(model());
        let input = [0.0f32; NR_FRAME];
        let mut output = [0.0f32; NR_FRAME];
        let _ = state.process_frame(&mut output, &input);
        std::hint::black_box(output);
    });
}

pub fn warm_model() {
    warm_library();
}

fn new_state() -> Box<nnnoiseless::DenoiseState<'static>> {
    warm_library();
    nnnoiseless::DenoiseState::with_model(model())
}

struct Denoiser(Box<nnnoiseless::DenoiseState<'static>>);

impl Denoiser {
    fn new() -> Self {
        Self(new_state())
    }

    fn process(&mut self, output: &mut [f32], input: &[f32]) {
        let _ = self.0.process_frame(output, input);
    }
}

struct Channel {
    state: Denoiser,
    frame: [f32; NR_FRAME],
    fill: usize,
    hist: [f32; HIST],
    in_count: u64,
    next_k: u64,
    wet: Box<[f32]>,
    wet_abs: u64,
    dry: Box<[f32]>,
    rate: u32,
    delay: usize,
    misses: u64,
}

impl Channel {
    fn new(rate: u32) -> Self {
        let rate = clamp_rate(rate);
        Self {
            state: Denoiser::new(),
            frame: [0.0; NR_FRAME],
            fill: 0,
            hist: [0.0; HIST],
            in_count: 0,
            next_k: 0,
            wet: vec![0.0; WET_CAP].into_boxed_slice(),
            wet_abs: 0,
            dry: vec![0.0; MAX_DELAY].into_boxed_slice(),
            rate,
            delay: delay_samples(rate) as usize,
            misses: 0,
        }
    }

    fn primed(rate: u32) -> Self {
        let mut channel = Self::new(rate);
        channel.prime();
        channel
    }

    fn prime(&mut self) {
        for _ in 0..(NR_FRAME * 2) {
            self.push_48k(0.0);
        }
    }

    fn set_rate(&mut self, rate: u32) {
        let rate = clamp_rate(rate);
        if self.rate == rate {
            return;
        }
        self.rate = rate;
        self.reset_line();
    }

    fn reset_line(&mut self) {
        self.frame.fill(0.0);
        self.fill = 0;
        self.hist.fill(0.0);
        self.in_count = 0;
        self.next_k = 0;
        self.wet.fill(0.0);
        self.wet_abs = 0;
        self.dry.fill(0.0);
        self.delay = delay_samples(self.rate) as usize;
        self.misses = 0;
    }

    fn push(&mut self, sample: f32, mix: f32) -> (f32, bool) {
        let x = if sample.is_finite() { sample } else { 0.0 };
        let n = self.in_count;
        self.hist[(n as usize) % HIST] = x;
        self.dry[(n as usize) % MAX_DELAY] = x;
        self.in_count = n + 1;
        self.feed(n);
        let delay = self.delay as u64;
        if n < delay {
            return (0.0, false);
        }
        let t = n - delay;
        let dry = self.dry[(t as usize) % MAX_DELAY];
        let wet = self.sample_wet(t + u64::from(library_delay_samples(self.rate)));
        let mix = clamp_mix(mix);
        let y = dry * (1.0 - mix) + wet * mix;
        (finite_sample(y), true)
    }

    fn feed(&mut self, n: u64) {
        let rate = self.rate;
        while self.ready(self.next_k, n) {
            let pos = self.next_k * u64::from(rate);
            let i0 = pos / u64::from(NR_RATE);
            let rem = pos % u64::from(NR_RATE);
            let frac = rem as f32 / NR_RATE as f32;
            let s0 = self.hist_at(i0);
            let s1 = if rem == 0 { s0 } else { self.hist_at(i0 + 1) };
            let sample = s0 + (s1 - s0) * frac;
            self.push_48k(sample * SCALE);
            self.next_k += 1;
        }
    }

    fn ready(&self, k: u64, n: u64) -> bool {
        let pos = k * u64::from(self.rate);
        let i0 = pos / u64::from(NR_RATE);
        let rem = pos % u64::from(NR_RATE);
        if i0 > n {
            return false;
        }
        rem == 0 || i0 < n
    }

    fn hist_at(&self, index: u64) -> f32 {
        if self.in_count == 0 || index >= self.in_count {
            return 0.0;
        }
        let newest = self.in_count - 1;
        if newest - index >= HIST as u64 {
            return 0.0;
        }
        self.hist[(index as usize) % HIST]
    }

    fn push_48k(&mut self, sample: f32) {
        self.frame[self.fill] = if sample.is_finite() { sample } else { 0.0 };
        self.fill += 1;
        if self.fill < NR_FRAME {
            return;
        }
        self.fill = 0;
        let mut out = [0.0f32; NR_FRAME];
        let frame = self.frame;
        self.state.process(&mut out, &frame);
        for sample in out {
            let y = sample / SCALE;
            let index = (self.wet_abs as usize) % WET_CAP;
            self.wet[index] = if y.is_finite() { y } else { 0.0 };
            self.wet_abs += 1;
        }
    }

    fn sample_wet(&mut self, t: u64) -> f32 {
        let num = t * u64::from(NR_RATE);
        let i0 = num / u64::from(self.rate);
        let rem = num % u64::from(self.rate);
        let frac = rem as f32 / self.rate as f32;
        let a = self.wet_at(i0);
        let b = if rem == 0 { a } else { self.wet_at(i0 + 1) };
        a + (b - a) * frac
    }

    fn wet_at(&mut self, index: u64) -> f32 {
        if self.wet_abs == 0 || index >= self.wet_abs {
            self.misses = self.misses.saturating_add(1);
            return 0.0;
        }
        if self.wet_abs - index > WET_CAP as u64 {
            self.misses = self.misses.saturating_add(1);
            return 0.0;
        }
        self.wet[(index as usize) % WET_CAP]
    }
}

struct Pair {
    left: Channel,
    right: Channel,
}

impl Pair {
    fn new(rate: u32) -> Self {
        Self {
            left: Channel::primed(rate),
            right: Channel::primed(rate),
        }
    }

    fn set_rate(&mut self, rate: u32) {
        self.left.set_rate(rate);
        self.right.set_rate(rate);
    }

    fn reset_line(&mut self) {
        self.left.reset_line();
        self.right.reset_line();
    }

    fn push(&mut self, left: f32, right: f32, mix: f32) -> (f32, f32, bool) {
        let (left, ready_l) = self.left.push(left, mix);
        let (right, ready_r) = self.right.push(right, mix);
        (left, right, ready_l && ready_r)
    }
}

pub struct NrState {
    pair: Box<Pair>,
    built_on: std::thread::ThreadId,
}

impl NrState {
    pub fn build(rate: u32) -> Self {
        warm_library();
        Self {
            pair: Box::new(Pair::new(rate)),
            built_on: std::thread::current().id(),
        }
    }

    pub fn built_on(&self) -> std::thread::ThreadId {
        self.built_on
    }

    pub fn warm_planner(&mut self) {
        self.pair.left.prime();
        self.pair.right.prime();
    }

    pub fn into_raw(self) -> *mut u8 {
        let NrState { pair, built_on: _ } = self;
        Box::into_raw(pair) as *mut u8
    }

    pub fn from_raw(ptr: *mut u8) -> Option<Self> {
        if ptr.is_null() {
            None
        } else {
            Some(Self {
                pair: unsafe { Box::from_raw(ptr as *mut Pair) },
                built_on: std::thread::current().id(),
            })
        }
    }
}

struct Slot {
    pair: Option<Box<Pair>>,
    enabled: bool,
    gain: f32,
    gain_step: f32,
    primed: bool,
    mix_y: f32,
    mix_target: f32,
    mix_coeff: f32,
}

impl Slot {
    fn new() -> Self {
        Self {
            pair: None,
            enabled: false,
            gain: 0.0,
            gain_step: fade_step(NR_RATE),
            primed: false,
            mix_y: 1.0,
            mix_target: 1.0,
            mix_coeff: 1.0,
        }
    }

    fn note(&mut self, enabled: bool, mix: f32, rate: u32) {
        let mix = clamp_mix(mix);
        self.gain_step = fade_step(rate);
        self.mix_coeff = crate::params::one_pole_coeff(rate, crate::params::SMOOTH_TAU_SECS);
        if enabled && self.pair.is_none() {
            self.enabled = false;
            self.mix_target = mix;
            return;
        }
        let rising = enabled && !self.enabled;
        if rising && self.gain <= 0.0 {
            if let Some(pair) = self.pair.as_mut() {
                pair.reset_line();
            }
            self.gain = 0.0;
            self.primed = false;
            self.mix_y = mix;
        }
        self.enabled = enabled;
        self.mix_target = mix;
    }

    fn set_rate(&mut self, rate: u32) {
        self.gain_step = fade_step(rate);
        self.mix_coeff = crate::params::one_pole_coeff(rate, crate::params::SMOOTH_TAU_SECS);
        if let Some(pair) = self.pair.as_mut() {
            pair.set_rate(rate);
        }
    }

    fn smooth_mix(&mut self) -> f32 {
        let target = self.mix_target;
        let y = self.mix_y + self.mix_coeff * (target - self.mix_y);
        let y = if y.is_finite() { y } else { target };
        self.mix_y = if (y - target).abs() < 1.0e-5 {
            target
        } else {
            y
        };
        self.mix_y
    }

    fn tick(&mut self, left: f32, right: f32) -> (f32, f32) {
        if !self.enabled && self.gain <= 0.0 {
            return (left, right);
        }
        let mix = self.smooth_mix();
        let Some(pair) = self.pair.as_mut() else {
            return (left, right);
        };
        let (wet_l, wet_r, ready) = pair.push(left, right, mix);
        if self.enabled {
            if !self.primed {
                if !ready {
                    return (left, right);
                }
                self.primed = true;
            }
            let next = self.gain + self.gain_step;
            self.gain = if next >= 1.0 { 1.0 } else { next };
        } else {
            let next = self.gain - self.gain_step;
            self.gain = if next <= 0.0 { 0.0 } else { next };
            if self.gain <= 0.0 {
                self.primed = false;
                return (left, right);
            }
        }
        if self.gain >= 1.0 {
            return (wet_l, wet_r);
        }
        let (dry_g, wet_g) = equal_power(self.gain);
        (
            finite_sample(left * dry_g + wet_l * wet_g),
            finite_sample(right * dry_g + wet_r * wet_g),
        )
    }
}

pub struct NrRuntime {
    slots: Box<[Slot]>,
    rate: u32,
}

impl std::fmt::Debug for NrRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NrRuntime")
            .field("rate", &self.rate)
            .field("slots", &self.slots.len())
            .finish()
    }
}

impl NrRuntime {
    pub fn new(rate: u32) -> Self {
        let rate = clamp_rate(rate);
        let slots = (0..STRIP_SLOT_COUNT)
            .map(|_| Slot::new())
            .collect::<Vec<_>>()
            .into_boxed_slice();
        Self { slots, rate }
    }

    pub fn install(&mut self, slot: usize, state: NrState) -> Option<NrState> {
        let Some(slot) = self.slots.get_mut(slot) else {
            return Some(state);
        };
        let NrState { pair, built_on } = state;
        slot.pair
            .replace(pair)
            .map(|pair| NrState { pair, built_on })
    }

    pub fn take(&mut self, slot: usize) -> Option<NrState> {
        let slot = self.slots.get_mut(slot)?;
        slot.enabled = false;
        slot.gain = 0.0;
        slot.primed = false;
        slot.pair.take().map(|pair| NrState {
            pair,
            built_on: std::thread::current().id(),
        })
    }

    pub fn adopt_slot(&mut self, slot: usize, enabled: bool, mix: f32) {
        let rate = self.rate;
        if let Some(slot) = self.slots.get_mut(slot) {
            slot.note(enabled, mix, rate);
        }
    }

    pub fn set_rate(&mut self, rate: u32) {
        let rate = clamp_rate(rate);
        if self.rate == rate {
            return;
        }
        self.rate = rate;
        for slot in self.slots.iter_mut() {
            slot.set_rate(rate);
        }
    }

    pub fn set(&mut self, slot: usize, enabled: bool, mix: f32) {
        let rate = self.rate;
        if let Some(slot) = self.slots.get_mut(slot) {
            if enabled && slot.pair.is_none() {
                let NrState { pair, built_on: _ } = NrState::build(rate);
                slot.pair = Some(pair);
            }
            slot.note(enabled, mix, rate);
        }
    }

    pub fn adopt(&mut self, bank: &NrBank, rate: u32) {
        self.set_rate(rate);
        let rate = self.rate;
        for (index, slot) in self.slots.iter_mut().enumerate() {
            let (enabled, mix) = bank.load(index);
            slot.note(enabled, mix, rate);
        }
    }

    pub fn reset_slot(&mut self, slot: usize) {
        drop(self.take(slot));
    }

    pub fn tick(&mut self, slot: usize, left: f32, right: f32) -> (f32, f32) {
        match self.slots.get_mut(slot) {
            Some(slot) => slot.tick(left, right),
            None => (left, right),
        }
    }

    pub fn misses(&self, slot: usize) -> u64 {
        self.slots
            .get(slot)
            .and_then(|slot| slot.pair.as_ref())
            .map(|pair| pair.left.misses.saturating_add(pair.right.misses))
            .unwrap_or(0)
    }
}

pub struct NrBank {
    slots: [AtomicU64; STRIP_SLOT_COUNT],
}

impl NrBank {
    pub fn new() -> Self {
        Self {
            slots: std::array::from_fn(|_| AtomicU64::new(pack(false, 1.0))),
        }
    }

    pub fn store(&self, slot: usize, enabled: bool, mix: f32) -> bool {
        let Some(slot) = self.slots.get(slot) else {
            return false;
        };
        let next = pack(enabled, mix);
        let prev = slot.swap(next, Ordering::AcqRel);
        prev != next
    }

    pub fn load(&self, slot: usize) -> (bool, f32) {
        let Some(slot) = self.slots.get(slot) else {
            return (false, 1.0);
        };
        unpack(slot.load(Ordering::Acquire))
    }

    pub fn reset_slot(&self, slot: usize) {
        if let Some(slot) = self.slots.get(slot) {
            slot.store(pack(false, 1.0), Ordering::Release);
        }
    }

    pub fn delay_samples(&self, rate: u32) -> u32 {
        if self
            .slots
            .iter()
            .any(|slot| unpack(slot.load(Ordering::Acquire)).0)
        {
            delay_samples(rate)
        } else {
            0
        }
    }

    pub fn delay_samples_included(&self, rate: u32, excluded: u64) -> u32 {
        let any = self.slots.iter().enumerate().any(|(slot, cell)| {
            if slot < 64 && excluded & (1_u64 << slot) != 0 {
                return false;
            }
            unpack(cell.load(Ordering::Acquire)).0
        });
        if any { delay_samples(rate) } else { 0 }
    }
}

impl Default for NrBank {
    fn default() -> Self {
        Self::new()
    }
}

fn pack(enabled: bool, mix: f32) -> u64 {
    let bits = u64::from(clamp_mix(mix).to_bits());
    if enabled { bits | (1 << 32) } else { bits }
}

fn unpack(bits: u64) -> (bool, f32) {
    let enabled = bits & (1 << 32) != 0;
    let mix = clamp_mix(f32::from_bits(bits as u32));
    (enabled, mix)
}

pub fn scene_delay_samples(mut enabled: impl Iterator<Item = bool>, rate: u32) -> u32 {
    if enabled.any(|on| on) {
        delay_samples(rate)
    } else {
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fade_samples_integer_ceil(rate: u32) -> u32 {
        let rate = clamp_rate(rate);
        let num = u64::from(FADE_MS) * u64::from(rate);
        u32::try_from(num.div_ceil(1_000))
            .unwrap_or(u32::MAX)
            .max(1)
    }

    #[test]
    fn fade_samples_matches_integer_ceil_across_clamp_range() {
        for rate in RATE_MIN..=RATE_MAX {
            assert_eq!(
                fade_samples(rate),
                fade_samples_integer_ceil(rate),
                "rate {rate}"
            );
        }
    }

    #[test]
    fn fade_samples_spot_values() {
        assert_eq!(fade_samples(8_000), 120);
        assert_eq!(fade_samples(44_100), 662);
        assert_eq!(fade_samples(48_000), 720);
        assert_eq!(fade_samples(96_000), 1_440);
    }
}
