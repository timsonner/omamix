//! Per-strip parameters and the realtime smoother.
//!
//! The control thread stores trim, fader, pan, mute, solo, and enable as
//! atomics. [`StripMixer::process`] loads them once per block and smooths per
//! sample. That function does not lock, allocate, or read the command channel.
//!
//! The smoother is a one-pole with a 10 ms time constant:
//!
//! ```text
//! coeff = 1 - exp(-1 / (tau * sample_rate))
//! y += coeff * (target - y)
//! ```
//!
//! `tau` is [`SMOOTH_TAU_SECS`]. The same seconds apply at 44.1 kHz and 48 kHz.
//! A unit step reaches `1 - 1/e` after one time constant. After five time
//! constants the residual is `exp(-5)` (about 0.67% of the step), which is
//! within 1% of the target distance.
//!
//! Gain is trim times fader, in linear amplitude, gated by mute, solo, and
//! enable. Pan is smoothed as a position in `-1..=1`, then the balance law in
//! [`crate::dsp::balance_gains`] is applied: left `min(1, 1 - pan)`, right
//! `min(1, 1 + pan)`. Center is gain 1 on both channels, so a default stereo
//! strip does not change the level. Neither side goes above 1. The law is
//! skipped once the smoothed pan has settled on the same value.
//!
//! Solo matches [`crate::graph::Strip::audible`]. A solo on an enabled strip
//! makes the other strips target silence, and mute still silences a soloed
//! strip. A disabled strip is silent: its gain target is 0, and its solo
//! flag is ignored, so it does not silence the others. Defaults are trim
//! 0 dB, fader 0 dB, pan center, not muted, not soloed, and enabled. Those
//! defaults are not a microphone level.
//!
//! The high-pass and the graphic EQ run on the strip input before that gain,
//! and the master EQ runs on the summed block before this function returns.
//! Coefficients are loaded from [`crate::eq::EqReader`], which owns the
//! consumer index. [`StripMixer::process`] takes `&mut EqReader`. Coefficients
//! are not built here. The compressor runs after that EQ and before the gain,
//! and the master compressor runs after the master EQ. Its detector block is
//! loaded from [`crate::comp::CompReader`], which owns its own consumer index.
//! `process` takes `&mut CompReader`. The master limiter runs after the master
//! compressor. Its block is loaded from [`crate::limit::LimitReader`], which
//! owns its own consumer index. `process` takes `&mut LimitReader`. A bypassed
//! master limiter does not touch the buffers. The limiter from
//! [`crate::limit::open`] is on and delays the block by its lookahead. The
//! master compressor and that limiter run as a chain, in that order, unless
//! a published chain says otherwise. The chain keeps the limiter last. A
//! default bank is an identity bypass aside from that delay, so samples are
//! unchanged, including the sign bit of a zero that this sum does not itself
//! preserve. Gain reduction is one atomic per strip and one for the master.
//!
//! The running sum starts at +0.0, so a -0.0 input sample is written as
//! +0.0. The value matches. The sign bit of a zero does not.
//!
//! Each block publishes that strip's peak and RMS through [`StripMeterBank`].
//! A block whose peak is at or above [`crate::meter::CLIP_THRESHOLD_DBFS`]
//! also bumps that slot's clip count. The sum of squares is `f64`. The
//! callback does not hold or decay those numbers. [`crate::meter::MeterDisplay`]
//! does, on the UI side. The same post-fader frames go into
//! [`crate::scope::ScopeBank`]. A full ring drops the frames that do not fit.
//!
//! For a constant input of amplitude `A` and a settled pan, a gain step from
//! `g0` to `g1` moves each output sample by at most
//! [`one_pole_max_jump`]`(coeff, g0, g1) * A`. That first one-pole step is the
//! click threshold the step test checks. A raw jump of `|g1 - g0| * A` would
//! be the click this ramp removes.

use std::sync::atomic::{AtomicU32, Ordering};

use crate::comp::{CompReader, CompRuntime};
use crate::db::{self, BelowMin};
use crate::dsp::balance_gains;
use crate::duck::{DuckControl, DuckFollow};
use crate::effect::{self, ChainReader, ChainSnap};
use crate::eq::{EqReader, EqRuntime};
use crate::fader;
use crate::graph::{FADE_FRAMES, INPUT_GAIN_MAX_DB, INPUT_GAIN_MIN_DB};
use crate::limit::{LimitReader, LimitRuntime};
use crate::meter::{self, BlockMeter};
use crate::nr::{NrBank, NrRuntime};
use crate::scope::ScopeBank;

/// One-pole time constant. About 10 ms.
pub const SMOOTH_TAU_SECS: f32 = 0.010;

/// Slots in the mix engine. Matches the filter's tap table.
pub const STRIP_SLOT_COUNT: usize = 38;

const FLAG_MUTE: u32 = 1 << 0;
const FLAG_SOLO: u32 = 1 << 1;
const FLAG_ENABLED: u32 = 1 << 2;
const FLAG_MIX_MINUS: u32 = 1 << 3;
const FLAG_LISTEN: u32 = 1 << 4;

/// `1 - exp(-1 / (tau * sample_rate))`.
///
/// A non-positive `tau` or a zero sample rate snaps (`coeff` 1): the next
/// sample is the target. The result is finite and in `0..=1`.
pub fn one_pole_coeff(sample_rate: u32, tau_secs: f32) -> f32 {
    if sample_rate == 0 || !tau_secs.is_finite() || tau_secs <= 0.0 {
        return 1.0;
    }
    let denom = tau_secs * sample_rate as f32;
    if !denom.is_finite() || denom <= 0.0 {
        return 1.0;
    }
    let coeff = 1.0 - (-1.0 / denom).exp();
    clamp_coeff(coeff)
}

/// Largest `|y[n] - y[n-1]|` of a one-pole stepping from `from` toward `to`.
///
/// The first sample takes this whole step. Later samples are smaller.
pub fn one_pole_max_jump(coeff: f32, from: f32, to: f32) -> f32 {
    clamp_coeff(coeff) * (to - from).abs()
}

/// Samples that cover `time_constants` of [`SMOOTH_TAU_SECS`] at `sample_rate`.
///
/// Five constants is the 1% settle point (`exp(-5) < 0.01`). Four is not
/// (`exp(-4) > 0.01`).
pub fn settle_samples(sample_rate: u32, time_constants: f32) -> usize {
    let n = time_constants * SMOOTH_TAU_SECS * sample_rate as f32;
    if n.is_finite() && n > 0.0 {
        n.ceil() as usize
    } else {
        1
    }
}

/// Bound on a balance-law pan step, for a constant input.
///
/// `|d(left)/d(pan)|` and `|d(right)/d(pan)|` are at most 1 (the side that is
/// turning down). The pan one-pole itself moves at most `coeff * |to - from|`
/// on the first sample.
pub fn pan_step_max_jump(coeff: f32, from_pan: f32, to_pan: f32, gain: f32, amplitude: f32) -> f32 {
    one_pole_max_jump(coeff, from_pan, to_pan) * gain.abs() * amplitude.abs()
}

fn clamp_coeff(coeff: f32) -> f32 {
    if coeff.is_finite() {
        coeff.clamp(0.0, 1.0)
    } else {
        1.0
    }
}

fn finite_or(value: f32, fallback: f32) -> f32 {
    if value.is_finite() { value } else { fallback }
}

/// One-pole state. The realtime thread owns this. It is not an atomic.
#[derive(Clone, Copy, Debug)]
struct OnePole {
    y: f32,
    coeff: f32,
}

impl OnePole {
    fn new(initial: f32, coeff: f32) -> Self {
        Self {
            y: finite_or(initial, 0.0),
            coeff: clamp_coeff(coeff),
        }
    }

    fn set_coeff(&mut self, coeff: f32) {
        self.coeff = clamp_coeff(coeff);
    }

    fn reset(&mut self, value: f32) {
        self.y = finite_or(value, 0.0);
    }

    fn next(&mut self, target: f32) -> f32 {
        let target = finite_or(target, 0.0);
        let y = self.y + self.coeff * (target - self.y);
        let y = if y.is_finite() {
            if y.abs() < 1.0e-15 { 0.0 } else { y }
        } else {
            target
        };
        self.y = y;
        y
    }
}

/// What the control thread asks to store. Applied outside `process`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum StripParamUpdate {
    TrimDb(f32),
    FaderDb(f32),
    Pan(f32),
    Mute(bool),
    Solo(bool),
    Enabled(bool),
    MixMinusExclude(bool),
    ListenExclude(bool),
}

pub fn apply_strip_update(strip: &mut crate::graph::Strip, update: StripParamUpdate) -> bool {
    match update {
        StripParamUpdate::TrimDb(db) => {
            let previous = strip.input_gain_db;
            strip.set_input_gain_db(db);
            strip.input_gain_db != previous
        }
        StripParamUpdate::FaderDb(db) => {
            let next = fader::sanitize_fader_db(db);
            if strip.fader_db == next {
                false
            } else {
                strip.fader_db = next;
                true
            }
        }
        StripParamUpdate::Pan(pan) => {
            let next = if pan.is_finite() {
                pan.clamp(-1.0, 1.0)
            } else {
                0.0
            };
            if strip.pan == next {
                false
            } else {
                strip.pan = next;
                true
            }
        }
        StripParamUpdate::Mute(on) => {
            if strip.mute == on {
                false
            } else {
                strip.mute = on;
                true
            }
        }
        StripParamUpdate::Solo(on) => {
            if strip.solo == on {
                false
            } else {
                strip.solo = on;
                true
            }
        }
        StripParamUpdate::Enabled(on) => {
            if strip.enabled == on {
                false
            } else {
                strip.enabled = on;
                true
            }
        }
        StripParamUpdate::MixMinusExclude(on) => {
            if strip.mix_minus_exclude == on {
                false
            } else {
                strip.mix_minus_exclude = on;
                true
            }
        }
        StripParamUpdate::ListenExclude(on) => {
            if strip.listen_exclude == on {
                false
            } else {
                strip.listen_exclude = on;
                true
            }
        }
    }
}

/// One strip. Four atomics: trim dB, fader dB, pan, and the mute/solo/enable bits.
#[derive(Debug)]
struct AtomicStripParams {
    trim_db: AtomicU32,
    fader_db: AtomicU32,
    pan: AtomicU32,
    flags: AtomicU32,
}

impl AtomicStripParams {
    fn neutral() -> Self {
        Self {
            trim_db: AtomicU32::new(0.0f32.to_bits()),
            fader_db: AtomicU32::new(0.0f32.to_bits()),
            pan: AtomicU32::new(0.0f32.to_bits()),
            flags: AtomicU32::new(FLAG_ENABLED),
        }
    }

    fn set_trim_db(&self, db: f32) {
        let db = db::sanitize_db(db, INPUT_GAIN_MIN_DB, INPUT_GAIN_MAX_DB, BelowMin::Clamp);
        self.trim_db.store(db.to_bits(), Ordering::Release);
    }

    fn set_fader_db(&self, db: f32) {
        let db = fader::sanitize_fader_db(db);
        self.fader_db.store(db.to_bits(), Ordering::Release);
    }

    fn set_pan(&self, pan: f32) {
        let pan = if pan.is_finite() {
            pan.clamp(-1.0, 1.0)
        } else {
            0.0
        };
        self.pan.store(pan.to_bits(), Ordering::Release);
    }

    fn set_flag(&self, bit: u32, on: bool) {
        if on {
            self.flags.fetch_or(bit, Ordering::AcqRel);
        } else {
            self.flags.fetch_and(!bit, Ordering::AcqRel);
        }
    }

    fn trim_db(&self) -> f32 {
        f32::from_bits(self.trim_db.load(Ordering::Acquire))
    }

    fn fader_db(&self) -> f32 {
        f32::from_bits(self.fader_db.load(Ordering::Acquire))
    }

    fn pan(&self) -> f32 {
        let pan = f32::from_bits(self.pan.load(Ordering::Acquire));
        if pan.is_finite() {
            pan.clamp(-1.0, 1.0)
        } else {
            0.0
        }
    }

    fn flag(&self, bit: u32) -> bool {
        self.flags.load(Ordering::Acquire) & bit != 0
    }
}

impl Default for AtomicStripParams {
    fn default() -> Self {
        Self::neutral()
    }
}

/// Lock-free strip parameters, indexed by mix slot.
///
/// The control thread calls [`Self::apply`]. The realtime thread only loads.
#[derive(Debug)]
pub struct StripParamBank {
    strips: [AtomicStripParams; STRIP_SLOT_COUNT],
}

impl StripParamBank {
    pub fn new() -> Self {
        Self {
            strips: std::array::from_fn(|_| AtomicStripParams::neutral()),
        }
    }

    /// Store one field. Returns false when `slot` is outside the bank.
    pub fn apply(&self, slot: u16, update: StripParamUpdate) -> bool {
        let Some(strip) = self.strips.get(slot as usize) else {
            return false;
        };
        match update {
            StripParamUpdate::TrimDb(db) => strip.set_trim_db(db),
            StripParamUpdate::FaderDb(db) => strip.set_fader_db(db),
            StripParamUpdate::Pan(pan) => strip.set_pan(pan),
            StripParamUpdate::Mute(on) => strip.set_flag(FLAG_MUTE, on),
            StripParamUpdate::Solo(on) => strip.set_flag(FLAG_SOLO, on),
            StripParamUpdate::Enabled(on) => strip.set_flag(FLAG_ENABLED, on),
            StripParamUpdate::MixMinusExclude(on) => strip.set_flag(FLAG_MIX_MINUS, on),
            StripParamUpdate::ListenExclude(on) => strip.set_flag(FLAG_LISTEN, on),
        }
        true
    }

    /// Neutral defaults: 0 dB, center, audible, enabled.
    pub fn reset_slot(&self, slot: usize) {
        let Some(strip) = self.strips.get(slot) else {
            return;
        };
        strip.set_trim_db(0.0);
        strip.set_fader_db(0.0);
        strip.set_pan(0.0);
        strip.set_flag(FLAG_MUTE, false);
        strip.set_flag(FLAG_SOLO, false);
        strip.set_flag(FLAG_ENABLED, true);
        strip.set_flag(FLAG_MIX_MINUS, false);
        strip.set_flag(FLAG_LISTEN, false);
    }

    pub fn trim_db(&self, slot: usize) -> f32 {
        self.strips
            .get(slot)
            .map(|strip| strip.trim_db())
            .unwrap_or(0.0)
    }

    pub fn fader_db(&self, slot: usize) -> f32 {
        self.strips
            .get(slot)
            .map(|strip| strip.fader_db())
            .unwrap_or(0.0)
    }

    pub fn pan(&self, slot: usize) -> f32 {
        self.strips
            .get(slot)
            .map(|strip| strip.pan())
            .unwrap_or(0.0)
    }

    pub fn mute(&self, slot: usize) -> bool {
        self.strips
            .get(slot)
            .is_some_and(|strip| strip.flag(FLAG_MUTE))
    }

    pub fn solo(&self, slot: usize) -> bool {
        self.strips
            .get(slot)
            .is_some_and(|strip| strip.flag(FLAG_SOLO))
    }

    /// Solo that should silence the other strips.
    ///
    /// A disabled strip is silent, so its solo flag does not count.
    pub fn solo_is_active(&self, slot: usize) -> bool {
        self.enabled(slot) && self.solo(slot)
    }

    pub fn enabled(&self, slot: usize) -> bool {
        self.strips
            .get(slot)
            .is_some_and(|strip| strip.flag(FLAG_ENABLED))
    }

    pub fn mix_minus_exclude(&self, slot: usize) -> bool {
        self.strips
            .get(slot)
            .is_some_and(|strip| strip.flag(FLAG_MIX_MINUS))
    }

    pub fn mix_minus_exclude_mask(&self) -> u64 {
        let mut mask = 0u64;
        for (slot, strip) in self.strips.iter().enumerate() {
            if slot < 64 && strip.flag(FLAG_MIX_MINUS) {
                mask |= 1_u64 << slot;
            }
        }
        mask
    }

    pub fn listen_exclude(&self, slot: usize) -> bool {
        self.strips
            .get(slot)
            .is_some_and(|strip| strip.flag(FLAG_LISTEN))
    }

    pub fn listen_exclude_mask(&self) -> u64 {
        let mut mask = 0u64;
        for (slot, strip) in self.strips.iter().enumerate() {
            if slot < 64 && strip.flag(FLAG_LISTEN) {
                mask |= 1_u64 << slot;
            }
        }
        mask
    }

    /// Linear amplitude the smoother aims at for this block.
    ///
    /// `any_solo` is the caller's scan of the slots included in the block.
    pub fn target_gain(&self, slot: usize, any_solo: bool) -> f32 {
        let Some(strip) = self.strips.get(slot) else {
            return 0.0;
        };
        let audible = strip.flag(FLAG_ENABLED)
            && !strip.flag(FLAG_MUTE)
            && (!any_solo || strip.flag(FLAG_SOLO));
        if !audible {
            return 0.0;
        }
        let gain = db::db_to_linear(strip.trim_db()) * db::db_to_linear(strip.fader_db());
        if gain.is_finite() { gain } else { 0.0 }
    }

    pub fn target_pan(&self, slot: usize) -> f32 {
        self.pan(slot)
    }
}

impl Default for StripParamBank {
    fn default() -> Self {
        Self::new()
    }
}

/// Per-strip block meters. The audio callback writes. The UI reads.
///
/// Slot `n` matches the tap slot in [`StripParamBank`]. A fresh slot is
/// silence (−∞ dB), not 0 dBFS. Each slot also keeps a clip count that
/// [`Self::store`] bumps when the block peak clips.
#[derive(Debug)]
pub struct StripMeterBank {
    slots: [BlockMeter; STRIP_SLOT_COUNT],
    clips: [crate::meter::ClipCounter; STRIP_SLOT_COUNT],
}

impl StripMeterBank {
    pub fn new() -> Self {
        Self {
            slots: std::array::from_fn(|_| BlockMeter::new()),
            clips: std::array::from_fn(|_| crate::meter::ClipCounter::new()),
        }
    }

    pub fn store(&self, slot: usize, peak_db: f32, rms_db: f32) {
        if let Some(meter) = self.slots.get(slot) {
            meter.store(peak_db, rms_db);
        }
        if crate::meter::block_clips(peak_db)
            && let Some(counter) = self.clips.get(slot)
        {
            counter.bump();
        }
    }

    pub fn load(&self, slot: usize) -> (f32, f32) {
        self.slots
            .get(slot)
            .map(BlockMeter::load)
            .unwrap_or((f32::NEG_INFINITY, f32::NEG_INFINITY))
    }

    pub fn clip_count(&self, slot: usize) -> u64 {
        self.clips
            .get(slot)
            .map(crate::meter::ClipCounter::load)
            .unwrap_or(0)
    }

    pub fn reset_slot(&self, slot: usize) {
        if let Some(meter) = self.slots.get(slot) {
            meter.reset();
        }
        if let Some(counter) = self.clips.get(slot) {
            counter.reset();
        }
    }
}

impl Default for StripMeterBank {
    fn default() -> Self {
        Self::new()
    }
}

/// One stereo strip for one block. Empty slices read as silence.
#[derive(Clone, Copy, Debug)]
pub struct StripBlockInput<'a> {
    pub left: &'a [f32],
    pub right: &'a [f32],
}

const MIX_MINUS_CAP: usize = 16_384;

