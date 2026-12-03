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

    fn push(&mut self, sample: f32, mix: f32) -> f32 {
        let x = if sample.is_finite() { sample } else { 0.0 };
        let n = self.in_count;
        self.hist[(n as usize) % HIST] = x;
        self.dry[(n as usize) % MAX_DELAY] = x;
        self.in_count = n + 1;
        self.feed(n);
        let delay = self.delay as u64;
        if n < delay {
            return 0.0;
        }
        let t = n - delay;
        let dry = self.dry[(t as usize) % MAX_DELAY];
        let wet = self.sample_wet(t + u64::from(library_delay_samples(self.rate)));
        let mix = clamp_mix(mix);
        let y = dry * (1.0 - mix) + wet * mix;
        if y.is_finite() { y } else { 0.0 }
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
            left: Channel::new(rate),
            right: Channel::new(rate),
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

    fn push(&mut self, left: f32, right: f32, mix: f32) -> (f32, f32) {
        (self.left.push(left, mix), self.right.push(right, mix))
    }
}

struct Slot {
    pair: Option<Pair>,
    enabled: bool,
    mix: f32,
}

impl Slot {
    fn new() -> Self {
        Self {
            pair: None,
            enabled: false,
            mix: 1.0,
        }
    }

    fn prepare(&mut self, rate: u32, reset_line: bool) {
        if self.pair.is_none() {
            self.pair = Some(Pair::new(rate));
        }
        if let Some(pair) = self.pair.as_mut() {
            pair.set_rate(rate);
            if reset_line {
                pair.reset_line();
            }
        }
    }

    fn set(&mut self, enabled: bool, mix: f32, rate: u32) {
        let mix = clamp_mix(mix);
        if enabled {
            self.prepare(rate, !self.enabled);
        }
        self.enabled = enabled;
        self.mix = mix;
    }

    fn set_rate(&mut self, rate: u32) {
        if let Some(pair) = self.pair.as_mut() {
            pair.set_rate(rate);
        }
    }

    fn reset_state(&mut self) {
        self.pair = None;
        self.enabled = false;
        self.mix = 1.0;
    }

    fn tick(&mut self, left: f32, right: f32) -> (f32, f32) {
        if !self.enabled {
            return (left, right);
        }
        let Some(pair) = self.pair.as_mut() else {
            return (left, right);
        };
        pair.push(left, right, self.mix)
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

    pub fn prepare(&mut self, slot: usize, reset_line: bool) {
        let rate = self.rate;
        if let Some(slot) = self.slots.get_mut(slot) {
            slot.prepare(rate, reset_line);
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
            slot.set(enabled, mix, rate);
        }
    }

    pub fn adopt(&mut self, bank: &NrBank, rate: u32) {
        self.set_rate(rate);
        let rate = self.rate;
        for (index, slot) in self.slots.iter_mut().enumerate() {
            let (enabled, mix) = bank.load(index);
            if enabled && slot.pair.is_none() {
                slot.enabled = false;
                slot.mix = mix;
                continue;
            }
            slot.set(enabled, mix, rate);
        }
    }

    pub fn reset_slot(&mut self, slot: usize) {
        if let Some(slot) = self.slots.get_mut(slot) {
            slot.reset_state();
        }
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