/// Realtime smoother for every slot.
///
/// Only the thread that calls [`Self::process`] may touch this value.
#[derive(Debug)]
pub struct StripMixer {
    gains: [OnePole; STRIP_SLOT_COUNT],
    pans: [OnePole; STRIP_SLOT_COUNT],
    /// Pan the balance law was last evaluated at. NaN means unset.
    pan_key: [f32; STRIP_SLOT_COUNT],
    pan_left: [f32; STRIP_SLOT_COUNT],
    pan_right: [f32; STRIP_SLOT_COUNT],
    /// High-pass and graphic EQ memory. The consumer index lives on `EqReader`.
    eq: EqRuntime,
    /// Compressor envelope. The bank is shared; this is not.
    comp: CompRuntime,
    /// Master limiter delay and gain. The bank is shared; this is not.
    limit: LimitRuntime,
    limit_minus: LimitRuntime,
    limit_listen: LimitRuntime,
    master_linear: f32,
    publish_mix_minus: bool,
    minus_live: bool,
    minus_frames: usize,
    minus_l: Box<[f32]>,
    minus_r: Box<[f32]>,
    listen_split: bool,
    listen_live: bool,
    listen_fade: f32,
    listen_frames: usize,
    listen_l: Box<[f32]>,
    listen_r: Box<[f32]>,
    /// Last chain snapshot. The standard chain is compressor then limiter.
    chain: ChainSnap,
    nr: NrRuntime,
    sample_rate: u32,
    tap_live: [bool; STRIP_SLOT_COUNT],
    tap_last_l: [f32; STRIP_SLOT_COUNT],
    tap_last_r: [f32; STRIP_SLOT_COUNT],
    tap_remain: [u16; STRIP_SLOT_COUNT],
    tap_null: [u64; STRIP_SLOT_COUNT],
    tap_short: [u64; STRIP_SLOT_COUNT],
    tap_nonfinite: [u64; STRIP_SLOT_COUNT],
    tap_hold: [bool; STRIP_SLOT_COUNT],
    tap_spent: [bool; STRIP_SLOT_COUNT],
    duck: DuckFollow,
}

impl StripMixer {
    /// Smoothers start at unity gain and center pan, matching a neutral bank.
    pub fn new(sample_rate: u32) -> Self {
        let coeff = one_pole_coeff(sample_rate, SMOOTH_TAU_SECS);
        Self {
            gains: [OnePole::new(1.0, coeff); STRIP_SLOT_COUNT],
            pans: [OnePole::new(0.0, coeff); STRIP_SLOT_COUNT],
            pan_key: [f32::NAN; STRIP_SLOT_COUNT],
            pan_left: [1.0; STRIP_SLOT_COUNT],
            pan_right: [1.0; STRIP_SLOT_COUNT],
            eq: EqRuntime::new(),
            comp: CompRuntime::new(),
            limit: LimitRuntime::new(),
            limit_minus: LimitRuntime::new(),
            limit_listen: LimitRuntime::new(),
            master_linear: 1.0,
            publish_mix_minus: false,
            minus_live: false,
            minus_frames: 0,
            minus_l: vec![0.0; MIX_MINUS_CAP].into_boxed_slice(),
            minus_r: vec![0.0; MIX_MINUS_CAP].into_boxed_slice(),
            listen_split: false,
            listen_live: false,
            listen_fade: 0.0,
            listen_frames: 0,
            listen_l: vec![0.0; MIX_MINUS_CAP].into_boxed_slice(),
            listen_r: vec![0.0; MIX_MINUS_CAP].into_boxed_slice(),
            chain: ChainSnap::standard(),
            nr: NrRuntime::new(sample_rate),
            sample_rate,
            tap_live: [false; STRIP_SLOT_COUNT],
            tap_last_l: [0.0; STRIP_SLOT_COUNT],
            tap_last_r: [0.0; STRIP_SLOT_COUNT],
            tap_remain: [0; STRIP_SLOT_COUNT],
            tap_null: [0; STRIP_SLOT_COUNT],
            tap_short: [0; STRIP_SLOT_COUNT],
            tap_nonfinite: [0; STRIP_SLOT_COUNT],
            tap_hold: [false; STRIP_SLOT_COUNT],
            tap_spent: [false; STRIP_SLOT_COUNT],
            duck: DuckFollow::new(),
        }
    }

    pub fn observe_tap(
        &mut self,
        slot: usize,
        left: Option<&[f32]>,
        right: Option<&[f32]>,
        short: bool,
    ) {
        if slot >= STRIP_SLOT_COUNT {
            return;
        }
        let left = left.unwrap_or(&[]);
        let right = right.unwrap_or(&[]);
        if !left.is_empty() || !right.is_empty() {
            let mut bad = 0_u64;
            let n = left.len().max(right.len());
            for index in 0..n {
                let sample_l = left.get(index).copied().unwrap_or(0.0);
                let sample_r = right.get(index).copied().unwrap_or(0.0);
                if !sample_l.is_finite() || !sample_r.is_finite() {
                    bad = bad.saturating_add(1);
                }
            }
            self.tap_nonfinite[slot] = self.tap_nonfinite[slot].saturating_add(bad);
            self.tap_last_l[slot] = left
                .iter()
                .rev()
                .copied()
                .find(|sample| sample.is_finite())
                .unwrap_or(0.0);
            self.tap_last_r[slot] = right
                .iter()
                .rev()
                .copied()
                .find(|sample| sample.is_finite())
                .unwrap_or(0.0);
            self.tap_live[slot] = true;
            self.tap_remain[slot] = 0;
            self.tap_hold[slot] = false;
            self.tap_spent[slot] = false;
            if short {
                self.tap_short[slot] = self.tap_short[slot].saturating_add(1);
            }
            return;
        }
        if self.tap_live[slot] {
            self.tap_null[slot] = self.tap_null[slot].saturating_add(1);
            if self.tap_remain[slot] == 0 && !self.tap_spent[slot] {
                self.tap_remain[slot] = u16::try_from(FADE_FRAMES).unwrap_or(u16::MAX);
            }
            self.tap_hold[slot] = self.tap_remain[slot] > 0;
            if short {
                self.tap_short[slot] = self.tap_short[slot].saturating_add(1);
            }
        } else {
            self.tap_hold[slot] = false;
        }
    }

    pub fn tap_null_cycles(&self, slot: usize) -> u64 {
        self.tap_null.get(slot).copied().unwrap_or(0)
    }

    pub fn tap_short_cycles(&self, slot: usize) -> u64 {
        self.tap_short.get(slot).copied().unwrap_or(0)
    }

    pub fn tap_nonfinite(&self, slot: usize) -> u64 {
        self.tap_nonfinite.get(slot).copied().unwrap_or(0)
    }

    fn fade_tap(&mut self, slot: usize) -> (f32, f32) {
        let left = self.tap_remain[slot];
        if FADE_FRAMES == 0 || left == 0 {
            self.tap_remain[slot] = 0;
            self.tap_spent[slot] = true;
            return (0.0, 0.0);
        }
        let gain = f32::from(left) / FADE_FRAMES as f32;
        let next = left.saturating_sub(1);
        self.tap_remain[slot] = next;
        if next == 0 {
            self.tap_spent[slot] = true;
        }
        (self.tap_last_l[slot] * gain, self.tap_last_r[slot] * gain)
    }

    /// Copy a published chain. No allocation.
    ///
    /// The audio callback calls this before [`Self::process`]. A reader with
    /// nothing new leaves the previous snapshot, which starts as the standard
    /// chain.
    pub fn load_chain(&mut self, reader: &mut ChainReader) {
        if let Some(snap) = reader.poll() {
            self.chain = snap;
        }
    }

    pub fn load_duck(&mut self, control: &DuckControl) {
        self.duck.adopt(control.load(), self.sample_rate);
    }

    /// Snap slots `0..slots` to the bank's current targets.
    ///
    /// The audio callback does not call this. A test uses it so a later step
    /// is measured from a settled value. Slot reuse resets through
    /// [`Self::reset_slot`] instead, back to the neutral start.
    pub fn align_to_targets(&mut self, bank: &StripParamBank, slots: usize) {
        let slots = slots.min(STRIP_SLOT_COUNT);
        let any_solo = (0..slots).any(|slot| bank.solo_is_active(slot));
        for slot in 0..slots {
            self.gains[slot].reset(bank.target_gain(slot, any_solo));
            self.pans[slot].reset(bank.target_pan(slot));
            self.pan_key[slot] = f32::NAN;
        }
    }

    /// Neutral gain and center pan. Used when a tap slot is freed.
    pub fn reset_slot(&mut self, slot: usize) -> Option<crate::nr::NrState> {
        if slot >= STRIP_SLOT_COUNT {
            return None;
        }
        self.gains[slot].reset(1.0);
        self.pans[slot].reset(0.0);
        self.pan_key[slot] = f32::NAN;
        self.tap_live[slot] = false;
        self.tap_last_l[slot] = 0.0;
        self.tap_last_r[slot] = 0.0;
        self.tap_remain[slot] = 0;
        self.tap_hold[slot] = false;
        self.tap_spent[slot] = false;
        self.tap_null[slot] = 0;
        self.tap_short[slot] = 0;
        self.tap_nonfinite[slot] = 0;
        self.eq.reset_slot(slot);
        self.comp.reset_slot(slot);
        self.nr.clear_align(slot);
        self.nr.take(slot)
    }

    pub fn set_nr(&mut self, slot: usize, enabled: bool, mix: f32) {
        self.nr.set(slot, enabled, mix);
    }

    pub fn install_nr(
        &mut self,
        slot: usize,
        state: crate::nr::NrState,
    ) -> Option<crate::nr::NrState> {
        self.nr.install(slot, state)
    }

    pub fn take_nr(&mut self, slot: usize) -> Option<crate::nr::NrState> {
        self.nr.take(slot)
    }

    pub fn adopt_nr(&mut self, bank: &NrBank) {
        self.nr.adopt(bank, self.sample_rate);
    }

    pub fn set_publish_mix_minus(&mut self, on: bool) {
        self.publish_mix_minus = on;
    }

    pub fn set_listen_split(&mut self, on: bool) {
        self.listen_split = on;
    }

    pub fn set_master_linear(&mut self, gain: f32) {
        self.master_linear = if gain.is_finite() && gain >= 0.0 {
            gain
        } else {
            0.0
        };
    }

    pub fn scale_mix_minus(&mut self, gain: f32) {
        if !self.publish_mix_minus || self.minus_frames == 0 || gain == 1.0 {
            return;
        }
        let n = self.minus_frames;
        for sample in self.minus_l[..n]
            .iter_mut()
            .chain(self.minus_r[..n].iter_mut())
        {
            *sample *= gain;
        }
    }

    pub fn copy_mix_minus(&self, left: &mut [f32], right: &mut [f32]) {
        let n = self.minus_frames.min(left.len()).min(right.len());
        if self.publish_mix_minus && n > 0 {
            left[..n].copy_from_slice(&self.minus_l[..n]);
            right[..n].copy_from_slice(&self.minus_r[..n]);
        }
        if n < left.len() {
            left[n..].fill(0.0);
        }
        if n < right.len() {
            right[n..].fill(0.0);
        }
    }

    pub fn mix_minus_samples(&self) -> (&[f32], &[f32]) {
        let n = self.minus_frames;
        (&self.minus_l[..n], &self.minus_r[..n])
    }

    pub fn mix_minus_limiter_renders(&self) -> u64 {
        self.limit_minus.renders()
    }

    pub fn listen_samples(&self) -> (&[f32], &[f32]) {
        let n = self.listen_frames;
        (&self.listen_l[..n], &self.listen_r[..n])
    }

    pub fn listen_samples_mut(&mut self) -> (&mut [f32], &mut [f32]) {
        let n = self.listen_frames;
        let (left, right) = (&mut self.listen_l, &mut self.listen_r);
        (&mut left[..n], &mut right[..n])
    }

    pub fn listen_limiter_renders(&self) -> u64 {
        self.limit_listen.renders()
    }

    pub fn smoothed_gain(&self, slot: usize) -> f32 {
        self.gains.get(slot).map(|pole| pole.y).unwrap_or(0.0)
    }

    pub fn smoothed_pan(&self, slot: usize) -> f32 {
        self.pans.get(slot).map(|pole| pole.y).unwrap_or(0.0)
    }

    /// Mix `inputs` into `out_left` and `out_right`, overwriting those buffers.
    ///
    /// `eq` is exclusive for the call. It holds the consumer index, so two
    /// mixers cannot share one reader.
    ///
    /// `inputs.len()` is how many slots participate, including holes (`None`
    /// still smooths). A solo bit counts only while that strip is enabled, so
    /// a disabled strip does not silence the others. Atomics are loaded once
    /// here. The one-pole then runs on every sample. No allocation.
    ///
    /// Each participating slot publishes that block's post-fader peak and RMS
    /// and pushes those frames into `scopes`. An empty block does not publish.
    /// The sum starts at +0.0, so a -0.0 sample is stored as +0.0.
    ///
    /// `comp` is exclusive for the call, the same way `eq` is. After the
    /// strip sum, the master EQ runs, then the master chain. The standard
    /// chain is the master compressor and then the master limiter. The caller
    /// applies the master fader after that. A flat EQ, a bypassed compressor,
    /// and a bypassed limiter do not touch the buffers.
    #[allow(clippy::too_many_arguments)]
    pub fn process(
        &mut self,
        bank: &StripParamBank,
        eq: &mut EqReader,
        comp: &mut CompReader,
        limit: &mut LimitReader,
        meters: &StripMeterBank,
        scopes: &mut ScopeBank,
        inputs: &[Option<StripBlockInput<'_>>],
        out_left: &mut [f32],
        out_right: &mut [f32],
        sample_rate: u32,
    ) {
        let frames = out_left.len().min(out_right.len());
        if frames == 0 {
            self.listen_frames = 0;
            return;
        }
        self.ensure_rate(sample_rate);
        self.nr.begin_block();
        let slots = inputs.len().min(STRIP_SLOT_COUNT);

        let mut any_solo = false;
        for slot in 0..slots {
            if bank.solo_is_active(slot) {
                any_solo = true;
                break;
            }
        }

        let mut gain_target = [0.0f32; STRIP_SLOT_COUNT];
        let mut pan_target = [0.0f32; STRIP_SLOT_COUNT];
        for slot in 0..slots {
            gain_target[slot] = bank.target_gain(slot, any_solo);
            pan_target[slot] = bank.target_pan(slot);
        }

        let mut peak_l = [0.0f32; STRIP_SLOT_COUNT];
        let mut peak_r = [0.0f32; STRIP_SLOT_COUNT];
        let mut sum_l = [0.0f64; STRIP_SLOT_COUNT];
        let mut sum_r = [0.0f64; STRIP_SLOT_COUNT];
        let mut scope_kept = [0usize; STRIP_SLOT_COUNT];
        for (slot, kept) in scope_kept.iter_mut().enumerate().take(slots) {
            *kept = scopes.reserve(slot, frames);
        }
        self.eq.begin(eq, slots, frames, sample_rate);
        self.comp.begin(comp, slots, frames, sample_rate);
        self.limit.begin(limit, frames, sample_rate);
        let publish = self.publish_mix_minus;
        let minus_n = if publish {
            frames.min(self.minus_l.len())
        } else {
            0
        };
        if publish {
            let first = !self.minus_live;
            self.limit_minus
                .follow(self.limit.cue(), first, frames, sample_rate);
            self.minus_live = true;
            self.minus_l[..minus_n].fill(0.0);
            self.minus_r[..minus_n].fill(0.0);
        } else if self.minus_live {
            self.limit_minus.silence_bus();
            self.minus_live = false;
            self.minus_frames = 0;
        }
        let mut minus_keep = [false; STRIP_SLOT_COUNT];
        if minus_n > 0 {
            for slot in 0..slots {
                minus_keep[slot] = gain_target[slot] != 0.0 && !bank.mix_minus_exclude(slot);
            }
        }
        let run_listen = self.listen_split || self.listen_fade > 0.0;
        let listen_n = if run_listen {
            frames.min(self.listen_l.len())
        } else {
            0
        };
        let listen_first = listen_n > 0 && !self.listen_live;
        if listen_n > 0 {
            self.listen_l[..listen_n].fill(0.0);
            self.listen_r[..listen_n].fill(0.0);
        }
        let mut listen_keep = [false; STRIP_SLOT_COUNT];
        if listen_n > 0 {
            for slot in 0..slots {
                listen_keep[slot] = gain_target[slot] != 0.0 && !bank.listen_exclude(slot);
            }
        }

        for frame in 0..frames {
            self.nr.begin_frame();
            let mut left = 0.0f32;
            let mut right = 0.0f32;
            let duck_gain = if self.duck.active() {
                let level = duck_level(inputs, self.duck.sidechain_slot(), frame);
                self.duck.tick(self.nr.align_level(level))
            } else {
                1.0
            };
            for slot in 0..slots {
                let gain = self.gains[slot].next(gain_target[slot]);
                let pan = self.pans[slot].next(pan_target[slot]);
                let (pan_l, pan_r) = self.balance_for(slot, pan);
                let (in_l, in_r) = if self.tap_hold[slot] {
                    self.fade_tap(slot)
                } else {
                    match inputs[slot] {
                        Some(input) => {
                            (sample_at(input.left, frame), sample_at(input.right, frame))
                        }
                        None => (0.0, 0.0),
                    }
                };
                let (in_l, in_r) = self.nr.tick(slot, in_l, in_r);
                let (in_l, in_r) = self.eq.tick(slot, frame, in_l, in_r);
                let (in_l, in_r) = self.comp.tick(slot, in_l, in_r);
                let mut y_l = in_l * gain * pan_l;
                let mut y_r = in_r * gain * pan_r;
                if duck_gain < 1.0 && self.duck.ducks(slot) {
                    y_l *= duck_gain;
                    y_r *= duck_gain;
                }
                left += y_l;
                right += y_r;
                let y_l = finite_or(y_l, 0.0);
                let y_r = finite_or(y_r, 0.0);
                if minus_keep[slot] && frame < minus_n {
                    self.minus_l[frame] += y_l;
                    self.minus_r[frame] += y_r;
                }
                if listen_keep[slot] && frame < listen_n {
                    self.listen_l[frame] += y_l;
                    self.listen_r[frame] += y_r;
                }
                let abs_l = y_l.abs();
                let abs_r = y_r.abs();
                if abs_l > peak_l[slot] {
                    peak_l[slot] = abs_l;
                }
                if abs_r > peak_r[slot] {
                    peak_r[slot] = abs_r;
                }
                sum_l[slot] += f64::from(y_l) * f64::from(y_l);
                sum_r[slot] += f64::from(y_r) * f64::from(y_r);
                if frame < scope_kept[slot] {
                    scopes.write_at(slot, frame, y_l, y_r);
                }
            }
            self.nr.end_frame();
            out_left[frame] = finite_or(left, 0.0);
            out_right[frame] = finite_or(right, 0.0);
        }

        self.comp.publish_strips(comp, slots);

        if listen_first {
            self.eq.arm_listen(true, listen_n, sample_rate);
            self.comp.arm_listen(true, listen_n, sample_rate);
            self.limit_listen.copy_running_from(&self.limit);
        }

        self.eq.apply_master(out_left, out_right);
        Self::apply_master_gain(self.master_linear, out_left, out_right);
        effect::apply_snap(
            self.chain,
            out_left,
            out_right,
            &mut effect::BlockCx {
                comp: &mut self.comp,
                comp_reader: comp,
                limit: &mut self.limit,
                limit_reader: limit,
            },
        );
        if minus_n > 0 {
            for frame in 0..minus_n {
                self.minus_l[frame] = finite_or(self.minus_l[frame], 0.0);
                self.minus_r[frame] = finite_or(self.minus_r[frame], 0.0);
            }
            let gain = self.master_linear;
            Self::apply_master_gain(
                gain,
                &mut self.minus_l[..minus_n],
                &mut self.minus_r[..minus_n],
            );
            self.limit_minus
                .render_bus(&mut self.minus_l[..minus_n], &mut self.minus_r[..minus_n]);
            self.minus_frames = minus_n;
        }
        if listen_n > 0 {
            if !listen_first {
                self.eq.arm_listen(false, listen_n, sample_rate);
                self.comp.arm_listen(false, listen_n, sample_rate);
                self.limit_listen
                    .follow(self.limit.cue(), false, listen_n, sample_rate);
            }
            for frame in 0..listen_n {
                self.listen_l[frame] = finite_or(self.listen_l[frame], 0.0);
                self.listen_r[frame] = finite_or(self.listen_r[frame], 0.0);
            }
            self.eq.apply_listen(
                &mut self.listen_l[..listen_n],
                &mut self.listen_r[..listen_n],
            );
            let gain = self.master_linear;
            let chain = self.chain;
            Self::apply_master_gain(
                gain,
                &mut self.listen_l[..listen_n],
                &mut self.listen_r[..listen_n],
            );
            effect::apply_snap_follow(
                chain,
                &mut self.listen_l[..listen_n],
                &mut self.listen_r[..listen_n],
                &mut self.comp,
                &mut self.limit_listen,
            );
            self.crossfade_listen(listen_n, out_left, out_right);
            self.listen_live = self.listen_split || self.listen_fade > 0.0;
            self.listen_frames = listen_n;
        } else {
            self.listen_live = false;
            self.listen_frames = 0;
        }

        for slot in 0..slots {
            scopes.commit(slot);
            let (peak, rms) = meter::levels_from_power(
                peak_l[slot],
                sum_l[slot],
                peak_r[slot],
                sum_r[slot],
                frames,
            );
            meters.store(slot, peak, rms);
        }
    }

    /// Balance gains for this pan. A settled pan skips the law.
    fn balance_for(&mut self, slot: usize, pan: f32) -> (f32, f32) {
        if self.pan_key[slot].to_bits() == pan.to_bits() {
            return (self.pan_left[slot], self.pan_right[slot]);
        }
        let (left, right) = balance_gains(pan);
        self.pan_key[slot] = pan;
        self.pan_left[slot] = left;
        self.pan_right[slot] = right;
        (left, right)
    }

    fn listen_fade_step(&self) -> f32 {
        let n = SMOOTH_TAU_SECS * self.sample_rate as f32;
        if n.is_finite() && n >= 1.0 {
            1.0 / n
        } else {
            1.0
        }
    }

    fn crossfade_listen(&mut self, frames: usize, out_left: &[f32], out_right: &[f32]) {
        let step = self.listen_fade_step();
        let target = if self.listen_split { 1.0 } else { 0.0 };
        let count = frames.min(out_left.len()).min(out_right.len());
        for frame in 0..count {
            let gain = self.listen_fade;
            let delta = target - gain;
            self.listen_fade = if delta.abs() <= step {
                target
            } else if delta > 0.0 {
                gain + step
            } else {
                (gain - step).max(0.0)
            };
            let left = self.listen_l[frame] * gain + out_left[frame] * (1.0 - gain);
            let right = self.listen_r[frame] * gain + out_right[frame] * (1.0 - gain);
            self.listen_l[frame] = finite_or(left, 0.0);
            self.listen_r[frame] = finite_or(right, 0.0);
        }
    }

    fn apply_master_gain(gain: f32, left: &mut [f32], right: &mut [f32]) {
        if gain == 1.0 {
            return;
        }
        let frames = left.len().min(right.len());
        for index in 0..frames {
            left[index] *= gain;
            right[index] *= gain;
        }
    }

    fn ensure_rate(&mut self, sample_rate: u32) {
        if self.sample_rate == sample_rate {
            return;
        }
        let coeff = one_pole_coeff(sample_rate, SMOOTH_TAU_SECS);
        self.sample_rate = sample_rate;
        self.duck.note_rate(sample_rate);
        self.nr.set_rate(sample_rate);
        for pole in self.gains.iter_mut() {
            pole.set_coeff(coeff);
        }
        for pole in self.pans.iter_mut() {
            pole.set_coeff(coeff);
        }
    }
}

impl Default for StripMixer {
    fn default() -> Self {
        Self::new(48_000)
    }
}

fn sample_at(buf: &[f32], frame: usize) -> f32 {
    if frame < buf.len() {
        finite_or(buf[frame], 0.0)
    } else {
        0.0
    }
}

fn duck_level(inputs: &[Option<StripBlockInput<'_>>], slot: u32, frame: usize) -> f32 {
    if slot == u32::MAX {
        return 0.0;
    }
    let Some(Some(input)) = inputs.get(slot as usize) else {
        return 0.0;
    };
    sample_at(input.left, frame)
        .abs()
        .max(sample_at(input.right, frame).abs())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::comp::{CompReader, CompUpdate, open as open_comp};
    use crate::eq::{EqReader, EqUpdate, open};
    use crate::limit::{LimitReader, LimitUpdate, open as open_limit};

    const JUMP_SLACK: f32 = 1.0e-5;
    const SETTLE_SLACK: f32 = 1.0e-4;

    fn near(actual: f32, expected: f32, tol: f32) {
        assert!(
            (actual - expected).abs() <= tol,
            "{actual} != {expected} (tol {tol})"
        );
    }

    fn hard_left(slots: usize) -> StripParamBank {
        let bank = StripParamBank::new();
        for slot in 0..slots {
            assert!(bank.apply(slot as u16, StripParamUpdate::Pan(-1.0)));
        }
        bank
    }

    fn process_constant(
        mixer: &mut StripMixer,
        bank: &StripParamBank,
        slots: usize,
        sample: f32,
        frames: usize,
        rate: u32,
    ) -> (Vec<f32>, Vec<f32>) {
        let mut limit = LimitReader::bypassed();
        let frames = frames.max(1);
        let input = vec![sample; frames];
        let inputs: Vec<Option<StripBlockInput<'_>>> = (0..slots)
            .map(|_| {
                Some(StripBlockInput {
                    left: &input,
                    right: &input,
                })
            })
            .collect();
        let mut left = vec![0.0; frames];
        let mut right = vec![0.0; frames];
        let meters = StripMeterBank::new();
        let mut scopes = ScopeBank::with_capacity(4);
        let mut eq = EqReader::flat();
        let mut comp = CompReader::bypassed();
        mixer.process(
            bank,
            &mut eq,
            &mut comp,
            &mut limit,
            &meters,
            &mut scopes,
            &inputs,
            &mut left,
            &mut right,
            rate,
        );
        (left, right)
    }

    fn assert_jumps(samples: &[f32], threshold: f32) {
        for pair in samples.windows(2) {
            let jump = (pair[1] - pair[0]).abs();
            assert!(
                jump <= threshold,
                "sample step {jump} exceeds the one-pole threshold {threshold}"
            );
        }
    }

    fn assert_gain_step(rate: u32, update: StripParamUpdate, end_gain: f32) {
        let bank = hard_left(1);
        let mut mixer = StripMixer::new(rate);
        mixer.align_to_targets(&bank, 1);
        let (pre, _) = process_constant(&mut mixer, &bank, 1, 1.0, 1, rate);
        near(pre[0], 1.0, 1.0e-5);

        assert!(bank.apply(0, update));
        let n5 = settle_samples(rate, 5.0);
        let n4 = settle_samples(rate, 4.0);
        assert!(n5 > n4);
        let (block, right) = process_constant(&mut mixer, &bank, 1, 1.0, n5, rate);
        assert!(right.iter().all(|sample| sample.abs() <= 1.0e-5));

        let coeff = one_pole_coeff(rate, SMOOTH_TAU_SECS);
        let raw = (end_gain - 1.0).abs();
        let threshold = one_pole_max_jump(coeff, 1.0, end_gain) + JUMP_SLACK;
        assert!(
            raw > threshold,
            "the unsmoothed step {raw} should exceed the ramp threshold {threshold}"
        );
        let mut series = pre;
        series.extend_from_slice(&block);
        assert_jumps(&series, threshold);

        let span = (end_gain - 1.0).abs();
        let err4 = (block[n4 - 1] - end_gain).abs();
        let err5 = (block[n5 - 1] - end_gain).abs();
        assert!(
            err4 > 0.01 * span,
            "4 time constants should still be outside 1% ({err4} vs {span})"
        );
        assert!(
            err5 <= 0.01 * span + SETTLE_SLACK,
            "5 time constants should be within 1% ({err5} vs {span})"
        );
    }

    #[test]
    fn one_pole_coeff_matches_the_exponential_at_44k_and_48k() {
        for rate in [44_100_u32, 48_000] {
            let expected = 1.0 - (-1.0 / (SMOOTH_TAU_SECS * rate as f32)).exp();
            near(one_pole_coeff(rate, SMOOTH_TAU_SECS), expected, 1.0e-7);
            let five = settle_samples(rate, 5.0);
            let residual = (1.0 - one_pole_coeff(rate, SMOOTH_TAU_SECS)).powi(five as i32);
            assert!(residual < 0.01, "rate {rate} residual {residual}");
            assert!(residual > 0.005, "rate {rate} residual {residual}");
        }
        let c44 = one_pole_coeff(44_100, SMOOTH_TAU_SECS);
        let c48 = one_pole_coeff(48_000, SMOOTH_TAU_SECS);
        assert!(c44 > c48);
        assert_eq!(settle_samples(48_000, 5.0), 2_400);
        assert_eq!(settle_samples(44_100, 5.0), 2_205);
        assert_eq!(one_pole_coeff(0, SMOOTH_TAU_SECS), 1.0);
    }

    #[test]
    fn defaults_are_neutral() {
        let bank = StripParamBank::new();
        assert_eq!(bank.trim_db(0), 0.0);
        assert_eq!(bank.fader_db(0), 0.0);
        assert_eq!(bank.pan(0), 0.0);
        assert!(!bank.mute(0));
        assert!(!bank.solo(0));
        assert!(bank.enabled(0));
        near(bank.target_gain(0, false), 1.0, 1.0e-6);
        assert!(!bank.apply(u16::MAX, StripParamUpdate::Mute(true)));
    }

    #[test]
    fn non_finite_params_stay_finite_in_the_target() {
        let bank = StripParamBank::new();
        bank.apply(0, StripParamUpdate::TrimDb(f32::NAN));
        assert!(bank.trim_db(0).is_infinite() && bank.trim_db(0).is_sign_negative());
        assert_eq!(bank.target_gain(0, false), 0.0);
        bank.apply(0, StripParamUpdate::TrimDb(80.0));
        near(bank.trim_db(0), INPUT_GAIN_MAX_DB, 1.0e-6);
        bank.apply(0, StripParamUpdate::TrimDb(0.0));
        bank.apply(0, StripParamUpdate::FaderDb(f32::NAN));
        assert!(bank.fader_db(0).is_infinite() && bank.fader_db(0).is_sign_negative());
        assert_eq!(bank.target_gain(0, false), 0.0);
        bank.apply(0, StripParamUpdate::FaderDb(f32::INFINITY));
        near(bank.fader_db(0), fader::FADER_MAX_DB, 1.0e-6);
        bank.apply(0, StripParamUpdate::Pan(f32::NAN));
        assert_eq!(bank.pan(0), 0.0);
        bank.apply(0, StripParamUpdate::Pan(4.0));
        assert_eq!(bank.pan(0), 1.0);
        bank.apply(0, StripParamUpdate::Pan(-4.0));
        assert_eq!(bank.pan(0), -1.0);
    }

    #[test]
    fn unity_to_mute_and_gain_steps_stay_under_the_one_pole_jump() {
        for rate in [44_100, 48_000] {
            assert_gain_step(rate, StripParamUpdate::Mute(true), 0.0);
            assert_gain_step(rate, StripParamUpdate::Enabled(false), 0.0);
            assert_gain_step(
                rate,
                StripParamUpdate::FaderDb(fader::FADER_MAX_DB),
                db::db_to_linear(fader::FADER_MAX_DB),
            );
            assert_gain_step(rate, StripParamUpdate::TrimDb(6.0), db::db_to_linear(6.0));
        }
    }

    #[test]
    fn balance_pan_is_unity_at_center_and_never_above_one() {
        for pan in [-1.0, -0.5, 0.0, 0.25, 0.5, 1.0] {
            let (left, right) = balance_gains(pan);
            assert!(left <= 1.0 && right <= 1.0, "pan {pan} exceeded 1");
            assert!(left >= 0.0 && right >= 0.0, "pan {pan} went negative");
        }
        assert_eq!(balance_gains(0.0), (1.0, 1.0));
        assert_eq!(balance_gains(-1.0), (1.0, 0.0));
        assert_eq!(balance_gains(1.0), (0.0, 1.0));
        assert_eq!(balance_gains(0.5), (0.5, 1.0));
        for rate in [44_100, 48_000] {
            for pan in [-1.0, -0.5, 0.0, 0.25, 0.5, 1.0] {
                let bank = StripParamBank::new();
                bank.apply(0, StripParamUpdate::Pan(pan));
                let mut mixer = StripMixer::new(rate);
                mixer.align_to_targets(&bank, 1);
                let (left, right) = process_constant(&mut mixer, &bank, 1, 1.0, 8, rate);
                let (want_l, want_r) = balance_gains(pan);
                for index in 0..left.len() {
                    near(left[index], want_l, 1.0e-6);
                    near(right[index], want_r, 1.0e-6);
                    assert!(left[index] <= 1.0 + 1.0e-6);
                    assert!(right[index] <= 1.0 + 1.0e-6);
                }
            }
        }
    }

    #[test]
    fn default_bank_passes_a_stereo_block_through_unchanged() {
        let mut limit = LimitReader::bypassed();
        let mut eq = EqReader::flat();
        let mut comp = CompReader::bypassed();
        let samples_l = [0.1f32, -0.25, 0.5, 1.0, -1.0, -0.0, 0.70710677, -0.003];
        let samples_r = [-0.1f32, 0.25, -0.5, 0.125, 0.5, -1.0, 0.0, 0.003];
        assert_eq!(samples_l[5].to_bits(), (-0.0f32).to_bits());
        for rate in [44_100, 48_000] {
            let bank = StripParamBank::new();
            let meters = StripMeterBank::new();
            let mut scopes = ScopeBank::with_capacity(8);
            let mut mixer = StripMixer::new(rate);
            let inputs = [Some(StripBlockInput {
                left: &samples_l,
                right: &samples_r,
            })];
            let mut left = [0.0f32; 8];
            let mut right = [0.0f32; 8];
            mixer.process(
                &bank,
                &mut eq,
                &mut comp,
                &mut limit,
                &meters,
                &mut scopes,
                &inputs,
                &mut left,
                &mut right,
                rate,
            );
            assert_eq!(left, samples_l);
            assert_eq!(right, samples_r);
            assert_eq!(left[5].to_bits(), 0.0f32.to_bits());
            mixer.process(
                &bank,
                &mut eq,
                &mut comp,
                &mut limit,
                &meters,
                &mut scopes,
                &inputs,
                &mut left,
                &mut right,
                rate,
            );
            assert_eq!(left, samples_l);
            assert_eq!(right, samples_r);
            assert_eq!(left[5].to_bits(), 0.0f32.to_bits());
        }
    }

    #[test]
    fn pan_step_follows_the_balance_law_and_stays_under_the_bound() {
        for rate in [44_100, 48_000] {
            let bank = StripParamBank::new();
            let mut mixer = StripMixer::new(rate);
            mixer.align_to_targets(&bank, 1);
            let (pre_l, pre_r) = process_constant(&mut mixer, &bank, 1, 1.0, 1, rate);
            near(pre_l[0], 1.0, 1.0e-6);
            near(pre_r[0], 1.0, 1.0e-6);

            bank.apply(0, StripParamUpdate::Pan(1.0));
            let n5 = settle_samples(rate, 5.0);
            let (left, right) = process_constant(&mut mixer, &bank, 1, 1.0, n5, rate);
            let coeff = one_pole_coeff(rate, SMOOTH_TAU_SECS);
            let threshold = pan_step_max_jump(coeff, 0.0, 1.0, 1.0, 1.0) + JUMP_SLACK;
            let mut series_l = pre_l;
            let mut series_r = pre_r;
            series_l.extend_from_slice(&left);
            series_r.extend_from_slice(&right);
            assert_jumps(&series_l, threshold);
            assert_jumps(&series_r, threshold);
            for index in 0..left.len() {
                assert!(left[index] <= 1.0 + 1.0e-6);
                assert!(right[index] <= 1.0 + 1.0e-6);
            }
            near(left[n5 - 1], 0.0, 0.01 + SETTLE_SLACK);
            near(right[n5 - 1], 1.0, 1.0e-6);
        }
    }

    #[test]
    fn solo_mutes_the_other_strip_with_smoothing() {
        for rate in [44_100, 48_000] {
            let bank = hard_left(2);
            let mut mixer = StripMixer::new(rate);
            mixer.align_to_targets(&bank, 2);
            near(mixer.smoothed_gain(0), 1.0, 1.0e-6);
            near(mixer.smoothed_gain(1), 1.0, 1.0e-6);
            let (pre, _) = process_constant(&mut mixer, &bank, 2, 1.0, 1, rate);
            near(pre[0], 2.0, 1.0e-4);

            assert!(bank.apply(0, StripParamUpdate::Solo(true)));
            let n5 = settle_samples(rate, 5.0);
            let n4 = settle_samples(rate, 4.0);
            let (block, _) = process_constant(&mut mixer, &bank, 2, 1.0, n5, rate);
            let coeff = one_pole_coeff(rate, SMOOTH_TAU_SECS);
            let threshold = one_pole_max_jump(coeff, 1.0, 0.0) + JUMP_SLACK;
            let mut series = pre;
            series.extend_from_slice(&block);
            assert_jumps(&series, threshold);

            near(mixer.smoothed_gain(0), 1.0, 1.0e-3);
            assert!(
                (block[n4 - 1] - 1.0).abs() > 0.01,
                "the non-soloed strip should still contribute at 4 time constants"
            );
            assert!(
                mixer.smoothed_gain(1) < 0.01,
                "solo ramp residual {}",
                mixer.smoothed_gain(1)
            );
            near(block[n5 - 1], 1.0, 0.01 + SETTLE_SLACK);

            bank.apply(1, StripParamUpdate::Solo(true));
            mixer.align_to_targets(&bank, 2);
            let (before_mute, _) = process_constant(&mut mixer, &bank, 2, 1.0, 1, rate);
            near(before_mute[0], 2.0, 1.0e-4);
            bank.apply(0, StripParamUpdate::Mute(true));
            let (muted, _) = process_constant(&mut mixer, &bank, 2, 1.0, n5, rate);
            let mut mute_series = before_mute;
            mute_series.extend_from_slice(&muted);
            assert_jumps(&mute_series, threshold);
            assert!(mixer.smoothed_gain(0) < 0.01);
            near(mixer.smoothed_gain(1), 1.0, 1.0e-3);
            near(muted[n5 - 1], 1.0, 0.01 + SETTLE_SLACK);
        }
    }

    #[test]
    fn a_disabled_solo_does_not_silence_the_other_strip() {
        for rate in [44_100, 48_000] {
            let bank = hard_left(2);
            assert!(bank.apply(0, StripParamUpdate::Enabled(false)));
            assert!(bank.apply(0, StripParamUpdate::Solo(true)));
            assert!(bank.solo(0));
            assert!(!bank.solo_is_active(0));
            assert!(!bank.solo_is_active(1));
            let mut mixer = StripMixer::new(rate);
            let n5 = settle_samples(rate, 5.0);
            let (block, _) = process_constant(&mut mixer, &bank, 2, 1.0, n5, rate);
            near(mixer.smoothed_gain(1), 1.0, 1.0e-4);
            assert!(
                mixer.smoothed_gain(0) < 0.01,
                "disabled strip residual {}",
                mixer.smoothed_gain(0)
            );
            near(block[n5 - 1], 1.0, 0.01 + SETTLE_SLACK);
        }
    }

    #[test]
    fn process_allocates_nothing() {
        let mut limit = LimitReader::bypassed();
        let (mut record_tap, mut record_reader) = crate::record::open_tap();
        for rate in [44_100, 48_000] {
            let bank = StripParamBank::new();
            bank.apply(0, StripParamUpdate::Solo(true));
            bank.apply(0, StripParamUpdate::FaderDb(-12.0));
            bank.apply(1, StripParamUpdate::Pan(0.3));
            let (mut eq_writer, mut eq) = open();
            assert!(eq_writer.set_sample_rate(rate));
            let (mut comp_writer, mut comp) = open_comp();
            assert!(eq_writer.apply(
                0,
                EqUpdate::Band {
                    index: 4,
                    gain_db: 12.0,
                },
            ));
            assert!(eq_writer.apply_master(EqUpdate::Band {
                index: 2,
                gain_db: -6.0,
            }));
            assert!(comp_writer.set_sample_rate(rate));
            assert!(comp_writer.apply(0, CompUpdate::Enabled(true)));
            assert!(comp_writer.apply_master(CompUpdate::Enabled(true)));
            let mut mixer = StripMixer::new(rate);
            let frames = 256;
            let input = vec![0.5f32; frames];
            let inputs = [
                Some(StripBlockInput {
                    left: input.as_slice(),
                    right: input.as_slice(),
                }),
                Some(StripBlockInput {
                    left: input.as_slice(),
                    right: input.as_slice(),
                }),
            ];
            let mut left = vec![0.0f32; frames];
            let mut right = vec![0.0f32; frames];
            let mut record_l = vec![0.0f32; frames];
            let mut record_r = vec![0.0f32; frames];
            let meters = StripMeterBank::new();
            let mut scopes = ScopeBank::with_capacity(frames);
            mixer.process(
                &bank,
                &mut eq,
                &mut comp,
                &mut limit,
                &meters,
                &mut scopes,
                &inputs,
                &mut left,
                &mut right,
                rate,
            );

            record_reader
                .armed
                .store(false, std::sync::atomic::Ordering::Release);
            crate::test_alloc::arm();
            record_tap.push(&left, &right);
            let idle_alloc = crate::test_alloc::disarm();
            assert_eq!(idle_alloc, 0, "idle record tap allocated at {rate}");
            assert_eq!(record_reader.consumer.pop(&mut record_l, &mut record_r), 0);

            record_reader
                .armed
                .store(true, std::sync::atomic::Ordering::Release);
            assert!(bank.apply(1, StripParamUpdate::ListenExclude(true)));
            mixer.set_listen_split(true);
            mixer.set_publish_mix_minus(true);
            crate::test_alloc::arm();
            mixer.process(
                &bank,
                &mut eq,
                &mut comp,
                &mut limit,
                &meters,
                &mut scopes,
                &inputs,
                &mut left,
                &mut right,
                rate,
            );
            record_tap.push(&left, &right);
            let reading = meters.load(0);
            let allocations = crate::test_alloc::disarm();
            assert_eq!(
                record_reader.consumer.pop(&mut record_l, &mut record_r),
                frames
            );
            record_reader
                .armed
                .store(false, std::sync::atomic::Ordering::Release);
            let heard = left
                .iter()
                .chain(right.iter())
                .any(|sample| sample.abs() > 1.0e-6);
            std::hint::black_box((&left, &right, &mixer, heard, reading));
            assert!(
                heard,
                "process produced silence at {rate}, so a no-op would pass"
            );
            assert_eq!(
                allocations, 0,
                "settled EQ and compressor process allocated {allocations} times at {rate}"
            );
            assert!(
                comp.gain_reduction_db(0) < 0.0,
                "an active compressor should publish gain reduction"
            );

            assert!(eq_writer.apply(
                0,
                EqUpdate::Band {
                    index: 4,
                    gain_db: -12.0,
                },
            ));
            assert!(comp_writer.apply(0, CompUpdate::ThresholdDb(-40.0)));
            crate::test_alloc::arm();
            mixer.process(
                &bank,
                &mut eq,
                &mut comp,
                &mut limit,
                &meters,
                &mut scopes,
                &inputs,
                &mut left,
                &mut right,
                rate,
            );
            let ramp_alloc = crate::test_alloc::disarm();
            std::hint::black_box((&left, &right));
            assert_eq!(
                ramp_alloc, 0,
                "EQ and compressor ramp process allocated {ramp_alloc} times at {rate}"
            );
            alignment_process_allocates_nothing(rate);
        }
        noise_reduction_suite();
    }

    #[test]
    fn counting_allocator_sees_a_deliberate_allocation() {
        crate::test_alloc::arm();
        let buffer = vec![1u8; 64];
        std::hint::black_box(&buffer);
        let allocations = crate::test_alloc::disarm();
        assert!(allocations > 0, "allocator did not count");
    }

    fn assert_minus_20_sine(peak: f32, rms: f32) {
        near(peak, -20.0, 0.1);
        let analytic = -20.0 - 10.0 * 2.0f32.log10();
        near(rms, analytic, 0.1);
        near(rms, -23.0, 0.1);
    }

    /// 10 cycles of a −20 dBFS sine. 480 frames is 1 kHz at 48 kHz. 441 frames
    /// is 1 kHz at 44.1 kHz.
    fn minus_20_sine(frames: usize) -> Vec<f32> {
        let amp = db::db_to_linear(-20.0);
        (0..frames)
            .map(|index| {
                let phase = 10.0 * index as f32 / frames as f32;
                (phase * std::f32::consts::TAU).sin() * amp
            })
            .collect()
    }

    fn within(actual: f32, expected: f32) -> bool {
        (actual - expected).abs() < 0.2
    }

    fn stereo_sine(rate: u32, freq: f32, amp: f32, seconds: f32) -> (Vec<f32>, Vec<f32>) {
        let frames = (rate as f32 * seconds).round() as usize;
        let mut left = Vec::with_capacity(frames);
        let mut right = Vec::with_capacity(frames);
        let step = freq / rate as f32;
        let mut phase = 0.0f32;
        for _ in 0..frames {
            let sample = (phase * std::f32::consts::TAU).sin() * amp;
            left.push(sample);
            right.push(sample);
            phase += step;
            if phase >= 1.0 {
                phase -= 1.0;
            }
        }
        (left, right)
    }

    fn feed(reader: &mut crate::loudness::LoudnessReader, rate: u32, left: &[f32], right: &[f32]) {
        let mut index = 0;
        while index < left.len() {
            let end = (index + 480).min(left.len());
            reader.push(rate, &left[index..end], &right[index..end]);
            index = end;
        }
    }

    fn exercise_known_sine() {
        let (left, right) = stereo_sine(48_000, 1000.0, 0.1, 4.0);
        let mut reader = crate::loudness::LoudnessReader::new();
        feed(&mut reader, 48_000, &left, &right);
        let reading = reader.reading();
        assert!(
            within(reading.momentary_lufs, -20.0),
            "momentary {}",
            reading.momentary_lufs
        );
        assert!(
            within(reading.short_term_lufs, -20.0),
            "short-term {}",
            reading.short_term_lufs
        );
        assert!(
            within(reading.peak_db, crate::db::linear_to_db(0.1)),
            "peak {}",
            reading.peak_db
        );

        let quiet_amp = 0.1 * 10f32.powf(-6.0 / 20.0);
        let (q_left, q_right) = stereo_sine(48_000, 1000.0, quiet_amp, 4.0);
        let mut quiet = crate::loudness::LoudnessReader::new();
        feed(&mut quiet, 48_000, &q_left, &q_right);
        let quiet = quiet.reading();
        assert!(
            !within(quiet.momentary_lufs, -20.0),
            "quiet momentary {}",
            quiet.momentary_lufs
        );
        assert!(
            within(quiet.momentary_lufs, -26.0),
            "quiet momentary {}",
            quiet.momentary_lufs
        );
        assert!(
            within(quiet.short_term_lufs, -26.0),
            "quiet short-term {}",
            quiet.short_term_lufs
        );
        assert!((quiet.peak_db - crate::db::linear_to_db(quiet_amp)).abs() < 0.05);

        let (m_left, _) = stereo_sine(48_000, 1000.0, 0.1, 4.0);
        let zeros = vec![0.0f32; m_left.len()];
        let mut mono = crate::loudness::LoudnessReader::new();
        feed(&mut mono, 48_000, &m_left, &zeros);
        let mono = mono.reading();
        assert!(
            within(mono.momentary_lufs, -23.0),
            "one channel {}",
            mono.momentary_lufs
        );

        let (early_l, early_r) = stereo_sine(48_000, 1000.0, 0.1, 0.5);
        let mut early = crate::loudness::LoudnessReader::new();
        feed(&mut early, 48_000, &early_l, &early_r);
        let early = early.reading();
        assert!(within(early.momentary_lufs, -20.0));
        assert!(early.short_term_lufs.is_infinite());

        let (other_l, other_r) = stereo_sine(44_100, 1000.0, 0.1, 4.0);
        let mut other = crate::loudness::LoudnessReader::new();
        feed(&mut other, 44_100, &other_l, &other_r);
        let other = other.reading();
        assert!(
            within(other.momentary_lufs, -20.0),
            "44100 momentary {}",
            other.momentary_lufs
        );
        assert!(
            within(other.short_term_lufs, -20.0),
            "44100 short-term {}",
            other.short_term_lufs
        );
        a_rate_change_drops_the_previous_window();
        non_finite_samples_do_not_move_the_reading();
        short_term_window_is_three_seconds();
    }

    fn short_term_window_is_three_seconds() {
        let rate = 48_000u32;
        let (loud_l, loud_r) = stereo_sine(rate, 1000.0, 0.1, 4.0);
        let quiet_amp = 0.1 * 10f32.powf(-6.0 / 20.0);
        let (quiet_l, quiet_r) = stereo_sine(rate, 1000.0, quiet_amp, 4.0);
        let mut reader = crate::loudness::LoudnessReader::new();
        feed(&mut reader, rate, &loud_l, &loud_r);
        let settled = reader.reading();
        assert!(within(settled.short_term_lufs, -20.0));
        let frames_25 = rate as usize * 5 / 2;
        let frames_35 = rate as usize * 7 / 2;
        feed(
            &mut reader,
            rate,
            &quiet_l[..frames_25],
            &quiet_r[..frames_25],
        );
        let mid = reader.reading();
        assert!(
            within(mid.momentary_lufs, -26.0),
            "momentary at 2.5s {}",
            mid.momentary_lufs
        );
        assert!(
            (mid.short_term_lufs - (-26.0)).abs() > 1.0,
            "2.5s short-term still holds the previous level, got {}",
            mid.short_term_lufs
        );
        assert!(
            (mid.short_term_lufs - (-20.0)).abs() > 1.0,
            "2.5s short-term has moved off the old level, got {}",
            mid.short_term_lufs
        );
        let blend = -24.2;
        assert!(
            (mid.short_term_lufs - blend).abs() < 0.8,
            "2.5s short-term blend {blend}, got {}",
            mid.short_term_lufs
        );
        assert!(
            (mid.short_term_lufs - (blend - 1.5)).abs() > 0.8,
            "a 1.5 dB miss of the blend must fail, got {}",
            mid.short_term_lufs
        );
        let rest = frames_35 - frames_25;
        feed(
            &mut reader,
            rate,
            &quiet_l[frames_25..frames_25 + rest],
            &quiet_r[frames_25..frames_25 + rest],
        );
        let late = reader.reading();
        assert!(
            within(late.short_term_lufs, -26.0),
            "3.5s short-term {}",
            late.short_term_lufs
        );
        assert!(
            within(late.momentary_lufs, -26.0),
            "3.5s momentary {}",
            late.momentary_lufs
        );
    }

    fn a_rate_change_drops_the_previous_window() {
        let (left, right) = stereo_sine(48_000, 1000.0, 0.1, 1.0);
        let mut reader = crate::loudness::LoudnessReader::new();
        feed(&mut reader, 48_000, &left, &right);
        assert!(reader.reading().momentary_lufs.is_finite());
        reader.push(44_100, &[0.1], &[0.1]);
        assert!(reader.reading().momentary_lufs.is_infinite());
        assert!(reader.reading().short_term_lufs.is_infinite());
    }

    fn non_finite_samples_do_not_move_the_reading() {
        let mut reader = crate::loudness::LoudnessReader::new();
        let bad = [f32::NAN, f32::INFINITY, f32::NEG_INFINITY];
        reader.push(48_000, &bad, &bad);
        let reading = reader.reading();
        assert!(reading.momentary_lufs.is_infinite());
        assert!(reading.peak_db.is_infinite());
        assert_eq!(crate::loudness::format_lufs(reading.momentary_lufs), "-inf");
        assert_eq!(crate::loudness::format_lufs(0.0), "0.0");
        assert_eq!(crate::loudness::format_lufs(-0.0), "0.0");
        assert_eq!(crate::loudness::format_lufs(-20.04), "-20.0");
    }

    #[test]
    fn minus_20_dbfs_sine_reads_minus_20_peak_and_about_minus_23_rms() {
        let mut limit = LimitReader::bypassed();
        let mut eq = EqReader::flat();
        let mut comp = CompReader::bypassed();
        for (rate, frames) in [(48_000, 480usize), (44_100, 441usize)] {
            let sine = minus_20_sine(frames);
            let bank = StripParamBank::new();
            let meters = StripMeterBank::new();
            let mut scopes = ScopeBank::with_capacity(frames);
            let mut mixer = StripMixer::new(rate);
            let inputs = [Some(StripBlockInput {
                left: sine.as_slice(),
                right: sine.as_slice(),
            })];
            let mut left = vec![0.0f32; frames];
            let mut right = vec![0.0f32; frames];
            mixer.process(
                &bank,
                &mut eq,
                &mut comp,
                &mut limit,
                &meters,
                &mut scopes,
                &inputs,
                &mut left,
                &mut right,
                rate,
            );
            let (peak, rms) = meters.load(0);
            assert_minus_20_sine(peak, rms);
            let (want_peak, want_rms) = meter::block_peak_rms(&sine, &sine);
            assert_eq!(peak.to_bits(), want_peak.to_bits());
            assert_eq!(rms.to_bits(), want_rms.to_bits());
            let (master_peak, master_rms) = meter::block_peak_rms(&left, &right);
            assert_minus_20_sine(master_peak, master_rms);
        }
        exercise_known_sine();
    }

    #[test]
    fn silence_after_a_sine_publishes_silence_while_the_display_holds() {
        let mut limit = LimitReader::bypassed();
        let mut eq = EqReader::flat();
        let mut comp = CompReader::bypassed();
        let frames = 480;
        let sine = minus_20_sine(frames);
        let bank = StripParamBank::new();
        let meters = StripMeterBank::new();
        let mut scopes = ScopeBank::with_capacity(frames);
        let mut mixer = StripMixer::new(48_000);
        let inputs = [Some(StripBlockInput {
            left: sine.as_slice(),
            right: sine.as_slice(),
        })];
        let mut left = vec![0.0f32; frames];
        let mut right = vec![0.0f32; frames];
        mixer.process(
            &bank,
            &mut eq,
            &mut comp,
            &mut limit,
            &meters,
            &mut scopes,
            &inputs,
            &mut left,
            &mut right,
            48_000,
        );
        let (peak, rms) = meters.load(0);
        assert_minus_20_sine(peak, rms);

        let mut display = meter::MeterDisplay::new();
        display.update(peak, rms, 1.0 / 60.0);

        let zeros = vec![0.0f32; frames];
        let silent = [Some(StripBlockInput {
            left: zeros.as_slice(),
            right: zeros.as_slice(),
        })];
        mixer.process(
            &bank,
            &mut eq,
            &mut comp,
            &mut limit,
            &meters,
            &mut scopes,
            &silent,
            &mut left,
            &mut right,
            48_000,
        );
        let (peak, rms) = meters.load(0);
        assert!(peak.is_infinite() && peak.is_sign_negative());
        assert!(rms.is_infinite() && rms.is_sign_negative());
        display.update(peak, rms, 1.0 / 60.0);
        near(display.peak_db(), -20.0, 0.1);
    }

    #[test]
    fn hard_panned_sine_meter_uses_the_louder_channel() {
        let mut limit = LimitReader::bypassed();
        let mut eq = EqReader::flat();
        let mut comp = CompReader::bypassed();
        let frames = 480;
        let sine = minus_20_sine(frames);
        let bank = StripParamBank::new();
        bank.apply(0, StripParamUpdate::Pan(-1.0));
        let meters = StripMeterBank::new();
        let mut scopes = ScopeBank::with_capacity(frames);
        let mut mixer = StripMixer::new(48_000);
        mixer.align_to_targets(&bank, 1);
        let inputs = [Some(StripBlockInput {
            left: sine.as_slice(),
            right: sine.as_slice(),
        })];
        let mut left = vec![0.0f32; frames];
        let mut right = vec![0.0f32; frames];
        mixer.process(
            &bank,
            &mut eq,
            &mut comp,
            &mut limit,
            &meters,
            &mut scopes,
            &inputs,
            &mut left,
            &mut right,
            48_000,
        );
        let (peak, rms) = meters.load(0);
        assert_minus_20_sine(peak, rms);
        assert!(right.iter().all(|sample| sample.abs() < 1.0e-6));
    }

    #[test]
    fn two_strips_keep_their_own_meters_and_the_sum_is_louder() {
        let mut limit = LimitReader::bypassed();
        let mut eq = EqReader::flat();
        let mut comp = CompReader::bypassed();
        let frames = 480;
        let sine = minus_20_sine(frames);
        let bank = StripParamBank::new();
        let meters = StripMeterBank::new();
        let mut scopes = ScopeBank::with_capacity(frames);
        let mut mixer = StripMixer::new(48_000);
        let inputs = [
            Some(StripBlockInput {
                left: sine.as_slice(),
                right: sine.as_slice(),
            }),
            Some(StripBlockInput {
                left: sine.as_slice(),
                right: sine.as_slice(),
            }),
        ];
        let mut left = vec![0.0f32; frames];
        let mut right = vec![0.0f32; frames];
        mixer.process(
            &bank,
            &mut eq,
            &mut comp,
            &mut limit,
            &meters,
            &mut scopes,
            &inputs,
            &mut left,
            &mut right,
            48_000,
        );
        assert_minus_20_sine(meters.load(0).0, meters.load(0).1);
        assert_minus_20_sine(meters.load(1).0, meters.load(1).1);
        let (master_peak, master_rms) = meter::block_peak_rms(&left, &right);
        let sum_db = -20.0 + 20.0 * 2.0f32.log10();
        near(master_peak, sum_db, 0.1);
        near(master_rms, sum_db - 10.0 * 2.0f32.log10(), 0.1);
        near(master_peak, -14.0, 0.1);
    }

    #[test]
    fn a_disabled_strip_meter_is_silence() {
        let mut limit = LimitReader::bypassed();
        let mut eq = EqReader::flat();
        let mut comp = CompReader::bypassed();
        let frames = 480;
        let sine = minus_20_sine(frames);
        let bank = StripParamBank::new();
        bank.apply(0, StripParamUpdate::Enabled(false));
        let meters = StripMeterBank::new();
        let mut scopes = ScopeBank::with_capacity(frames);
        let mut mixer = StripMixer::new(48_000);
        mixer.align_to_targets(&bank, 1);
        let inputs = [Some(StripBlockInput {
            left: sine.as_slice(),
            right: sine.as_slice(),
        })];
        let mut left = vec![0.0f32; frames];
        let mut right = vec![0.0f32; frames];
        mixer.process(
            &bank,
            &mut eq,
            &mut comp,
            &mut limit,
            &meters,
            &mut scopes,
            &inputs,
            &mut left,
            &mut right,
            48_000,
        );
        let (peak, rms) = meters.load(0);
        assert!(peak.is_infinite() && peak.is_sign_negative());
        assert!(rms.is_infinite() && rms.is_sign_negative());
    }

    #[test]
    fn extreme_input_rms_does_not_read_as_silence() {
        let mut limit = LimitReader::bypassed();
        let mut eq = EqReader::flat();
        let mut comp = CompReader::bypassed();
        let hot = [1.0e19f32; 8];
        let bank = StripParamBank::new();
        let meters = StripMeterBank::new();
        let mut scopes = ScopeBank::with_capacity(8);
        let mut mixer = StripMixer::new(48_000);
        let inputs = [Some(StripBlockInput {
            left: hot.as_slice(),
            right: hot.as_slice(),
        })];
        let mut left = [0.0f32; 8];
        let mut right = [0.0f32; 8];
        mixer.process(
            &bank,
            &mut eq,
            &mut comp,
            &mut limit,
            &meters,
            &mut scopes,
            &inputs,
            &mut left,
            &mut right,
            48_000,
        );
        let (peak, rms) = meters.load(0);
        assert_eq!(peak, db::MAX_BOOST_DB);
        assert_eq!(rms, db::MAX_BOOST_DB);
    }

    #[test]
    fn enabled_strip_meter_is_after_the_fader() {
        let mut limit = LimitReader::bypassed();
        let mut eq = EqReader::flat();
        let mut comp = CompReader::bypassed();
        let frames = 480;
        let sine = minus_20_sine(frames);
        let bank = StripParamBank::new();
        assert!(bank.enabled(0));
        assert!(bank.apply(0, StripParamUpdate::FaderDb(-20.0)));
        let meters = StripMeterBank::new();
        let (mut scopes, mut reads, _) = ScopeBank::open(frames);
        let mut mixer = StripMixer::new(48_000);
        mixer.align_to_targets(&bank, 1);
        let inputs = [Some(StripBlockInput {
            left: sine.as_slice(),
            right: sine.as_slice(),
        })];
        let mut left = vec![0.0f32; frames];
        let mut right = vec![0.0f32; frames];
        mixer.process(
            &bank,
            &mut eq,
            &mut comp,
            &mut limit,
            &meters,
            &mut scopes,
            &inputs,
            &mut left,
            &mut right,
            48_000,
        );
        let (peak, rms) = meters.load(0);
        near(peak, -40.0, 0.1);
        near(rms, -40.0 - 10.0 * 2.0f32.log10(), 0.1);
        let gain = db::db_to_linear(-20.0);
        let mut got = vec![0.0f32; 8];
        let mut other = vec![0.0f32; 8];
        assert!(reads.pop(0, &mut got, &mut other) >= 1);
        near(got[0], sine[0] * gain, 1.0e-5);
    }

    fn process_clip_block(
        mixer: &mut StripMixer,
        bank: &StripParamBank,
        meters: &StripMeterBank,
        inputs: &[Option<StripBlockInput<'_>>],
        frames: usize,
    ) {
        let mut limit = LimitReader::bypassed();
        let mut eq = EqReader::flat();
        let mut comp = CompReader::bypassed();
        let mut scopes = ScopeBank::with_capacity(frames);
        let mut left = vec![0.0f32; frames];
        let mut right = vec![0.0f32; frames];
        mixer.process(
            bank,
            &mut eq,
            &mut comp,
            &mut limit,
            meters,
            &mut scopes,
            inputs,
            &mut left,
            &mut right,
            48_000,
        );
    }

    #[test]
    fn a_full_scale_strip_block_bumps_the_clip_count() {
        let frames = 480;
        let hot = vec![1.0f32; frames];
        let quiet = vec![db::db_to_linear(-1.0); frames];
        let bank = StripParamBank::new();
        let meters = StripMeterBank::new();
        let mut mixer = StripMixer::new(48_000);
        mixer.align_to_targets(&bank, 1);
        process_clip_block(
            &mut mixer,
            &bank,
            &meters,
            &[Some(StripBlockInput {
                left: hot.as_slice(),
                right: hot.as_slice(),
            })],
            frames,
        );
        assert_eq!(meters.clip_count(0), 1);
        process_clip_block(
            &mut mixer,
            &bank,
            &meters,
            &[Some(StripBlockInput {
                left: quiet.as_slice(),
                right: quiet.as_slice(),
            })],
            frames,
        );
        assert_eq!(meters.clip_count(0), 1);
        meters.reset_slot(0);
        assert_eq!(meters.clip_count(0), 0);
    }

    #[test]
    fn a_disabled_or_muted_strip_does_not_bump_the_clip_count() {
        let frames = 480;
        let hot = vec![1.0f32; frames];
        let inputs = [Some(StripBlockInput {
            left: hot.as_slice(),
            right: hot.as_slice(),
        })];
        for update in [
            StripParamUpdate::Enabled(false),
            StripParamUpdate::Mute(true),
        ] {
            let bank = StripParamBank::new();
            assert!(bank.apply(0, update));
            let meters = StripMeterBank::new();
            let mut mixer = StripMixer::new(48_000);
            mixer.align_to_targets(&bank, 1);
            process_clip_block(&mut mixer, &bank, &meters, &inputs, frames);
            assert_eq!(meters.clip_count(0), 0);
        }
    }

    #[test]
    fn two_slots_keep_separate_clip_counts() {
        let frames = 480;
        let hot = vec![1.0f32; frames];
        let quiet = minus_20_sine(frames);
        let bank = StripParamBank::new();
        let meters = StripMeterBank::new();
        let mut mixer = StripMixer::new(48_000);
        mixer.align_to_targets(&bank, 2);
        process_clip_block(
            &mut mixer,
            &bank,
            &meters,
            &[
                Some(StripBlockInput {
                    left: hot.as_slice(),
                    right: hot.as_slice(),
                }),
                Some(StripBlockInput {
                    left: quiet.as_slice(),
                    right: quiet.as_slice(),
                }),
            ],
            frames,
        );
        assert_eq!(meters.clip_count(0), 1);
        assert_eq!(meters.clip_count(1), 0);
    }

    #[test]
    fn compressor_runs_before_the_fader_and_publishes_gain_reduction() {
        let mut limit = LimitReader::bypassed();
        let mut eq = EqReader::flat();
        let (mut comp_writer, mut comp) = open_comp();
        assert!(comp_writer.set_sample_rate(48_000));
        assert!(comp_writer.apply(0, CompUpdate::Enabled(true)));
        assert!(comp_writer.apply(0, CompUpdate::AttackMs(0.1)));
        assert!(comp_writer.apply(0, CompUpdate::ThresholdDb(-18.0)));
        assert!(comp_writer.apply(0, CompUpdate::Ratio(4.0)));
        let bank = StripParamBank::new();
        assert!(bank.apply(0, StripParamUpdate::FaderDb(-12.0)));
        let meters = StripMeterBank::new();
        let mut scopes = ScopeBank::with_capacity(8);
        let mut mixer = StripMixer::new(48_000);
        mixer.align_to_targets(&bank, 1);
        let silence = vec![0.0f32; crate::comp::COMP_RAMP_SAMPLES as usize];
        let warm = [Some(StripBlockInput {
            left: silence.as_slice(),
            right: silence.as_slice(),
        })];
        let mut left = vec![0.0f32; crate::comp::COMP_RAMP_SAMPLES as usize];
        let mut right = vec![0.0f32; crate::comp::COMP_RAMP_SAMPLES as usize];
        mixer.process(
            &bank,
            &mut eq,
            &mut comp,
            &mut limit,
            &meters,
            &mut scopes,
            &warm,
            &mut left,
            &mut right,
            48_000,
        );
        let amp = crate::db::db_to_linear(-6.0);
        let frames = 64;
        let input = vec![amp; frames];
        let inputs = [Some(StripBlockInput {
            left: input.as_slice(),
            right: input.as_slice(),
        })];
        let mut left = vec![0.0f32; frames];
        let mut right = vec![0.0f32; frames];
        mixer.process(
            &bank,
            &mut eq,
            &mut comp,
            &mut limit,
            &meters,
            &mut scopes,
            &inputs,
            &mut left,
            &mut right,
            48_000,
        );
        let gr = crate::static_reduction_db(-6.0, -18.0, 4.0, 0.0);
        near(gr, -9.0, 1.0e-3);
        near(comp.gain_reduction_db(0), gr, 0.15);
        let fader = crate::db::db_to_linear(-12.0);
        let want = amp * crate::db::db_to_linear(gr) * fader;
        near(left[frames - 1], want, want.abs() * 0.02);
        near(right[frames - 1], want, want.abs() * 0.02);
        assert_eq!(comp.master_gain_reduction_db(), 0.0);
    }

    /// 75% of the quantum. The quantum is `frames / rate`.
    fn fail_line(rate: u32, frames: usize) -> std::time::Duration {
        std::time::Duration::from_secs_f64(0.75 * frames as f64 / f64::from(rate))
    }

    fn sizing_room(line: std::time::Duration) -> std::time::Duration {
        std::time::Duration::from_secs_f64(line.as_secs_f64() * 0.90)
    }

    fn fill_hot_noise(left: &mut [f32], right: &mut [f32], state: &mut u32) {
        for index in 0..left.len().min(right.len()) {
            *state = state.wrapping_mul(1664525).wrapping_add(1013904223);
            let l = (*state >> 8) as f32 / (1u32 << 24) as f32 * 2.0 - 1.0;
            *state = state.wrapping_mul(1664525).wrapping_add(1013904223);
            let r = (*state >> 8) as f32 / (1u32 << 24) as f32 * 2.0 - 1.0;
            left[index] = l * 2.0;
            right[index] = r * 2.0;
        }
    }

    #[test]
    fn a_slot_past_37_is_rejected() {
        let bank = StripParamBank::new();
        assert!(
            !bank.apply(38, StripParamUpdate::Mute(true)),
            "slot 38 accepted a param write"
        );
        let (mut eq_w, _eq_r) = open();
        assert!(
            !eq_w.apply(38, EqUpdate::HighPassEnabled(true)),
            "slot 38 accepted an EQ write"
        );
        assert!(eq_w.settings(38).is_none(), "slot 38 still has EQ settings");
        let (mut comp_w, _comp_r) = open_comp();
        assert!(
            !comp_w.apply(38, CompUpdate::Enabled(true)),
            "slot 38 accepted a compressor write"
        );
        assert!(
            comp_w.settings(38).is_none(),
            "slot 38 still has compressor settings"
        );
    }

    fn arm_eq_and_comp(eq_w: &mut crate::eq::EqWriter, comp_w: &mut crate::comp::CompWriter) {
        for slot in 0..STRIP_SLOT_COUNT as u16 {
            assert!(eq_w.apply(slot, EqUpdate::HighPassEnabled(true)));
            assert!(eq_w.apply(
                slot,
                EqUpdate::Band {
                    index: 4,
                    gain_db: 6.0,
                },
            ));
            assert!(comp_w.apply(slot, CompUpdate::Enabled(true)));
        }
        assert!(eq_w.apply_master(EqUpdate::HighPassEnabled(true)));
        assert!(eq_w.apply_master(EqUpdate::Band {
            index: 4,
            gain_db: 6.0,
        }));
        assert!(comp_w.apply_master(CompUpdate::Enabled(true)));
    }

    /// One block of the 38-strip EQ and compressor mix.
    ///
    /// `lookahead` `None` leaves the master limiter bypassed. A number turns
    /// the master limiter on at that lookahead.
    fn time_master_mix(rate: u32, frames: usize, lookahead: Option<f32>) -> std::time::Duration {
        let reps = if cfg!(debug_assertions) { 4u32 } else { 100 };
        let (mut eq_w, mut eq_r) = open();
        let (mut comp_w, mut comp_r) = open_comp();
        assert!(eq_w.set_sample_rate(rate));
        assert!(comp_w.set_sample_rate(rate));
        arm_eq_and_comp(&mut eq_w, &mut comp_w);
        let mut owned_reader;
        let limit_r: &mut LimitReader = if let Some(ms) = lookahead {
            let (mut limit_w, reader) = open_limit();
            assert!(limit_w.set_sample_rate(rate));
            let _ = limit_w.set_processing_quantum(frames as u32);
            assert!(limit_w.apply_master(LimitUpdate::Enabled(true)).accepted());
            let applied = limit_w.apply_master(LimitUpdate::LookaheadMs(ms));
            assert!(applied.accepted());
            if ms == 0.0 {
                assert!(!applied.demoted());
            }
            owned_reader = reader;
            &mut owned_reader
        } else {
            owned_reader = LimitReader::bypassed();
            &mut owned_reader
        };
        let mut mixer = Box::new(StripMixer::new(rate));
        let bank = StripParamBank::new();
        let meters = StripMeterBank::new();
        let mut scopes = ScopeBank::with_capacity(4);
        let mut noise = 0x1234_5678u32;
        let mut hot_l = vec![0.0f32; frames];
        let mut hot_r = vec![0.0f32; frames];
        fill_hot_noise(&mut hot_l, &mut hot_r, &mut noise);
        let inputs: Vec<Option<StripBlockInput<'_>>> = (0..STRIP_SLOT_COUNT)
            .map(|_| {
                Some(StripBlockInput {
                    left: hot_l.as_slice(),
                    right: hot_r.as_slice(),
                })
            })
            .collect();
        let mut left = vec![0.0f32; frames];
        let mut right = vec![0.0f32; frames];
        mixer.process(
            &bank,
            &mut eq_r,
            &mut comp_r,
            limit_r,
            &meters,
            &mut scopes,
            &inputs,
            &mut left,
            &mut right,
            rate,
        );
        let start = std::time::Instant::now();
        for _ in 0..reps {
            mixer.process(
                &bank,
                &mut eq_r,
                &mut comp_r,
                limit_r,
                &meters,
                &mut scopes,
                &inputs,
                &mut left,
                &mut right,
                rate,
            );
        }
        std::hint::black_box((&left, &right));
        start.elapsed() / reps
    }

    #[test]
    fn master_limiter_on_the_38_strip_eq_and_comp_mix_is_measured() {
        let tries = if cfg!(debug_assertions) { 1 } else { 3 };
        for rate in [48_000u32, 96_000] {
            for frames in [64usize, 256, 1024] {
                let line = fail_line(rate, frames);
                let room = sizing_room(line);
                let mut bare_tries = Vec::new();
                for _ in 0..tries {
                    bare_tries.push(time_master_mix(rate, frames, None));
                }
                let bare = bare_tries.iter().copied().max().unwrap_or_default();
                let bare_misses = !cfg!(debug_assertions) && bare > room;
                crate::measured(&format!(
                    "MEASURED 38-strip EQ and comp mix, master limiter off: slowest {bare:?} of {bare_tries:?}, fail line {line:?}, 90% room {room:?}, {rate} Hz, {frames} frames"
                ));
                if bare_misses {
                    crate::measured(&format!(
                        "UNVERIFIED main mix without the limiter misses the 90% room at {rate} Hz and {frames} frames: {bare:?} > {room:?}"
                    ));
                }
                for ms in [0.0f32, 5.0, 20.0] {
                    let mut samples = Vec::new();
                    for _ in 0..tries {
                        samples.push(time_master_mix(rate, frames, Some(ms)));
                    }
                    let slowest = samples.iter().copied().max().unwrap_or_default();
                    crate::measured(&format!(
                        "MEASURED master limiter on the 38-strip EQ and comp mix: slowest {slowest:?} of {samples:?}, lookahead {ms} ms, fail line {line:?}, 90% room {room:?}, {rate} Hz, {frames} frames"
                    ));
                    if !cfg!(debug_assertions) && !bare_misses {
                        assert!(
                            slowest <= room,
                            "master limiter at {ms} ms, {rate} Hz, {frames} frames, slowest {slowest:?} passed the 90% room {room:?}"
                        );
                    }
                }
            }
        }
    }

    /// One averaged block of the 38-strip EQ and compressor mix.
    fn time_eq_comp_mix(rate: u32, frames: usize) -> std::time::Duration {
        let reps = if cfg!(debug_assertions) { 4u32 } else { 100 };
        let (mut eq_w, mut eq_r) = open();
        let (mut comp_w, mut comp_r) = open_comp();
        let mut limit_r = LimitReader::bypassed();
        assert!(eq_w.set_sample_rate(rate));
        assert!(comp_w.set_sample_rate(rate));
        arm_eq_and_comp(&mut eq_w, &mut comp_w);
        let mut mixer = Box::new(StripMixer::new(rate));
        let bank = StripParamBank::new();
        let meters = StripMeterBank::new();
        let mut scopes = ScopeBank::with_capacity(4);
        let mut noise = 0x1234_5678u32;
        let mut hot_l = vec![0.0f32; frames];
        let mut hot_r = vec![0.0f32; frames];
        fill_hot_noise(&mut hot_l, &mut hot_r, &mut noise);
        let inputs: Vec<Option<StripBlockInput<'_>>> = (0..STRIP_SLOT_COUNT)
            .map(|_| {
                Some(StripBlockInput {
                    left: hot_l.as_slice(),
                    right: hot_r.as_slice(),
                })
            })
            .collect();
        let mut left = vec![0.0f32; frames];
        let mut right = vec![0.0f32; frames];
        mixer.process(
            &bank,
            &mut eq_r,
            &mut comp_r,
            &mut limit_r,
            &meters,
            &mut scopes,
            &inputs,
            &mut left,
            &mut right,
            rate,
        );
        let start = std::time::Instant::now();
        for _ in 0..reps {
            mixer.process(
                &bank,
                &mut eq_r,
                &mut comp_r,
                &mut limit_r,
                &meters,
                &mut scopes,
                &inputs,
                &mut left,
                &mut right,
                rate,
            );
        }
        std::hint::black_box((&left, &right));
        start.elapsed() / reps
    }

    #[test]
    fn the_38_strip_eq_and_comp_mix_is_measured() {
        let tries = if cfg!(debug_assertions) { 1 } else { 3 };
        let mut misses = Vec::new();
        for rate in [48_000u32, 96_000] {
            for frames in [64usize, 256, 1024] {
                let line = fail_line(rate, frames);
                let room = sizing_room(line);
                let mut samples = Vec::new();
                for _ in 0..tries {
                    samples.push(time_eq_comp_mix(rate, frames));
                }
                let slowest = samples.iter().copied().max().unwrap_or_default();
                eprintln!(
                    "MEASURED 38-strip EQ and comp mix: slowest {slowest:?} of {samples:?}, fail line {line:?}, 90% room {room:?}, {rate} Hz, {frames} frames"
                );
                if !cfg!(debug_assertions) && slowest > room {
                    misses.push(format!(
                        "{rate} Hz, {frames} frames, slowest {slowest:?} is over the 90% room {room:?}"
                    ));
                }
            }
        }
        assert!(
            misses.is_empty(),
            "38-strip EQ and comp mix missed the 90% room: {misses:?}"
        );
    }

    fn stage_block_us(eq_on: bool, comp_on: bool, blocks: usize) -> Vec<f64> {
        let rate = 96_000u32;
        let frames = 64usize;
        let (mut eq_w, mut eq_r) = open();
        let (mut comp_w, mut comp_r) = open_comp();
        let mut limit_r = LimitReader::bypassed();
        assert!(eq_w.set_sample_rate(rate));
        assert!(comp_w.set_sample_rate(rate));
        if eq_on {
            for slot in 0..STRIP_SLOT_COUNT as u16 {
                assert!(eq_w.apply(slot, EqUpdate::HighPassEnabled(true)));
                assert!(eq_w.apply(
                    slot,
                    EqUpdate::Band {
                        index: 4,
                        gain_db: 6.0,
                    },
                ));
            }
            assert!(eq_w.apply_master(EqUpdate::HighPassEnabled(true)));
            assert!(eq_w.apply_master(EqUpdate::Band {
                index: 4,
                gain_db: 6.0,
            }));
        }
        if comp_on {
            for slot in 0..STRIP_SLOT_COUNT as u16 {
                assert!(comp_w.apply(slot, CompUpdate::Enabled(true)));
            }
            assert!(comp_w.apply_master(CompUpdate::Enabled(true)));
        }
        let mut mixer = StripMixer::new(rate);
        let bank = StripParamBank::new();
        let meters = StripMeterBank::new();
        let mut scopes = ScopeBank::with_capacity(4);
        let mut noise = 0x1234_5678u32;
        let mut hot_l = vec![0.0f32; frames];
        let mut hot_r = vec![0.0f32; frames];
        fill_hot_noise(&mut hot_l, &mut hot_r, &mut noise);
        let inputs: Vec<Option<StripBlockInput<'_>>> = (0..STRIP_SLOT_COUNT)
            .map(|_| {
                Some(StripBlockInput {
                    left: hot_l.as_slice(),
                    right: hot_r.as_slice(),
                })
            })
            .collect();
        let mut left = vec![0.0f32; frames];
        let mut right = vec![0.0f32; frames];
        for _ in 0..8 {
            mixer.process(
                &bank,
                &mut eq_r,
                &mut comp_r,
                &mut limit_r,
                &meters,
                &mut scopes,
                &inputs,
                &mut left,
                &mut right,
                rate,
            );
        }
        let mut samples = Vec::with_capacity(blocks);
        for _ in 0..blocks {
            let start = std::time::Instant::now();
            mixer.process(
                &bank,
                &mut eq_r,
                &mut comp_r,
                &mut limit_r,
                &meters,
                &mut scopes,
                &inputs,
                &mut left,
                &mut right,
                rate,
            );
            samples.push(start.elapsed().as_secs_f64() * 1.0e6);
        }
        std::hint::black_box((&left, &right));
        samples
    }

    fn print_stage(name: &str, mut samples: Vec<f64>) {
        samples.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let min = samples[0];
        let med = samples[samples.len() / 2];
        let max = samples[samples.len() - 1];
        eprintln!(
            "STAGE 96k/64 {name} blocks={} min_us={min:.3} med_us={med:.3} max_us={max:.3}",
            samples.len()
        );
    }

    #[test]
    fn mix_stages_at_96k_64_are_measured() {
        let blocks = if cfg!(debug_assertions) { 4 } else { 80 };
        print_stage("full", stage_block_us(true, true, blocks));
        print_stage("eq_only", stage_block_us(true, false, blocks));
        print_stage("comp_only", stage_block_us(false, true, blocks));
        print_stage("bypass", stage_block_us(false, false, blocks));
    }

    fn capture_settled(rate: u32, frames: usize) -> (Vec<f32>, Vec<f32>, Vec<f32>) {
        let warmup = 4096usize.div_ceil(frames).max(8);
        let blocks = warmup + 32;
        let len = blocks * frames;
        let waves: Vec<Vec<f32>> = (0..STRIP_SLOT_COUNT)
            .map(|slot| crate::scene_check::strip_wave(slot, len, rate))
            .collect();
        let (mut eq_w, mut eq_r) = open();
        let (mut comp_w, mut comp_r) = open_comp();
        let mut limit_r = LimitReader::bypassed();
        assert!(eq_w.set_sample_rate(rate));
        assert!(comp_w.set_sample_rate(rate));
        arm_eq_and_comp(&mut eq_w, &mut comp_w);
        let mut mixer = StripMixer::new(rate);
        let bank = StripParamBank::new();
        let meters = StripMeterBank::new();
        let mut scopes = ScopeBank::with_capacity(frames);
        let mut left_out = Vec::with_capacity(len);
        let mut right_out = Vec::with_capacity(len);
        let mut gr = Vec::with_capacity(blocks);
        let mut cursor = 0usize;
        let mut left = vec![0.0f32; frames];
        let mut right = vec![0.0f32; frames];
        for _ in 0..blocks {
            let inputs: Vec<Option<StripBlockInput<'_>>> = waves
                .iter()
                .map(|wave| {
                    Some(StripBlockInput {
                        left: &wave[cursor..cursor + frames],
                        right: &wave[cursor..cursor + frames],
                    })
                })
                .collect();
            mixer.process(
                &bank,
                &mut eq_r,
                &mut comp_r,
                &mut limit_r,
                &meters,
                &mut scopes,
                &inputs,
                &mut left,
                &mut right,
                rate,
            );
            left_out.extend_from_slice(&left);
            right_out.extend_from_slice(&right);
            gr.push(comp_r.master_gain_reduction_db());
            cursor += frames;
        }
        (left_out, right_out, gr)
    }

    fn capture_transition() -> (Vec<f32>, Vec<f32>, Vec<f32>) {
        let rate = 48_000u32;
        let frames = 96usize;
        let lead = 2usize;
        let after = 4usize;
        let blocks = lead + after + 2 + after + after + 2;
        let len = blocks * frames;
        let waves: Vec<Vec<f32>> = (0..STRIP_SLOT_COUNT)
            .map(|slot| crate::scene_check::strip_wave(slot, len, rate))
            .collect();
        let (mut eq_w, mut eq_r) = open();
        let (mut comp_w, mut comp_r) = open_comp();
        let mut limit_r = LimitReader::bypassed();
        assert!(eq_w.set_sample_rate(rate));
        assert!(comp_w.set_sample_rate(rate));
        let mut mixer = StripMixer::new(rate);
        let bank = StripParamBank::new();
        let meters = StripMeterBank::new();
        let mut scopes = ScopeBank::with_capacity(frames);
        let mut left_out = Vec::with_capacity(len);
        let mut right_out = Vec::with_capacity(len);
        let mut gr = Vec::with_capacity(blocks);
        let mut cursor = 0usize;
        let mut left = vec![0.0f32; frames];
        let mut right = vec![0.0f32; frames];
        let mut run = |mixer: &mut StripMixer,
                       eq_w: &mut crate::eq::EqWriter,
                       comp_w: &mut crate::comp::CompWriter,
                       eq_hot: bool,
                       comp_on: bool,
                       count: usize| {
            for slot in 0..STRIP_SLOT_COUNT as u16 {
                assert!(eq_w.apply(slot, EqUpdate::HighPassEnabled(eq_hot)));
                assert!(eq_w.apply(
                    slot,
                    EqUpdate::Band {
                        index: 4,
                        gain_db: if eq_hot { 6.0 } else { 0.0 },
                    },
                ));
                assert!(comp_w.apply(slot, CompUpdate::Enabled(comp_on)));
            }
            assert!(eq_w.apply_master(EqUpdate::HighPassEnabled(eq_hot)));
            assert!(eq_w.apply_master(EqUpdate::Band {
                index: 4,
                gain_db: if eq_hot { 6.0 } else { 0.0 },
            }));
            assert!(comp_w.apply_master(CompUpdate::Enabled(comp_on)));
            for _ in 0..count {
                let inputs: Vec<Option<StripBlockInput<'_>>> = waves
                    .iter()
                    .map(|wave| {
                        Some(StripBlockInput {
                            left: &wave[cursor..cursor + frames],
                            right: &wave[cursor..cursor + frames],
                        })
                    })
                    .collect();
                mixer.process(
                    &bank,
                    &mut eq_r,
                    &mut comp_r,
                    &mut limit_r,
                    &meters,
                    &mut scopes,
                    &inputs,
                    &mut left,
                    &mut right,
                    rate,
                );
                left_out.extend_from_slice(&left);
                right_out.extend_from_slice(&right);
                gr.push(comp_r.master_gain_reduction_db());
                cursor += frames;
            }
        };
        run(&mut mixer, &mut eq_w, &mut comp_w, false, false, lead);
        run(&mut mixer, &mut eq_w, &mut comp_w, true, false, after);
        for slot in 0..STRIP_SLOT_COUNT {
            mixer.eq.reset_slot(slot);
        }
        run(&mut mixer, &mut eq_w, &mut comp_w, false, false, 2);
        run(&mut mixer, &mut eq_w, &mut comp_w, true, false, after);
        run(&mut mixer, &mut eq_w, &mut comp_w, false, false, after);
        run(&mut mixer, &mut eq_w, &mut comp_w, false, true, 1);
        run(&mut mixer, &mut eq_w, &mut comp_w, false, false, 1);
        (left_out, right_out, gr)
    }

    #[test]
    fn eq_transition_stays_near_the_reference_mix() {
        let (left, right, gr) = capture_transition();
        let reference = crate::scene_check::render_transition();
        crate::scene_check::assert_near(
            "eq transition",
            (&left, &right, &gr),
            &reference,
            (0, 96, 48_000.0),
            6.0e-7,
            2.0e-6,
        );
    }

    #[test]
    fn settled_38_strip_mix_stays_near_the_reference_mix() {
        for (rate, frames) in [
            (48_000u32, 64usize),
            (48_000, 256),
            (48_000, 1024),
            (96_000, 64),
            (96_000, 256),
            (96_000, 1024),
        ] {
            let (left, right, gr) = capture_settled(rate, frames);
            let reference = crate::scene_check::render_settled(rate, frames);
            let warmup = 4096usize.div_ceil(frames).max(8);
            crate::scene_check::assert_near(
                &format!("settled {rate} Hz {frames} frames"),
                (&left, &right, &gr),
                &reference,
                (warmup * frames, frames, f64::from(rate)),
                5.0e-6,
                1.0e-4,
            );
        }
    }

    #[test]
    fn a_null_tap_fades_and_counts_one_cycle() {
        let frames = 128usize;
        let tone = vec![0.5_f32; frames];
        let mut mixer = StripMixer::new(48_000);
        mixer.observe_tap(0, Some(tone.as_slice()), Some(tone.as_slice()), false);
        mixer.observe_tap(0, None, None, false);
        assert_eq!(mixer.tap_null_cycles(0), 1);
        let bank = StripParamBank::new();
        let meters = StripMeterBank::new();
        let mut scopes = ScopeBank::with_capacity(4);
        let mut eq = EqReader::flat();
        let mut comp = CompReader::bypassed();
        let mut limit = LimitReader::bypassed();
        mixer.align_to_targets(&bank, 1);
        let mut left = vec![0.0; frames];
        let mut right = vec![0.0; frames];
        let empty: [Option<StripBlockInput<'_>>; 1] = [None];
        let mut render = |mixer: &mut StripMixer, left: &mut [f32], right: &mut [f32]| {
            mixer.process(
                &bank,
                &mut eq,
                &mut comp,
                &mut limit,
                &meters,
                &mut scopes,
                &empty,
                left,
                right,
                48_000,
            );
        };
        render(&mut mixer, &mut left, &mut right);
        let fade = crate::graph::FADE_FRAMES;
        let slope = 0.5 / fade as f32;
        assert!((left[0] - 0.5).abs() < 1.0e-3, "start {}", left[0]);
        assert!((right[0] - 0.5).abs() < 1.0e-3, "right start {}", right[0]);
        for pair in left[..fade].windows(2) {
            let step = pair[0] - pair[1];
            assert!(
                (step - slope).abs() < 1.0e-3,
                "fade step {step} slope {slope}"
            );
        }
        assert!(
            left[fade..].iter().all(|sample| sample.abs() < 1.0e-4),
            "tail {}",
            left[fade]
        );
        assert!(right[fade..].iter().all(|sample| sample.abs() < 1.0e-4));
        mixer.observe_tap(0, None, None, false);
        assert_eq!(mixer.tap_null_cycles(0), 2);
        left.fill(1.0);
        right.fill(1.0);
        render(&mut mixer, &mut left, &mut right);
        assert!(
            left.iter()
                .chain(right.iter())
                .all(|sample| sample.abs() < 1.0e-4),
            "second null restarted at {}",
            left[0]
        );
        mixer.observe_tap(0, Some(tone.as_slice()), Some(tone.as_slice()), false);
        mixer.observe_tap(0, None, None, false);
        assert_eq!(mixer.tap_null_cycles(0), 3);
        render(&mut mixer, &mut left, &mut right);
        assert!((left[0] - 0.5).abs() < 1.0e-3, "rearm {}", left[0]);
        assert!(left[fade..].iter().all(|sample| sample.abs() < 1.0e-4));
    }

    fn noise_reduction_suite() {
        use crate::nr::{
            NR_FRAME, NrBank, NrRuntime, NrState, clamp_mix, delay_samples, fade_samples,
            scene_delay_samples, warm_model,
        };
        use crate::scope::ScopeBank;
        fn lcg(state: &mut u32) -> f32 {
            *state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let unit = (*state >> 8) as f32 / (1u32 << 24) as f32;
            unit * 2.0 - 1.0
        }
        fn rms(samples: &[f32]) -> f32 {
            if samples.is_empty() {
                return 0.0;
            }
            let sum: f64 = samples
                .iter()
                .map(|sample| f64::from(*sample).powi(2))
                .sum();
            (sum / samples.len() as f64).sqrt() as f32
        }
        fn best_lag(reference: &[f32], delayed: &[f32], max_lag: usize) -> usize {
            let mut best = 0usize;
            let mut best_score = f64::MIN;
            for lag in 0..=max_lag {
                if lag >= delayed.len() {
                    break;
                }
                let n = reference.len().min(delayed.len() - lag);
                if n < 64 {
                    continue;
                }
                let mut score = 0.0f64;
                for index in 0..n {
                    score += f64::from(reference[index]) * f64::from(delayed[index + lag]);
                }
                if score > best_score {
                    best_score = score;
                    best = lag;
                }
            }
            best
        }
        fn render(enabled: bool, mix: f32, input: &[f32], rate: u32) -> Vec<f32> {
            let mut runtime = NrRuntime::new(rate);
            runtime.set(0, enabled, mix);
            let mut out = Vec::with_capacity(input.len());
            for sample in input {
                let (left, right) = runtime.tick(0, *sample, *sample);
                assert_eq!(left.to_bits(), right.to_bits());
                out.push(left);
            }
            out
        }
        assert_eq!(clamp_mix(1.0), 1.0);
        assert_eq!(clamp_mix(-0.2), 0.0);
        assert_eq!(clamp_mix(1.4), 1.0);
        assert_eq!(clamp_mix(f32::NAN), 1.0);
        assert_eq!(clamp_mix(f32::INFINITY), 1.0);
        assert_eq!(delay_samples(48_000), 960);
        assert_eq!(delay_samples(44_100), 882);
        assert_eq!(delay_samples(96_000), 1_920);
        assert_eq!(delay_samples(0), 960);
        let bank = NrBank::new();
        assert_eq!(bank.delay_samples(48_000), 0);
        assert!(bank.store(0, true, 0.25));
        assert_eq!(bank.load(0), (true, 0.25));
        assert_eq!(bank.delay_samples(48_000), 960);
        assert!(!bank.store(0, true, 0.25));
        bank.reset_slot(0);
        assert_eq!(bank.load(0), (false, 1.0));
        assert_eq!(scene_delay_samples(std::iter::once(false), 48_000), 0);
        assert_eq!(
            scene_delay_samples([false, true].into_iter(), 96_000),
            delay_samples(96_000)
        );
        let mut runtime = NrRuntime::new(48_000);
        let mut state = 0x1234_5678u32;
        for _ in 0..512 {
            let sample = lcg(&mut state);
            let (left, right) = runtime.tick(0, sample, -sample);
            assert_eq!(left.to_bits(), sample.to_bits());
            assert_eq!(right.to_bits(), (-sample).to_bits());
        }
        runtime.set(0, false, 0.0);
        let sample = 0.25f32;
        let (left, _) = runtime.tick(0, sample, sample);
        assert_eq!(left.to_bits(), sample.to_bits());
        let rate = 48_000u32;
        let delay = delay_samples(rate) as usize;
        let fade = fade_samples(rate) as usize;
        let mut input = vec![0.0f32; delay + fade + 64];
        for (index, sample) in input.iter_mut().enumerate() {
            *sample = ((index * 17) % 23) as f32 / 23.0 - 0.4;
        }
        let out = render(true, 0.0, &input, rate);
        for index in 0..delay {
            assert_eq!(out[index].to_bits(), input[index].to_bits());
        }
        let settle = delay + fade + 2;
        for index in settle..input.len() {
            assert_eq!(out[index].to_bits(), input[index - delay].to_bits());
        }
        let frames = delay + rate as usize;
        let mut noise_state = 0x1234_5678u32;
        let noise: Vec<f32> = (0..frames).map(|_| lcg(&mut noise_state) * 0.08).collect();
        let wet = render(true, 1.0, &noise, rate);
        let in_rms = rms(&noise[..noise.len() - delay]);
        let out_rms = rms(&wet[delay..]);
        assert!(in_rms > 0.02, "noise rms {in_rms}");
        assert!(
            out_rms < in_rms * 0.85,
            "denoised rms {out_rms} vs noise {in_rms}"
        );
        let lag = best_lag(&noise[..noise.len() - 2_000], &wet, delay + NR_FRAME);
        assert_eq!(lag, delay, "denoised lag {lag}");
        let mut runtime = NrRuntime::new(rate);
        runtime.set(0, true, 1.0);
        for sample in &noise {
            runtime.tick(0, *sample, *sample);
        }
        assert_eq!(runtime.misses(0), 0, "wet underrun");
        let off = render(false, 1.0, &noise, rate);
        assert!(
            off.iter()
                .zip(&noise)
                .all(|(a, b)| a.to_bits() == b.to_bits())
        );
        for rate in [44_100u32, 96_000] {
            let delay = delay_samples(rate) as usize;
            let frames = delay + 4_096;
            let mut state = 99u32;
            let input: Vec<f32> = (0..frames).map(|_| lcg(&mut state) * 0.08).collect();
            let out = render(true, 1.0, &input, rate);
            assert!(out.iter().all(|sample| sample.is_finite()));
            for index in 0..delay {
                assert_eq!(
                    out[index].to_bits(),
                    input[index].to_bits(),
                    "rate {rate} dry {index}"
                );
            }
            let settle = delay + fade_samples(rate) as usize + 2;
            let lag = best_lag(
                &input[settle..input.len() - 1_000],
                &out[settle..],
                delay + NR_FRAME,
            );
            assert_eq!(lag, delay, "rate {rate} lag {lag}");
            let mut runtime = NrRuntime::new(rate);
            runtime.set(0, true, 1.0);
            for sample in &input {
                runtime.tick(0, *sample, *sample);
            }
            assert_eq!(runtime.misses(0), 0, "rate {rate}");
        }
        let frames = delay_samples(48_000) as usize + fade_samples(48_000) as usize + 64;
        let rate = 48_000u32;
        let mut state = 7u32;
        let input: Vec<f32> = (0..frames).map(|_| lcg(&mut state) * 0.2).collect();
        let bank = StripParamBank::new();
        let render_strip = |mixer: &mut StripMixer| {
            let mut limit = LimitReader::bypassed();
            let inputs = [Some(StripBlockInput {
                left: input.as_slice(),
                right: input.as_slice(),
            })];
            let mut left = vec![0.0; frames];
            let mut right = vec![0.0; frames];
            let meters = StripMeterBank::new();
            let mut scopes = ScopeBank::with_capacity(4);
            let mut eq = EqReader::flat();
            let mut comp = CompReader::bypassed();
            mixer.process(
                &bank,
                &mut eq,
                &mut comp,
                &mut limit,
                &meters,
                &mut scopes,
                &inputs,
                &mut left,
                &mut right,
                rate,
            );
            (left, right)
        };
        let mut plain = StripMixer::new(rate);
        let mut named = StripMixer::new(rate);
        named.set_nr(0, false, 1.0);
        let (plain_l, plain_r) = render_strip(&mut plain);
        let (named_l, named_r) = render_strip(&mut named);
        let tol = 1.0e-6f32;
        assert!(
            plain_l
                .iter()
                .zip(&named_l)
                .all(|(a, b)| (a - b).abs() <= tol)
        );
        assert!(
            plain_r
                .iter()
                .zip(&named_r)
                .all(|(a, b)| (a - b).abs() <= tol)
        );
        let mut nudged = named_l.clone();
        nudged[10] += 1.0e-3;
        assert!(
            plain_l
                .iter()
                .zip(&nudged)
                .any(|(a, b)| (a - b).abs() > tol)
        );
        let mut enabled = StripMixer::new(rate);
        enabled.set_nr(0, true, 1.0);
        let (on_l, _) = render_strip(&mut enabled);
        assert!(plain_l.iter().zip(&on_l).any(|(a, b)| (a - b).abs() > tol));
        let frames = NR_FRAME;
        let input = vec![0.05f32; frames];
        let bank = StripParamBank::new();
        let mut mixer = StripMixer::new(rate);
        mixer.set_nr(0, true, 1.0);
        let mut pass = |armed: bool| {
            let mut limit = LimitReader::bypassed();
            let inputs = [Some(StripBlockInput {
                left: input.as_slice(),
                right: input.as_slice(),
            })];
            let mut left = vec![0.0; frames];
            let mut right = vec![0.0; frames];
            let meters = StripMeterBank::new();
            let mut scopes = ScopeBank::with_capacity(4);
            let mut eq = EqReader::flat();
            let mut comp = CompReader::bypassed();
            if armed {
                crate::test_alloc::arm();
            }
            mixer.process(
                &bank,
                &mut eq,
                &mut comp,
                &mut limit,
                &meters,
                &mut scopes,
                &inputs,
                &mut left,
                &mut right,
                rate,
            );
            let count = if armed {
                crate::test_alloc::disarm()
            } else {
                0
            };
            std::hint::black_box((&left, &right));
            count
        };
        let _ = pass(false);
        let _ = pass(false);
        assert_eq!(pass(true), 0);
        let mut runtime = NrRuntime::new(rate);
        runtime.set(0, true, 1.0);
        let mut state = 3u32;
        let block: Vec<f32> = (0..frames).map(|_| lcg(&mut state) * 0.05).collect();
        for sample in &block {
            runtime.tick(0, *sample, *sample);
        }
        let reps = 200u32;
        let start = std::time::Instant::now();
        for _ in 0..reps {
            for sample in &block {
                runtime.tick(0, *sample, *sample);
            }
        }
        let per = start.elapsed() / reps;
        let profile = if cfg!(debug_assertions) {
            "debug"
        } else {
            "release"
        };
        let machine = std::env::var("OMAMIX_MACHINE").unwrap_or_else(|_| "unset".to_string());
        eprintln!(
            "MEASURED nr block: {per:?} for {frames} stereo frames, profile={profile}, OMAMIX_MACHINE={machine}"
        );
        std::hint::black_box(per);
        fn max_step(samples: &[f32]) -> f32 {
            let mut peak = 0.0f32;
            for pair in samples.windows(2) {
                peak = peak.max((pair[1] - pair[0]).abs());
            }
            peak
        }
        let freq = 180.0f32;
        let amp = 0.5f32;
        let enable_at = (0..4_000usize)
            .find(|index| {
                let t = *index as f32 / rate as f32;
                (amp * (2.0 * std::f32::consts::PI * freq * t).sin()) > 0.45
            })
            .unwrap();
        let disable_at =
            enable_at + delay_samples(rate) as usize + fade_samples(rate) as usize + 8_000;
        let total = disable_at + fade_samples(rate) as usize + 2_000;
        let mut runtime = NrRuntime::new(rate);
        let mut toggled = Vec::with_capacity(total);
        for index in 0..total {
            if index == enable_at {
                runtime.set(0, true, 1.0);
            }
            if index == disable_at {
                runtime.set(0, false, 1.0);
            }
            let t = index as f32 / rate as f32;
            let sample = amp * (2.0 * std::f32::consts::PI * freq * t).sin();
            let (left, _) = runtime.tick(0, sample, sample);
            toggled.push(left);
        }
        let delay_n = delay_samples(rate) as usize;
        let fade_n = fade_samples(rate) as usize;
        let steady = max_step(&toggled[enable_at + delay_n + fade_n + 1_000..disable_at - 10]);
        let enable_step = max_step(&toggled[enable_at - 1..enable_at + delay_n + fade_n + 8]);
        let disable_step = max_step(&toggled[disable_at - 1..disable_at + fade_n + 8]);
        let bound = (steady + 0.02).max(0.05);
        assert!(
            enable_step <= bound,
            "enable step {enable_step} bound {bound} steady {steady}"
        );
        assert!(
            disable_step <= bound,
            "disable step {disable_step} bound {bound} steady {steady}"
        );
        let mut spiked = toggled.clone();
        spiked[enable_at] = spiked[enable_at - 1] + 0.5;
        assert!(max_step(&spiked[enable_at - 1..enable_at + 2]) > bound);
        warm_model();
        let warmup = NrState::build(rate);
        let warmup_raw = warmup.into_raw() as usize;
        let built = NrState::build(rate);
        let built_on = built.built_on();
        let raw = built.into_raw() as usize;
        let joined = std::thread::spawn(move || {
            let mut runtime = NrRuntime::new(rate);
            let mut warmup = NrState::from_raw(warmup_raw as *mut u8).unwrap();
            warmup.warm_planner();
            let warmup_back = warmup.into_raw() as usize;
            let data_id = std::thread::current().id();
            crate::test_alloc::arm();
            let state = NrState::from_raw(raw as *mut u8).unwrap();
            let replaced = runtime.install(0, state);
            assert!(replaced.is_none());
            runtime.adopt_slot(0, true, 1.0);
            for _ in 0..(NR_FRAME * 3) {
                runtime.tick(0, 0.2, -0.2);
            }
            runtime.adopt_slot(0, false, 0.4);
            for _ in 0..(NR_FRAME * 2) {
                runtime.tick(0, 0.2, -0.2);
            }
            let taken = runtime.take(0);
            let retired_raw = match taken {
                Some(state) => state.into_raw() as usize,
                None => 0,
            };
            let (allocs, deallocs) = crate::test_alloc::disarm_counts();
            (data_id, allocs, deallocs, retired_raw, warmup_back)
        })
        .join()
        .unwrap();
        let (data_id, allocs, deallocs, retired_raw, warmup_back) = joined;
        assert_ne!(data_id, built_on);
        assert_eq!(allocs, 0);
        assert_eq!(deallocs, 0);
        assert_ne!(retired_raw, 0);
        drop(NrState::from_raw(warmup_back as *mut u8));
        drop(NrState::from_raw(retired_raw as *mut u8));
        alignment_checks();
    }

    fn alignment_process_allocates_nothing(rate: u32) {
        let frames = 128usize;
        let bank = StripParamBank::new();
        let mut mixer = StripMixer::new(rate);
        let state = crate::nr::NrState::build(rate);
        assert!(mixer.install_nr(0, state).is_none());
        mixer.nr.adopt_slot(0, true, 1.0);
        let input = vec![0.5f32; frames];
        let inputs = [Some(StripBlockInput {
            left: input.as_slice(),
            right: input.as_slice(),
        })];
        let mut left = vec![0.0f32; frames];
        let mut right = vec![0.0f32; frames];
        let meters = StripMeterBank::new();
        let mut scopes = ScopeBank::with_capacity(frames);
        let mut eq = EqReader::flat();
        let mut comp = CompReader::bypassed();
        let mut limit = LimitReader::bypassed();
        let delay = crate::nr::delay_samples(rate) as usize;
        let fade = crate::nr::fade_samples(rate) as usize;
        let mut step =
            |mixer: &mut StripMixer, left: &mut [f32], right: &mut [f32], sample_rate: u32| {
                mixer.process(
                    &bank,
                    &mut eq,
                    &mut comp,
                    &mut limit,
                    &meters,
                    &mut scopes,
                    &inputs,
                    left,
                    right,
                    sample_rate,
                );
            };
        let warmup = (delay + fade + 8).div_ceil(frames);
        for _ in 0..warmup {
            step(&mut mixer, &mut left, &mut right, rate);
        }
        crate::test_alloc::arm();
        step(&mut mixer, &mut left, &mut right, rate);
        let aligned = crate::test_alloc::disarm();
        std::hint::black_box((&left, &right));
        assert!(
            left.iter()
                .chain(right.iter())
                .any(|sample| sample.abs() > 1.0e-6),
            "aligned block was silent at {rate}"
        );
        assert_eq!(aligned, 0, "aligned block allocated {aligned} at {rate}");

        let release_blocks = (fade * 2 + 8).div_ceil(frames);
        crate::test_alloc::arm();
        mixer.nr.adopt_slot(0, false, 1.0);
        for _ in 0..release_blocks {
            step(&mut mixer, &mut left, &mut right, rate);
        }
        let release = crate::test_alloc::disarm();
        std::hint::black_box((&left, &right));
        assert_eq!(release, 0, "release ramp allocated {release} at {rate}");

        let engage_blocks = (fade + 8).div_ceil(frames);
        crate::test_alloc::arm();
        mixer.nr.adopt_slot(0, true, 1.0);
        for _ in 0..engage_blocks {
            step(&mut mixer, &mut left, &mut right, rate);
        }
        let engage = crate::test_alloc::disarm();
        std::hint::black_box((&left, &right));
        assert_eq!(engage, 0, "engage ramp allocated {engage} at {rate}");

        let other = if rate == 44_100 { 48_000 } else { 44_100 };
        crate::test_alloc::arm();
        step(&mut mixer, &mut left, &mut right, other);
        let changed = crate::test_alloc::disarm();
        std::hint::black_box((&left, &right));
        assert_eq!(changed, 0, "rate change allocated {changed} at {rate}");
    }

    fn alignment_checks() {
        use crate::duck::{DuckControl, Ducking};
        use crate::nr::{NrBank, delay_samples, fade_samples};

        fn render_strips(
            mixer: &mut StripMixer,
            bank: &StripParamBank,
            strips: &[(&[f32], &[f32])],
            rate: u32,
        ) -> (Vec<f32>, Vec<f32>) {
            let frames = strips.iter().map(|(left, _)| left.len()).min().unwrap_or(0);
            let mut limit = LimitReader::bypassed();
            let mut eq = EqReader::flat();
            let mut comp = CompReader::bypassed();
            let meters = StripMeterBank::new();
            let mut scopes = ScopeBank::with_capacity(8);
            let mut left = vec![0.0; frames];
            let mut right = vec![0.0; frames];
            let inputs: Vec<Option<StripBlockInput<'_>>> = strips
                .iter()
                .map(|(strip_l, strip_r)| {
                    Some(StripBlockInput {
                        left: strip_l,
                        right: strip_r,
                    })
                })
                .collect();
            mixer.process(
                bank,
                &mut eq,
                &mut comp,
                &mut limit,
                &meters,
                &mut scopes,
                &inputs,
                &mut left,
                &mut right,
                rate,
            );
            (left, right)
        }

        fn matches_shifted(actual: &[f32], reference: &[f32], delay: usize, tol: f32) {
            assert_eq!(actual.len(), reference.len());
            for (index, sample) in actual.iter().enumerate() {
                let expected = if index < delay {
                    0.0
                } else {
                    reference[index - delay]
                };
                let err = (sample - expected).abs();
                assert!(
                    err <= tol,
                    "index {index} actual {sample} expected {expected} err {err}"
                );
            }
        }

        fn only_nonzero_at(samples: &[f32], index: usize) {
            assert!(index < samples.len(), "index {index} len {}", samples.len());
            for (cursor, sample) in samples.iter().enumerate() {
                if cursor == index {
                    assert!(sample.abs() > 1.0e-5, "missing peak at {index}: {sample}");
                } else {
                    assert_eq!(*sample, 0.0, "extra sample at {cursor}: {sample}");
                }
            }
        }

        fn max_step(samples: &[f32]) -> f32 {
            let mut peak = 0.0f32;
            for pair in samples.windows(2) {
                peak = peak.max((pair[1] - pair[0]).abs());
            }
            peak
        }

        for rate in [48_000u32, 44_100] {
            let delay = delay_samples(rate) as usize;
            let fade = fade_samples(rate) as usize;
            let place = delay + fade + 2;
            let frames = place + delay + 8;
            let mut input = vec![0.0f32; frames];
            input[place] = 0.25;
            let bank = StripParamBank::new();
            let mut reference = StripMixer::new(rate);
            reference.set_publish_mix_minus(true);
            let (ref_l, ref_r) = render_strips(
                &mut reference,
                &bank,
                &[(&input, &input), (&input, &input)],
                rate,
            );
            let (ref_minus_l, ref_minus_r) = {
                let (left, right) = reference.mix_minus_samples();
                (left.to_vec(), right.to_vec())
            };
            let mut mixer = StripMixer::new(rate);
            mixer.set_publish_mix_minus(true);
            mixer.set_nr(1, true, 0.0);
            let (out_l, out_r) = render_strips(
                &mut mixer,
                &bank,
                &[(&input, &input), (&input, &input)],
                rate,
            );
            let tol = 1.0e-5;
            let at = place + delay;
            only_nonzero_at(&out_l, at);
            only_nonzero_at(&out_r, at);
            matches_shifted(&out_l, &ref_l, delay, tol);
            matches_shifted(&out_r, &ref_r, delay, tol);
            let (minus_l, minus_r) = mixer.mix_minus_samples();
            only_nonzero_at(minus_l, at);
            only_nonzero_at(minus_r, at);
            matches_shifted(minus_l, &ref_minus_l, delay, tol);
            matches_shifted(minus_r, &ref_minus_r, delay, tol);

            assert!(bank.apply(1, StripParamUpdate::MixMinusExclude(true)));
            let mut excluded_ref = StripMixer::new(rate);
            excluded_ref.set_publish_mix_minus(true);
            let _ = render_strips(
                &mut excluded_ref,
                &bank,
                &[(&input, &input), (&input, &input)],
                rate,
            );
            let (ex_ref_l, ex_ref_r) = {
                let (left, right) = excluded_ref.mix_minus_samples();
                (left.to_vec(), right.to_vec())
            };
            let mut excluded = StripMixer::new(rate);
            excluded.set_publish_mix_minus(true);
            excluded.set_nr(1, true, 0.0);
            let _ = render_strips(
                &mut excluded,
                &bank,
                &[(&input, &input), (&input, &input)],
                rate,
            );
            let (ex_l, ex_r) = excluded.mix_minus_samples();
            only_nonzero_at(ex_l, at);
            only_nonzero_at(ex_r, at);
            matches_shifted(ex_l, &ex_ref_l, delay, tol);
            matches_shifted(ex_r, &ex_ref_r, delay, tol);

            let mut dry_in = vec![0.0f32; 64];
            dry_in[17] = 0.25;
            let dry_bank = StripParamBank::new();
            let mut dry = StripMixer::new(rate);
            let (dry_l, dry_r) = render_strips(&mut dry, &dry_bank, &[(&dry_in, &dry_in)], rate);
            for (index, sample) in dry_in.iter().enumerate() {
                assert_eq!(
                    dry_l[index].to_bits(),
                    sample.to_bits(),
                    "dry left {index} at {rate}"
                );
                assert_eq!(
                    dry_r[index].to_bits(),
                    sample.to_bits(),
                    "dry right {index} at {rate}"
                );
            }

            let nr_bank = NrBank::new();
            assert_eq!(nr_bank.delay_samples(rate), 0);
            assert_eq!(nr_bank.delay_samples_included(rate, 0), 0);
            assert_eq!(nr_bank.delay_samples_included(rate, 1), 0);
            assert!(nr_bank.store(0, true, 1.0));
            assert_eq!(nr_bank.delay_samples(rate), delay_samples(rate));
            assert_eq!(nr_bank.delay_samples_included(rate, 1), delay_samples(rate));
            nr_bank.reset_slot(0);

            let lead = delay + fade + 2_000;
            let enable_at = lead;
            let disable_at = enable_at + fade + 2_000;
            let chunk = 64usize;
            let release_at = disable_at + fade * 2 + chunk + 16;
            let total = release_at + 256;
            let tone = sine(180.0, 0.5, total, rate);
            let silence = vec![0.0f32; total];
            let tone_bank = StripParamBank::new();
            let mut tone_mixer = StripMixer::new(rate);
            tone_mixer.align_to_targets(&tone_bank, 2);
            let mut heard = Vec::with_capacity(total);
            let push_range =
                |mixer: &mut StripMixer, start: usize, end: usize, out: &mut Vec<f32>| {
                    let mut cursor = start;
                    while cursor < end {
                        let next = (cursor + chunk).min(end);
                        let (left, _) = render_strips(
                            mixer,
                            &tone_bank,
                            &[
                                (&tone[cursor..next], &tone[cursor..next]),
                                (&silence[cursor..next], &silence[cursor..next]),
                            ],
                            rate,
                        );
                        out.extend_from_slice(&left);
                        cursor = next;
                    }
                };
            push_range(&mut tone_mixer, 0, enable_at, &mut heard);
            tone_mixer.set_nr(1, true, 0.0);
            push_range(&mut tone_mixer, enable_at, disable_at, &mut heard);
            tone_mixer.set_nr(1, false, 1.0);
            push_range(&mut tone_mixer, disable_at, total, &mut heard);
            assert_eq!(heard.len(), total);
            for (index, sample) in heard[..enable_at].iter().enumerate() {
                assert_eq!(
                    sample.to_bits(),
                    tone[index].to_bits(),
                    "lead {index} at {rate}"
                );
            }
            let steady = max_step(&heard[enable_at - 2_000..enable_at]);
            let engage_step = max_step(&heard[enable_at - 1..enable_at + fade + 8]);
            let release_step = max_step(&heard[disable_at - 1..release_at]);
            assert!(
                engage_step <= steady + 0.02 && engage_step <= 0.05,
                "engage {engage_step} steady {steady} at {rate}"
            );
            assert!(
                release_step <= steady + 0.02 && release_step <= 0.05,
                "release {release_step} steady {steady} at {rate}"
            );
            for index in (enable_at + fade + 8)..disable_at {
                let err = (heard[index] - tone[index - delay]).abs();
                assert!(err <= 1.0e-6, "delayed {index} err {err} at {rate}");
            }
            for index in release_at..total {
                assert_eq!(
                    heard[index].to_bits(),
                    tone[index].to_bits(),
                    "released {index} at {rate}"
                );
            }
            let mut spiked = heard.clone();
            spiked[enable_at] = spiked[enable_at - 1] + 0.5;
            let spike = max_step(&spiked[enable_at - 1..enable_at + 2]);
            assert!(
                spike > steady + 0.02,
                "spike {spike} did not clear the slack"
            );
            assert!(spike > 0.05, "spike {spike} did not clear 0.05");

            let onset = delay + fade + 64;
            let duck_frames = onset + rate as usize / 20;
            let mut side = vec![0.0f32; duck_frames];
            let music = vec![0.5f32; duck_frames];
            let quiet = vec![0.0f32; duck_frames];
            let mut cursor = onset;
            while cursor < duck_frames {
                side[cursor] = 0.5;
                cursor += 50;
            }
            let duck_bank = StripParamBank::new();
            assert!(duck_bank.apply(0, StripParamUpdate::Pan(-1.0)));
            assert!(duck_bank.apply(1, StripParamUpdate::Pan(1.0)));
            let mut settings = Ducking::off();
            settings.set_enabled(true);
            settings.set_threshold_db(-24.0);
            settings.set_depth_db(10.0);
            settings.set_attack_ms(10.0);
            settings.set_hold_ms(250.0);
            let control = DuckControl::new();
            control.store(settings.to_block(0, 0));
            let duck_offset = |nr_on: bool| -> usize {
                let mut ducked = StripMixer::new(rate);
                ducked.align_to_targets(&duck_bank, 3);
                ducked.load_duck(&control);
                if nr_on {
                    ducked.set_nr(2, true, 0.0);
                }
                let (voice, music_out) = render_strips(
                    &mut ducked,
                    &duck_bank,
                    &[(&side, &side), (&music, &music), (&quiet, &quiet)],
                    rate,
                );
                let voice_at = voice
                    .iter()
                    .position(|sample| sample.abs() > 0.2)
                    .expect("voice onset");
                let steady = music_out[voice_at - 1].abs();
                assert!(steady > 0.4, "music steady {steady} at {rate}");
                let drop_at = music_out
                    .iter()
                    .enumerate()
                    .skip(voice_at)
                    .find(|(_, sample)| sample.abs() < steady * 0.9)
                    .expect("duck drop")
                    .0;
                drop_at - voice_at
            };
            let off_offset = duck_offset(false);
            let on_offset = duck_offset(true);
            assert!(
                (off_offset as i32 - on_offset as i32).abs() <= 1,
                "duck offset off {off_offset} on {on_offset} at {rate}"
            );

            let mut replay = StripMixer::new(rate);
            replay.set_nr(1, true, 0.0);
            let settle_n = delay + fade + 4;
            let zeros = vec![0.0f32; settle_n];
            let _ = render_strips(
                &mut replay,
                &bank,
                &[(&zeros, &zeros), (&zeros, &zeros)],
                rate,
            );
            let blip = vec![0.25f32; 1];
            let none = vec![0.0f32; 1];
            let _ = render_strips(&mut replay, &bank, &[(&blip, &blip), (&none, &none)], rate);
            let gap_n = delay / 2;
            let gap = vec![0.0f32; gap_n];
            let _ = render_strips(&mut replay, &bank, &[(&gap, &gap), (&gap, &gap)], rate);
            let _ = replay.reset_slot(0);
            let tail_n = delay + 4;
            let tail = vec![0.0f32; tail_n];
            let (tail_l, tail_r) =
                render_strips(&mut replay, &bank, &[(&tail, &tail), (&tail, &tail)], rate);
            assert!(
                tail_l.iter().all(|sample| sample.abs() < 1.0e-6),
                "reset replayed left audio at {rate}"
            );
            assert!(
                tail_r.iter().all(|sample| sample.abs() < 1.0e-6),
                "reset replayed right audio at {rate}"
            );
        }
    }

    fn sine(freq: f32, amp: f32, frames: usize, rate: u32) -> Vec<f32> {
        (0..frames)
            .map(|index| {
                let phase = freq * index as f32 / rate as f32;
                (phase * std::f32::consts::TAU).sin() * amp
            })
            .collect()
    }

    fn mix_pair(
        mixer: &mut StripMixer,
        bank: &StripParamBank,
        left_a: &[f32],
        left_b: &[f32],
        rate: u32,
    ) -> (Vec<f32>, Vec<f32>) {
        let mut limit = LimitReader::bypassed();
        let mut eq = EqReader::flat();
        let mut comp = CompReader::bypassed();
        let inputs = [
            Some(StripBlockInput {
                left: left_a,
                right: left_a,
            }),
            Some(StripBlockInput {
                left: left_b,
                right: left_b,
            }),
        ];
        let mut left = vec![0.0; left_a.len()];
        let mut right = vec![0.0; left_a.len()];
        let meters = StripMeterBank::new();
        let mut scopes = ScopeBank::with_capacity(left_a.len());
        mixer.process(
            bank,
            &mut eq,
            &mut comp,
            &mut limit,
            &meters,
            &mut scopes,
            &inputs,
            &mut left,
            &mut right,
            rate,
        );
        (left, right)
    }

    fn peak_abs(samples: &[f32]) -> f32 {
        samples
            .iter()
            .fold(0.0f32, |peak, sample| peak.max(sample.abs()))
    }

    #[test]
    fn mix_minus_keeps_strip_a_and_drops_strip_b() {
        let rate = 48_000;
        let frames = 256;
        let amp = 0.2;
        let strip_a = sine(440.0, amp, frames, rate);
        let strip_b = sine(880.0, amp, frames, rate);
        let bank = StripParamBank::new();
        assert!(bank.apply(1, StripParamUpdate::MixMinusExclude(true)));
        let mut mixer = StripMixer::new(rate);
        mixer.align_to_targets(&bank, 2);
        mixer.set_publish_mix_minus(true);
        let (mix_l, mix_r) = mix_pair(&mut mixer, &bank, &strip_a, &strip_b, rate);
        let (minus_l, minus_r) = mixer.mix_minus_samples();
        let residual_floor = amp * 10.0f32.powf(-60.0 / 20.0);
        assert!(residual_floor > 1.0e-4);
        for index in 0..frames {
            let sum = strip_a[index] + strip_b[index];
            near(mix_l[index], sum, 1.0e-4);
            near(mix_r[index], sum, 1.0e-4);
            near(minus_l[index], strip_a[index], 1.0e-4);
            near(minus_r[index], strip_a[index], 1.0e-4);
        }
        let mut residual = vec![0.0; frames];
        for index in 0..frames {
            residual[index] = minus_l[index] - strip_a[index];
        }
        assert!(
            peak_abs(&residual) < 1.0e-4,
            "strip B residual {} exceeds 1e-4 (below -60 dB against amplitude {amp})",
            peak_abs(&residual)
        );
        assert!(mixer.mix_minus_limiter_renders() >= 1);

        let mut off = StripMixer::new(rate);
        off.align_to_targets(&bank, 2);
        let before = off.mix_minus_limiter_renders();
        let (off_l, off_r) = mix_pair(&mut off, &bank, &strip_a, &strip_b, rate);
        assert_eq!(off.mix_minus_limiter_renders(), before);
        assert_eq!(off.mix_minus_samples().0.len(), 0);
        for index in 0..frames {
            near(off_l[index], mix_l[index], 1.0e-4);
            near(off_r[index], mix_r[index], 1.0e-4);
        }
        let gain = 0.5;
        mixer.scale_mix_minus(gain);
        let (scaled_l, _) = mixer.mix_minus_samples();
        let probe = strip_a
            .iter()
            .position(|sample| sample.abs() > 0.05)
            .expect("sine");
        near(scaled_l[probe], strip_a[probe] * gain, 1.0e-4);
    }

    #[test]
    fn publish_off_does_not_run_the_second_limiter() {
        let rate = 48_000;
        let frames = 128;
        let input = vec![0.8f32; frames];
        let bank = StripParamBank::new();
        let mut mixer = StripMixer::new(rate);
        mixer.align_to_targets(&bank, 1);
        assert!(!mixer.publish_mix_minus);
        let before = mixer.mix_minus_limiter_renders();
        let _ = mix_pair(&mut mixer, &bank, &input, &input, rate);
        assert_eq!(mixer.mix_minus_limiter_renders(), before);
        assert_eq!(mixer.mix_minus_samples().0.len(), 0);
        assert!(mixer.minus_l.iter().all(|sample| *sample == 0.0));
        assert!(mixer.minus_r.iter().all(|sample| *sample == 0.0));
    }

    #[test]
    fn master_fader_up_cannot_exceed_the_ceiling() {
        let rate = 48_000u32;
        let frames = 480usize;
        let sine: Vec<f32> = (0..frames)
            .map(|index| {
                let phase = index as f32 * 1_000.0 / rate as f32;
                (phase * std::f32::consts::TAU).sin()
            })
            .collect();
        let bank = StripParamBank::new();
        let mut mixer = StripMixer::new(rate);
        mixer.align_to_targets(&bank, 1);
        mixer.set_publish_mix_minus(true);
        mixer.set_master_linear(crate::db::db_to_linear(12.0));
        let (_writer, mut limit) = crate::limit::open();
        let mut eq = EqReader::flat();
        let mut comp = CompReader::bypassed();
        let meters = StripMeterBank::new();
        let mut scopes = ScopeBank::with_capacity(frames);
        let inputs = [Some(StripBlockInput {
            left: sine.as_slice(),
            right: sine.as_slice(),
        })];
        let mut left = vec![0.0f32; frames];
        let mut right = vec![0.0f32; frames];
        for _ in 0..8 {
            mixer.process(
                &bank,
                &mut eq,
                &mut comp,
                &mut limit,
                &meters,
                &mut scopes,
                &inputs,
                &mut left,
                &mut right,
                rate,
            );
        }
        let ceiling = crate::db::db_to_linear(crate::graph::LIMITER_CEILING_DBTP) + 0.01;
        let peak = peak_abs(&left).max(peak_abs(&right));
        assert!(peak > 0.5, "peak {peak}");
        assert!(peak <= ceiling, "mix peak {peak} ceiling {ceiling}");
        let (minus_l, minus_r) = mixer.mix_minus_samples();
        let minus_peak = peak_abs(minus_l).max(peak_abs(minus_r));
        assert!(minus_peak > 0.5, "minus peak {minus_peak}");
        assert!(
            minus_peak <= ceiling,
            "minus peak {minus_peak} ceiling {ceiling}"
        );
    }

    struct Readers<'a> {
        eq: &'a mut EqReader,
        comp: &'a mut CompReader,
        limit: &'a mut LimitReader,
    }

    fn run_pair(
        mixer: &mut StripMixer,
        bank: &StripParamBank,
        readers: &mut Readers<'_>,
        left_a: &[f32],
        left_b: &[f32],
        rate: u32,
    ) -> (Vec<f32>, Vec<f32>) {
        let inputs = [
            Some(StripBlockInput {
                left: left_a,
                right: left_a,
            }),
            Some(StripBlockInput {
                left: left_b,
                right: left_b,
            }),
        ];
        let mut left = vec![0.0; left_a.len()];
        let mut right = vec![0.0; left_a.len()];
        let meters = StripMeterBank::new();
        let mut scopes = ScopeBank::with_capacity(left_a.len());
        mixer.process(
            bank,
            readers.eq,
            readers.comp,
            readers.limit,
            &meters,
            &mut scopes,
            &inputs,
            &mut left,
            &mut right,
            rate,
        );
        (left, right)
    }

    #[test]
    fn listen_exclude_drops_the_strip_and_leaves_mix_mic_and_mix_minus_alone() {
        let rate = 48_000;
        let frames = 256;
        let strip_a = sine(440.0, 0.2, frames, rate);
        let strip_b = sine(880.0, 0.2, frames, rate);
        let bank = StripParamBank::new();
        assert!(bank.apply(1, StripParamUpdate::ListenExclude(true)));
        assert!(bank.apply(1, StripParamUpdate::MixMinusExclude(true)));
        let mut split = StripMixer::new(rate);
        split.align_to_targets(&bank, 2);
        split.set_listen_split(true);
        split.set_publish_mix_minus(true);
        let mut plain = StripMixer::new(rate);
        plain.align_to_targets(&bank, 2);
        plain.set_publish_mix_minus(true);
        let mut eq_s = EqReader::flat();
        let mut eq_p = EqReader::flat();
        let mut comp_s = CompReader::bypassed();
        let mut comp_p = CompReader::bypassed();
        let mut limit_s = LimitReader::bypassed();
        let mut limit_p = LimitReader::bypassed();
        let mut heard = Vec::new();
        for _ in 0..3 {
            let (mix_l, _) = run_pair(
                &mut split,
                &bank,
                &mut Readers {
                    eq: &mut eq_s,
                    comp: &mut comp_s,
                    limit: &mut limit_s,
                },
                &strip_a,
                &strip_b,
                rate,
            );
            let (plain_l, _) = run_pair(
                &mut plain,
                &bank,
                &mut Readers {
                    eq: &mut eq_p,
                    comp: &mut comp_p,
                    limit: &mut limit_p,
                },
                &strip_a,
                &strip_b,
                rate,
            );
            assert_eq!(mix_l, plain_l);
            let (minus_l, _) = split.mix_minus_samples();
            let (plain_minus, _) = plain.mix_minus_samples();
            assert_eq!(minus_l, plain_minus);
            heard = mix_l;
        }
        let (listen_l, listen_r) = split.listen_samples();
        assert_eq!(listen_l.len(), frames);
        for index in 0..frames {
            near(heard[index], strip_a[index] + strip_b[index], 1.0e-4);
            near(listen_l[index], strip_a[index], 1.0e-4);
            near(listen_r[index], strip_a[index], 1.0e-4);
        }
        assert!(split.listen_limiter_renders() >= 1);

        let mut idle = StripMixer::new(rate);
        idle.align_to_targets(&bank, 2);
        let mut eq = EqReader::flat();
        let mut comp = CompReader::bypassed();
        let mut limit = LimitReader::bypassed();
        let _ = run_pair(
            &mut idle,
            &bank,
            &mut Readers {
                eq: &mut eq,
                comp: &mut comp,
                limit: &mut limit,
            },
            &strip_a,
            &strip_b,
            rate,
        );
        assert!(idle.listen_samples().0.is_empty());
        assert_eq!(idle.listen_limiter_renders(), 0);
    }

    #[test]
    fn listen_matches_mix_mic_when_the_excluded_strip_is_silent() {
        let rate = 48_000;
        let frames = 256;
        let loud = sine(220.0, 0.5, frames, rate);
        let silent = vec![0.0f32; frames];
        let mut bus = crate::graph::MasterBus::default();
        crate::loudness_preset::LoudnessStart::Stream
            .apply(&mut bus)
            .unwrap();
        let (mut comp_w, mut comp) = open_comp();
        assert!(comp_w.set_sample_rate(rate));
        comp_w.apply_master_settings(bus.comp);
        let (mut limit_w, mut limit) = open_limit();
        assert!(limit_w.set_sample_rate(rate));
        limit_w.apply_master_settings(bus.limit);
        let mut eq = EqReader::flat();
        let bank = StripParamBank::new();
        assert!(bank.apply(1, StripParamUpdate::ListenExclude(true)));
        let mut mixer = StripMixer::new(rate);
        mixer.align_to_targets(&bank, 2);
        mixer.set_listen_split(true);
        let mut last_l = Vec::new();
        let mut last_listen = Vec::new();
        for _ in 0..12 {
            let (mix_l, _) = run_pair(
                &mut mixer,
                &bank,
                &mut Readers {
                    eq: &mut eq,
                    comp: &mut comp,
                    limit: &mut limit,
                },
                &loud,
                &silent,
                rate,
            );
            last_l = mix_l;
            last_listen = mixer.listen_samples().0.to_vec();
        }
        assert!(!last_listen.is_empty());
        for index in 0..frames {
            near(last_listen[index], last_l[index], 1.0e-3);
        }
        assert!(peak_abs(&last_l) > 0.05, "peak {}", peak_abs(&last_l));
        assert!(comp.master_gain_reduction_db() < 0.0);
    }

    #[test]
    fn soloing_an_excluded_strip_silences_listen() {
        let rate = 48_000;
        let frames = 256;
        let strip_a = sine(440.0, 0.2, frames, rate);
        let strip_b = sine(880.0, 0.2, frames, rate);
        let bank = StripParamBank::new();
        assert!(bank.apply(1, StripParamUpdate::ListenExclude(true)));
        assert!(bank.apply(1, StripParamUpdate::Solo(true)));
        let mut mixer = StripMixer::new(rate);
        mixer.align_to_targets(&bank, 2);
        mixer.set_listen_split(true);
        let mut eq = EqReader::flat();
        let mut comp = CompReader::bypassed();
        let mut limit = LimitReader::bypassed();
        let mut last_l = Vec::new();
        let mut last_listen = Vec::new();
        for _ in 0..3 {
            let (mix_l, _) = run_pair(
                &mut mixer,
                &bank,
                &mut Readers {
                    eq: &mut eq,
                    comp: &mut comp,
                    limit: &mut limit,
                },
                &strip_a,
                &strip_b,
                rate,
            );
            last_l = mix_l;
            last_listen = mixer.listen_samples().0.to_vec();
        }
        for index in 0..frames {
            near(last_l[index], strip_b[index], 1.0e-4);
            near(last_listen[index], 0.0, 1.0e-4);
        }
    }

    #[test]
    fn listen_outputs_stay_finite_when_an_input_is_nan() {
        let rate = 48_000;
        let frames = 64;
        let bad = vec![f32::NAN; frames];
        let tone = sine(440.0, 0.2, frames, rate);
        let bank = StripParamBank::new();
        assert!(bank.apply(0, StripParamUpdate::ListenExclude(true)));
        let mut mixer = StripMixer::new(rate);
        mixer.align_to_targets(&bank, 2);
        mixer.set_listen_split(true);
        let mut eq = EqReader::flat();
        let mut comp = CompReader::bypassed();
        let mut limit = LimitReader::bypassed();
        let (mix_l, mix_r) = run_pair(
            &mut mixer,
            &bank,
            &mut Readers {
                eq: &mut eq,
                comp: &mut comp,
                limit: &mut limit,
            },
            &bad,
            &tone,
            rate,
        );
        let (listen_l, listen_r) = mixer.listen_samples();
        for sample in mix_l
            .iter()
            .chain(mix_r.iter())
            .chain(listen_l.iter())
            .chain(listen_r.iter())
        {
            assert!(sample.is_finite(), "{sample}");
        }
    }
}
