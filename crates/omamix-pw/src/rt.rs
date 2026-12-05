//! Boundary between the UI thread and the PipeWire loop thread.
//!
//! The UI may [`CommandSender::submit`]. The loop thread drains the queue
//! outside `process()`. `process()` writes the master [`AtomicMeter`] and the
//! per-strip [`omamix_core::params::StripMeterBank`], and it reads
//! [`AtomicParams`], the published EQ coefficients, and the published
//! compressor block. It writes each gain-reduction atomic. It does not
//! receive on this channel. This module does not start that thread and does
//! not open a client.

use std::cell::UnsafeCell;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering, fence};
use std::sync::mpsc::{self, Receiver, Sender};

use omamix_core::comp::CompUpdate;
use omamix_core::db;
use omamix_core::effect::MasterChain;
use omamix_core::eq::EqUpdate;
use omamix_core::fader;
use omamix_core::limit::LimitUpdate;
use omamix_core::params::StripParamUpdate;

/// What the UI or the headless CLI is allowed to enqueue.
///
/// The loop thread applies these. `process()` does not.
#[derive(Clone, Debug, PartialEq)]
pub enum EngineCommand {
    Shutdown,
    /// Master fader, in dB. Sanitized on the loop thread into [`AtomicParams`].
    SetMasterFaderDb(f32),
    /// Publish the monitor playback stream. Off unless the CLI asks.
    SetMonitorMix(bool),
    /// One strip field. The loop thread stores it in [`omamix_core::params::StripParamBank`].
    /// `process` does not read this command; it loads the atomics.
    SetStripParam {
        slot: u16,
        update: StripParamUpdate,
    },
    /// One strip EQ field. The loop thread rebuilds coefficients and publishes
    /// them. `process` only loads the published block.
    SetStripEq {
        slot: u16,
        update: EqUpdate,
    },
    /// Master-bus EQ. Same publication rule as [`Self::SetStripEq`].
    SetMasterEq(EqUpdate),
    /// One strip compressor field. The loop thread rebuilds the detector
    /// block and publishes it. `process` only loads that block.
    SetStripComp {
        slot: u16,
        update: CompUpdate,
    },
    /// Master-bus compressor. Same publication rule as [`Self::SetStripComp`].
    SetMasterComp(CompUpdate),
    /// Master limiter. The loop thread publishes the block. `process` only
    /// loads it.
    SetMasterLimit(LimitUpdate),
    /// Master effect order. The loop thread publishes the snapshot. `process`
    /// only loads it. Compressor and limiter parameters in the chain are
    /// published on those writers when they differ.
    SetMasterChain(Box<MasterChain>),
    ReplaceScene(Box<omamix_core::Scene>),
}

/// Clone of the sending half. Safe to hold on the UI thread.
#[derive(Clone, Debug)]
pub struct CommandSender {
    tx: Sender<EngineCommand>,
}

impl CommandSender {
    /// Non-blocking enqueue. Does not run DSP or touch PipeWire.
    pub fn submit(&self, command: EngineCommand) {
        let _ = self.tx.send(command);
    }
}

/// Owned by the audio side. The UI receives only a [`CommandSender`].
pub struct CommandQueue {
    tx: Sender<EngineCommand>,
    rx: Receiver<EngineCommand>,
}

impl CommandQueue {
    pub fn new() -> Self {
        let (tx, rx) = mpsc::channel();
        Self { tx, rx }
    }

    pub fn sender(&self) -> CommandSender {
        CommandSender {
            tx: self.tx.clone(),
        }
    }

    pub fn try_recv(&self) -> Option<EngineCommand> {
        self.rx.try_recv().ok()
    }

    pub fn split(self) -> (CommandSender, Receiver<EngineCommand>) {
        (
            CommandSender {
                tx: self.tx.clone(),
            },
            self.rx,
        )
    }
}

impl Default for CommandQueue {
    fn default() -> Self {
        Self::new()
    }
}

/// Master block peak and RMS in dBFS, published without a mutex.
///
/// This is [`omamix_core::meter::BlockMeter`]. Per-strip meters use the same
/// cell inside [`omamix_core::params::StripMeterBank`]. The callback stores
/// the block as one snapshot. Hold and decay are [`omamix_core::meter::MeterDisplay`].
pub use omamix_core::meter::BlockMeter as AtomicMeter;

/// Fader and trim the realtime callback is allowed to read.
///
/// The loop thread writes. `process()` only loads. The default master gain is
/// unity: there is no built-in mic boost.
#[derive(Debug)]
pub struct AtomicParams {
    master_linear: AtomicU32,
    listen_trim_linear: AtomicU32,
}

impl AtomicParams {
    pub fn new() -> Self {
        Self {
            master_linear: AtomicU32::new(1.0f32.to_bits()),
            listen_trim_linear: AtomicU32::new(1.0f32.to_bits()),
        }
    }

    pub fn set_master_db(&self, db: f32) {
        let db = fader::sanitize_fader_db(db);
        let linear = db::db_to_linear(db);
        self.master_linear
            .store(linear.to_bits(), Ordering::Relaxed);
    }

    pub fn master_linear(&self) -> f32 {
        f32::from_bits(self.master_linear.load(Ordering::Relaxed))
    }

    pub fn set_listen_trim_db(&self, db: f32) {
        let db = omamix_core::graph::sanitize_listen_trim_db(db);
        let linear = db::db_to_linear(db);
        self.listen_trim_linear
            .store(linear.to_bits(), Ordering::Relaxed);
    }

    pub fn listen_trim_linear(&self) -> f32 {
        f32::from_bits(self.listen_trim_linear.load(Ordering::Relaxed))
    }
}

impl Default for AtomicParams {
    fn default() -> Self {
        Self::new()
    }
}

/// Latest mix quantum, written by the filter `process()` and read by a
/// headphone or monitor stream `process()`.
///
/// Not a second mixer. The send stream copies this slot into its buffer and
/// does not sum strips. A quantum longer than [`MIX_SLOT_CAP`] keeps the first
/// frames. The slot repeats or skips a block when the send's driver and the
/// filter's driver are not the same cycle.
pub const MIX_SLOT_CAP: usize = 2048;

pub struct MixSlot {
    seq: AtomicU32,
    frames: AtomicU32,
    left: UnsafeCell<[f32; MIX_SLOT_CAP]>,
    right: UnsafeCell<[f32; MIX_SLOT_CAP]>,
}

impl MixSlot {
    pub fn new() -> Self {
        Self {
            seq: AtomicU32::new(0),
            frames: AtomicU32::new(0),
            left: UnsafeCell::new([0.0; MIX_SLOT_CAP]),
            right: UnsafeCell::new([0.0; MIX_SLOT_CAP]),
        }
    }

    pub fn write(&self, left: &[f32], right: &[f32]) {
        let n = left.len().min(right.len()).min(MIX_SLOT_CAP);
        let seq = self.seq.load(Ordering::Relaxed);
        self.seq.store(seq.wrapping_add(1) | 1, Ordering::Relaxed);
        fence(Ordering::Release);
        unsafe {
            let dst_l = &mut *self.left.get();
            let dst_r = &mut *self.right.get();
            dst_l[..n].copy_from_slice(&left[..n]);
            dst_r[..n].copy_from_slice(&right[..n]);
        }
        self.frames.store(n as u32, Ordering::Relaxed);
        self.seq.store(seq.wrapping_add(2) & !1, Ordering::Release);
    }

    /// Copy up to `left.len()` frames. Returns how many were copied.
    pub fn read(&self, left: &mut [f32], right: &mut [f32]) -> usize {
        let cap = left.len().min(right.len());
        for _ in 0..8 {
            let start = self.seq.load(Ordering::Acquire);
            if start & 1 == 1 {
                continue;
            }
            let n = (self.frames.load(Ordering::Relaxed) as usize).min(cap);
            unsafe {
                let src_l = &*self.left.get();
                let src_r = &*self.right.get();
                left[..n].copy_from_slice(&src_l[..n]);
                right[..n].copy_from_slice(&src_r[..n]);
            }
            fence(Ordering::Acquire);
            let end = self.seq.load(Ordering::Relaxed);
            if start == end && end & 1 == 0 {
                return n;
            }
        }
        0
    }
}

impl Default for MixSlot {
    fn default() -> Self {
        Self::new()
    }
}

unsafe impl Sync for MixSlot {}

pub const LISTEN_RING_CAP: usize = 32_768;
const LISTEN_RING_MASK: usize = LISTEN_RING_CAP - 1;
const LISTEN_DRIFT_LIMIT: f64 = 450e-6;
const LISTEN_DRIFT_GAIN: f64 = 0.05;
const LISTEN_FADE: usize = 64;

pub fn listen_frame_request(requested: u64, maxsize: usize) -> usize {
    if requested > 0 {
        usize::try_from(requested)
            .unwrap_or(usize::MAX)
            .min(LISTEN_RING_CAP)
    } else {
        maxsize / 8
    }
}

pub fn listen_prefill_frames(request: usize, producer_rate: u32, stream_rate: u32) -> usize {
    let quantum = request.max(1);
    let out_rate = if listen_audio_rate(stream_rate) {
        stream_rate
    } else {
        48_000
    };
    let in_rate = if listen_audio_rate(producer_rate) {
        producer_rate
    } else {
        out_rate
    };
    let ratio = (f64::from(in_rate) / f64::from(out_rate)).clamp(0.25, 4.0);
    let from_quantum = quantum + quantum / 2;
    let from_ms = (u64::from(out_rate) * 15 / 1_000) as usize;
    let output_target = from_quantum.max(from_ms).max(1);
    let scaled = (output_target as f64 * ratio).ceil();
    let need = quantum as f64 * ratio + 2.0;
    let guarded = need * (1.0 + LISTEN_DRIFT_LIMIT) + 1.0;
    let target = scaled.max(guarded).ceil() as usize;
    target.clamp(1, LISTEN_RING_CAP)
}

fn listen_audio_rate(rate: u32) -> bool {
    (8_000..384_000).contains(&rate)
}

fn listen_finite(sample: f32) -> f32 {
    if sample.is_finite() { sample } else { 0.0 }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ListenPop {
    pub frames: usize,
    pub below_target: bool,
    pub silence: bool,
}

pub struct ListenRing {
    left: Box<[AtomicU32]>,
    right: Box<[AtomicU32]>,
    write: AtomicUsize,
    read: AtomicUsize,
    cursor: AtomicU64,
    primed: AtomicBool,
    producer_rate: AtomicU32,
    push_frames: AtomicU32,
    stream_rate: AtomicU32,
    underruns: AtomicU64,
    overruns: AtomicU64,
    fill: AtomicU32,
    below_target: AtomicBool,
    rate_fault: AtomicBool,
    format_fault: AtomicBool,
}

impl ListenRing {
    pub fn new() -> Self {
        Self {
            left: (0..LISTEN_RING_CAP).map(|_| AtomicU32::new(0)).collect(),
            right: (0..LISTEN_RING_CAP).map(|_| AtomicU32::new(0)).collect(),
            write: AtomicUsize::new(0),
            read: AtomicUsize::new(0),
            cursor: AtomicU64::new(0.0f64.to_bits()),
            primed: AtomicBool::new(false),
            producer_rate: AtomicU32::new(0),
            push_frames: AtomicU32::new(0),
            stream_rate: AtomicU32::new(48_000),
            underruns: AtomicU64::new(0),
            overruns: AtomicU64::new(0),
            fill: AtomicU32::new(0),
            below_target: AtomicBool::new(true),
            rate_fault: AtomicBool::new(false),
            format_fault: AtomicBool::new(false),
        }
    }

    pub fn set_stream_rate(&self, rate: u32) {
        if listen_audio_rate(rate) {
            self.stream_rate.store(rate, Ordering::Relaxed);
            self.format_fault.store(false, Ordering::Relaxed);
        }
    }

    pub fn mark_format_fault(&self) {
        self.format_fault.store(true, Ordering::Relaxed);
    }

    pub fn underruns(&self) -> u64 {
        self.underruns.load(Ordering::Relaxed)
    }

    pub fn overruns(&self) -> u64 {
        self.overruns.load(Ordering::Relaxed)
    }

    pub fn fill(&self) -> u32 {
        self.fill.load(Ordering::Relaxed)
    }

    pub fn rate_fault(&self) -> bool {
        self.rate_fault.load(Ordering::Relaxed) || self.format_fault.load(Ordering::Relaxed)
    }

    pub fn push(&self, left: &[f32], right: &[f32], rate: u32) {
        if listen_audio_rate(rate) {
            self.producer_rate.store(rate, Ordering::Relaxed);
        }
        let n = left.len().min(right.len());
        if n == 0 {
            return;
        }
        self.push_frames.store(n as u32, Ordering::Relaxed);
        let w = self.write.load(Ordering::Relaxed);
        let r = self.read.load(Ordering::Acquire);
        let used = w.wrapping_sub(r);
        if used > LISTEN_RING_CAP {
            self.overruns.fetch_add(1, Ordering::Relaxed);
            return;
        }
        let free = LISTEN_RING_CAP - used;
        if n > free {
            self.overruns.fetch_add(1, Ordering::Relaxed);
            self.fill.store(used as u32, Ordering::Relaxed);
            return;
        }
        for index in 0..n {
            let slot = w.wrapping_add(index) & LISTEN_RING_MASK;
            self.left[slot].store(listen_finite(left[index]).to_bits(), Ordering::Relaxed);
            self.right[slot].store(listen_finite(right[index]).to_bits(), Ordering::Relaxed);
        }
        self.write.store(w.wrapping_add(n), Ordering::Release);
        self.fill.store((used + n) as u32, Ordering::Relaxed);
    }

    pub fn pop_interleaved(&self, out: &mut [f32], frames: usize, trim: f32) -> ListenPop {
        let frames = frames.min(out.len() / 2);
        self.pop_samples(frames, trim, |index, left, right| {
            out[index * 2] = left;
            out[index * 2 + 1] = right;
        })
    }

    pub fn pop_planar(
        &self,
        left: &mut [f32],
        right: &mut [f32],
        frames: usize,
        trim: f32,
    ) -> ListenPop {
        let frames = frames.min(left.len()).min(right.len());
        self.pop_samples(frames, trim, |index, l, r| {
            left[index] = l;
            right[index] = r;
        })
    }

    fn pop_samples<F>(&self, frames: usize, trim: f32, mut write: F) -> ListenPop
    where
        F: FnMut(usize, f32, f32),
    {
        let trim = if trim.is_finite() && trim >= 0.0 {
            trim
        } else {
            0.0
        };
        if frames == 0 {
            return ListenPop {
                frames: 0,
                below_target: true,
                silence: true,
            };
        }
        if self.format_fault.load(Ordering::Relaxed) {
            self.write_silence(frames, &mut write);
            return ListenPop {
                frames,
                below_target: true,
                silence: true,
            };
        }
        let rate_in = self.producer_rate.load(Ordering::Relaxed);
        let rate_out = self.stream_rate.load(Ordering::Relaxed);
        if !listen_audio_rate(rate_in) || !listen_audio_rate(rate_out) {
            let fault = rate_in != 0 && rate_out != 0 && rate_in != rate_out;
            if fault {
                self.rate_fault.store(true, Ordering::Relaxed);
            }
            self.write_silence(frames, &mut write);
            return ListenPop {
                frames,
                below_target: true,
                silence: true,
            };
        }
        self.rate_fault.store(false, Ordering::Relaxed);
        let mut target = listen_prefill_frames(frames, rate_in, rate_out);
        let produced = self.push_frames.load(Ordering::Relaxed) as usize;
        if produced > target {
            target = produced.min(LISTEN_RING_CAP);
        }
        let w = self.write.load(Ordering::Acquire);
        let r = self.read.load(Ordering::Relaxed);
        let mut used = w.wrapping_sub(r);
        if used > LISTEN_RING_CAP {
            used = 0;
        }
        let primed = self.primed.load(Ordering::Relaxed);
        let mut cursor = f64::from_bits(self.cursor.load(Ordering::Relaxed));
        if !primed || !cursor.is_finite() {
            if used < target {
                self.below_target.store(true, Ordering::Relaxed);
                self.fill.store(used as u32, Ordering::Relaxed);
                self.write_silence(frames, &mut write);
                return ListenPop {
                    frames,
                    below_target: true,
                    silence: true,
                };
            }
            cursor = r as f64;
        }
        let mut fade_from = cursor;
        let mut overrun = false;
        let ahead = (w as f64 - cursor).max(0.0);
        if ahead > (target as f64) * 2.0 {
            let drop = ahead - target as f64;
            fade_from = cursor;
            cursor += drop;
            overrun = true;
            self.overruns.fetch_add(1, Ordering::Relaxed);
        }
        let nominal = f64::from(rate_in) / f64::from(rate_out);
        let fill_now = (w as f64 - cursor).max(0.0);
        let err = (fill_now - target as f64) / target as f64;
        let drift = (err * LISTEN_DRIFT_GAIN).clamp(-LISTEN_DRIFT_LIMIT, LISTEN_DRIFT_LIMIT);
        let ratio = (nominal * (1.0 + drift)).clamp(0.25, 4.0);
        let need = frames as f64 * ratio + 2.0;
        if (w as f64 - cursor) < need {
            self.primed.store(false, Ordering::Relaxed);
            let left = (w as f64 - cursor).max(0.0);
            self.underruns.fetch_add(1, Ordering::Relaxed);
            self.below_target.store(true, Ordering::Relaxed);
            self.fill
                .store(left.min(u32::MAX as f64) as u32, Ordering::Relaxed);
            self.write_silence(frames, &mut write);
            return ListenPop {
                frames,
                below_target: true,
                silence: true,
            };
        }
        let fade = if overrun { LISTEN_FADE.min(frames) } else { 0 };
        for index in 0..frames {
            let (mut left, mut right) = self.interp(cursor);
            if index < fade {
                let (old_l, old_r) = self.interp(fade_from);
                let gain = index as f32 / fade as f32;
                left = old_l * (1.0 - gain) + left * gain;
                right = old_r * (1.0 - gain) + right * gain;
                fade_from += ratio;
            }
            write(index, left * trim, right * trim);
            cursor += ratio;
        }
        let release = cursor.floor().max(0.0) as usize;
        if release > r && release <= w {
            self.read.store(release, Ordering::Release);
        }
        self.cursor.store(cursor.to_bits(), Ordering::Relaxed);
        self.primed.store(true, Ordering::Relaxed);
        let left_frames = w.saturating_sub(release.min(w));
        self.fill.store(left_frames as u32, Ordering::Relaxed);
        let below = left_frames < target;
        self.below_target.store(below, Ordering::Relaxed);
        ListenPop {
            frames,
            below_target: below,
            silence: false,
        }
    }

    fn write_silence<F>(&self, frames: usize, write: &mut F)
    where
        F: FnMut(usize, f32, f32),
    {
        for index in 0..frames {
            write(index, 0.0, 0.0);
        }
    }

    fn interp(&self, cursor: f64) -> (f32, f32) {
        if !cursor.is_finite() {
            return (0.0, 0.0);
        }
        let base = cursor.floor().max(0.0) as usize;
        let frac = (cursor - base as f64) as f32;
        let (l0, r0) = self.load_frame(base);
        let (l1, r1) = self.load_frame(base.wrapping_add(1));
        (l0 + (l1 - l0) * frac, r0 + (r1 - r0) * frac)
    }

    fn load_frame(&self, index: usize) -> (f32, f32) {
        let slot = index & LISTEN_RING_MASK;
        let left = f32::from_bits(self.left[slot].load(Ordering::Relaxed));
        let right = f32::from_bits(self.right[slot].load(Ordering::Relaxed));
        (left, right)
    }
}

impl Default for ListenRing {
    fn default() -> Self {
        Self::new()
    }
}

pub struct TapSlots {
    slots: Box<[MixSlot]>,
}

impl TapSlots {
    pub fn new() -> Self {
        let mut slots = Vec::with_capacity(omamix_core::params::STRIP_SLOT_COUNT);
        for _ in 0..omamix_core::params::STRIP_SLOT_COUNT {
            slots.push(MixSlot::new());
        }
        Self {
            slots: slots.into_boxed_slice(),
        }
    }

    pub fn write(&self, slot: usize, left: &[f32], right: &[f32]) {
        if let Some(cell) = self.slots.get(slot) {
            cell.write(left, right);
        }
    }

    pub fn read(&self, slot: usize, left: &mut [f32], right: &mut [f32]) -> usize {
        self.slots
            .get(slot)
            .map(|cell| cell.read(left, right))
            .unwrap_or(0)
    }
}

impl Default for TapSlots {
    fn default() -> Self {
        Self::new()
    }
}

unsafe impl Sync for TapSlots {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn submit_does_not_apply_until_the_audio_side_receives() {
        let queue = CommandQueue::new();
        let ui = queue.sender();
        ui.submit(EngineCommand::Shutdown);
        assert_eq!(queue.try_recv(), Some(EngineCommand::Shutdown));
        assert_eq!(queue.try_recv(), None);
    }

    #[test]
    fn meter_store_of_nan_reads_back_as_silence() {
        let meter = AtomicMeter::new();
        meter.store(f32::NAN, f32::INFINITY);
        let (peak, rms) = meter.load();
        assert!(peak.is_infinite() && peak.is_sign_negative());
        assert_eq!(rms, db::MAX_BOOST_DB);
        assert!(peak.to_bits() != f32::NAN.to_bits());
    }

    #[test]
    fn params_default_to_unity_and_nan_master_is_silence() {
        let params = AtomicParams::new();
        assert_eq!(params.master_linear(), 1.0);
        params.set_master_db(f32::NAN);
        assert_eq!(params.master_linear(), 0.0);
        params.set_master_db(0.0);
        assert_eq!(params.master_linear(), 1.0);
    }

    #[test]
    fn mix_slot_roundtrip_keeps_the_quantum() {
        let slot = MixSlot::new();
        slot.write(&[0.25, -0.5], &[0.0, 1.0]);
        let mut left = [0.0; 4];
        let mut right = [0.0; 4];
        assert_eq!(slot.read(&mut left, &mut right), 2);
        assert_eq!(left[0], 0.25);
        assert_eq!(left[1], -0.5);
        assert_eq!(right[1], 1.0);
    }

    #[test]
    fn tap_slot_roundtrip_is_one_strip() {
        assert_eq!(MIX_SLOT_CAP, omamix_core::params::CUE_FRAME_CAP);
        let taps = TapSlots::new();
        taps.write(1, &[0.2, 0.2], &[-0.2, -0.2]);
        let mut left = [0.0; 4];
        let mut right = [0.0; 4];
        assert_eq!(taps.read(0, &mut left, &mut right), 0);
        assert_eq!(taps.read(1, &mut left, &mut right), 2);
        assert_eq!(left[0], 0.2);
        assert_eq!(right[1], -0.2);
    }

    fn push_ramp(ring: &ListenRing, start: usize, frames: usize, rate: u32) -> usize {
        let mut left = vec![0.0f32; frames];
        let mut right = vec![0.0f32; frames];
        for index in 0..frames {
            let sample = (start + index) as f32;
            left[index] = sample;
            right[index] = sample;
        }
        ring.push(&left, &right, rate);
        start + frames
    }

    fn ramp_is_continuous(samples: &[f32]) -> bool {
        if samples.len() < 8 {
            return false;
        }
        let span = samples[samples.len() - 1] - samples[0];
        let expected = (samples.len() - 1) as f32;
        if expected <= 0.0 || (span - expected).abs() / expected > 0.01 {
            return false;
        }
        samples.windows(2).all(|pair| {
            let step = pair[1] - pair[0];
            step > 0.5 && step < 1.5
        })
    }

    fn legacy_slot_copy(blocks: usize, block: usize, requests: &[usize]) -> Vec<f32> {
        let mut latest = vec![0.0f32; block];
        let mut cursor = 0usize;
        for _ in 0..blocks {
            for sample in &mut latest {
                *sample = cursor as f32;
                cursor += 1;
            }
        }
        let mut out = Vec::new();
        for &request in requests {
            let n = latest.len().min(request);
            out.extend_from_slice(&latest[..n]);
            out.resize(out.len() + request - n, 0.0);
        }
        out
    }

    #[test]
    fn ring_keeps_a_continuous_ramp_across_block_sizes() {
        let ring = ListenRing::new();
        ring.set_stream_rate(48_000);
        let mut cursor = 0usize;
        for _ in 0..4 {
            cursor = push_ramp(&ring, cursor, 512, 48_000);
        }
        let mut got = Vec::new();
        for frames in [1024usize, 256, 480] {
            let mut out = vec![3.0f32; frames * 2];
            let popped = ring.pop_interleaved(&mut out, frames, 1.0);
            assert_eq!(popped.frames, frames);
            assert!(!popped.silence);
            for index in 0..frames {
                got.push(out[index * 2]);
                assert_eq!(out[index * 2], out[index * 2 + 1]);
            }
        }
        assert!(
            ramp_is_continuous(&got),
            "first {} last {} len {}",
            got[0],
            got[got.len() - 1],
            got.len()
        );
        let legacy = legacy_slot_copy(4, 512, &[1024, 256, 480]);
        assert!(
            !ramp_is_continuous(&legacy),
            "old slot copy must fail this ramp"
        );
    }

    #[test]
    fn consumer_asks_for_requested_frames() {
        let ring = ListenRing::new();
        ring.set_stream_rate(48_000);
        let _ = push_ramp(&ring, 0, 300, 48_000);
        let mut out = vec![1.0f32; 1024 * 2];
        let popped = ring.pop_interleaved(&mut out, 1024, 1.0);
        assert_eq!(popped.frames, 1024);
        assert!(popped.silence);
        assert!(popped.below_target);
        assert!(out.iter().all(|sample| *sample == 0.0));
        assert_eq!(ring.fill(), 300);
        assert!(ring.fill() < listen_prefill_frames(1024, 48_000, 48_000) as u32);
        assert_eq!(ring.underruns(), 0);

        let ring = ListenRing::new();
        ring.set_stream_rate(48_000);
        let _ = push_ramp(&ring, 0, 4096, 48_000);
        let mut out = vec![1.0f32; 256 * 2];
        let popped = ring.pop_interleaved(&mut out, 256, 1.0);
        assert_eq!(popped.frames, 256);
        assert!(!popped.silence);
        assert!(out.iter().any(|sample| *sample != 0.0));
        assert!(out.iter().any(|sample| *sample != 1.0));
        let queued = ring.fill();
        assert!(queued > 0, "queued {queued}");
        assert!(queued < 4096);
        assert_eq!(listen_frame_request(1024, 8_000), 1024);
        assert_eq!(listen_frame_request(0, 8_192), 1024);
    }

    #[test]
    fn two_clocks_never_repeat_or_skip() {
        let ring = ListenRing::new();
        let prod = 48_000.0f64;
        let cons = 48_000.0 * (1.0 + 300e-6);
        ring.set_stream_rate(48_000);
        let quantum = 512usize;
        let target = listen_prefill_frames(quantum, 48_000, 48_000);
        let mut produced = 0usize;
        while produced < target + quantum {
            produced = push_ramp(&ring, produced, quantum, 48_000);
        }
        let seconds = 60.0;
        let total = (cons * seconds) as usize;
        let mut consumed = 0usize;
        let mut steps = 0.0f64;
        let mut step_count = 0usize;
        let mut previous = None;
        while consumed < total {
            let wall = consumed as f64 / cons;
            let should = target + quantum + (wall * prod) as usize;
            while produced < should {
                let n = (should - produced).min(quantum);
                produced = push_ramp(&ring, produced, n, 48_000);
            }
            let mut out = vec![0.0f32; quantum * 2];
            let popped = ring.pop_interleaved(&mut out, quantum, 1.0);
            assert!(!popped.silence, "silence at {consumed}");
            for index in 0..quantum {
                let sample = out[index * 2];
                if let Some(prev) = previous {
                    steps += f64::from(sample - prev);
                    step_count += 1;
                }
                previous = Some(sample);
            }
            consumed += quantum;
        }
        assert_eq!(ring.underruns(), 0);
        assert_eq!(ring.overruns(), 0);
        let mean = steps / step_count as f64;
        assert!(
            (mean - 1.0).abs() < 500e-6,
            "pitch error {mean} over {step_count}"
        );
    }

    #[test]
    fn rate_mismatch_is_resampled() {
        let ring = ListenRing::new();
        ring.set_stream_rate(48_000);
        let prod = 44_100u32;
        let block = 256usize;
        let mut input_at = 0usize;
        let mut output = Vec::new();
        let out_total = 48_000usize;
        let target = listen_prefill_frames(block, prod, 48_000);
        while input_at < target + block {
            let mut left = vec![0.0f32; block];
            let mut right = vec![0.0f32; block];
            for index in 0..block {
                let n = (input_at + index) as f32;
                let sample = (n * 1_000.0 / prod as f32 * std::f32::consts::TAU).sin() * 0.5;
                left[index] = sample;
                right[index] = sample;
            }
            ring.push(&left, &right, prod);
            input_at += block;
        }
        while output.len() < out_total {
            let want_in = ((output.len() + block) as f64 * f64::from(prod) / 48_000.0) as usize
                + target
                + block;
            while input_at < want_in {
                let mut left = vec![0.0f32; block];
                let mut right = vec![0.0f32; block];
                for index in 0..block {
                    let n = (input_at + index) as f32;
                    let sample = (n * 1_000.0 / prod as f32 * std::f32::consts::TAU).sin() * 0.5;
                    left[index] = sample;
                    right[index] = sample;
                }
                ring.push(&left, &right, prod);
                input_at += block;
            }
            let mut out = vec![0.0f32; block * 2];
            let popped = ring.pop_interleaved(&mut out, block, 1.0);
            assert!(!popped.silence, "silence at {}", output.len());
            for index in 0..block {
                output.push(out[index * 2]);
            }
        }
        let body = &output[4_800..];
        let hz = positive_hz(body, 48_000.0);
        assert!((hz - 1_000.0).abs() / 1_000.0 < 0.001, "frequency {hz}");
        let got = rms(body);
        let want = 0.5 / std::f32::consts::SQRT_2;
        let db = 20.0 * (got / want).log10();
        assert!(db.abs() < 0.5, "rms db {db} got {got}");
        assert_eq!(ring.underruns(), 0);
    }

    fn positive_hz(samples: &[f32], rate: f32) -> f32 {
        let mut marks = Vec::new();
        for index in 1..samples.len() {
            if samples[index - 1] <= 0.0 && samples[index] > 0.0 {
                let den = samples[index] - samples[index - 1];
                let frac = if den.abs() < 1.0e-12 {
                    0.0
                } else {
                    -samples[index - 1] / den
                };
                marks.push(index as f32 - 1.0 + frac);
            }
        }
        assert!(marks.len() >= 2, "crossings {}", marks.len());
        let mut sum = 0.0f32;
        for pair in marks.windows(2) {
            sum += pair[1] - pair[0];
        }
        let period = sum / (marks.len() - 1) as f32;
        rate / period
    }

    fn rms(samples: &[f32]) -> f32 {
        let energy: f32 = samples.iter().map(|sample| sample * sample).sum();
        (energy / samples.len() as f32).sqrt()
    }

    #[test]
    fn listen_trim_does_not_change_mix_mic() {
        let block = deliver(0.0);
        let loud = deliver(12.0);
        assert_eq!(block.mix_mic, loud.mix_mic);
        assert_eq!(block.monitor, block.mix_mic);
        let gain = db::db_to_linear(12.0);
        for (plain, boosted) in block.mix_mic.iter().zip(loud.monitor.iter()) {
            assert!((boosted - plain * gain).abs() < 1.0e-5);
        }
        assert!(rms(&loud.monitor) > rms(&block.monitor) * 3.0);
    }

    struct Delivered {
        mix_mic: Vec<f32>,
        monitor: Vec<f32>,
    }

    fn deliver(trim_db: f32) -> Delivered {
        let frames = 256usize;
        let count = listen_prefill_frames(frames, 48_000, 48_000);
        let source: Vec<f32> = (0..count)
            .map(|index| (index as f32 * 0.01).sin() * 0.2)
            .collect();
        let mix_mic = source[..frames].to_vec();
        let ring = ListenRing::new();
        ring.set_stream_rate(48_000);
        ring.push(&source, &source, 48_000);
        assert_eq!(source[..frames], mix_mic);
        let mut out = vec![0.0f32; frames * 2];
        let popped = ring.pop_interleaved(&mut out, frames, db::db_to_linear(trim_db));
        assert!(!popped.silence);
        let monitor: Vec<f32> = (0..frames).map(|index| out[index * 2]).collect();
        Delivered { mix_mic, monitor }
    }

    fn push_tone(ring: &ListenRing, start: usize, frames: usize, rate: u32) -> usize {
        let mut left = vec![0.0f32; frames];
        let mut right = vec![0.0f32; frames];
        for index in 0..frames {
            let n = (start + index) as f32;
            let sample = (n * 1_000.0 / rate as f32 * std::f32::consts::TAU).sin() * 0.5;
            left[index] = sample;
            right[index] = sample;
        }
        ring.push(&left, &right, rate);
        start + frames
    }

    #[test]
    fn faster_producer_at_1024_stays_audible() {
        let ring = ListenRing::new();
        ring.set_stream_rate(48_000);
        let mut cursor = 0usize;
        let mut audible = 0usize;
        for _ in 0..30 {
            cursor = push_tone(&ring, cursor, 1024, 96_000);
            let mut out = vec![0.0f32; 512 * 2];
            let popped = ring.pop_interleaved(&mut out, 512, 1.0);
            assert_eq!(popped.frames, 512);
            if !popped.silence && out.iter().any(|sample| sample.abs() > 0.05) {
                audible += 1;
            }
        }
        assert_eq!(ring.underruns(), 0, "underruns {}", ring.underruns());
        assert!(audible > 0, "audible {audible} fill {}", ring.fill());
        assert!(ring.fill() > 0, "fill {}", ring.fill());
    }

    fn lockstep_stays_audible(prod: u32, cons: u32, quantum: usize) {
        let ring = ListenRing::new();
        ring.set_stream_rate(cons);
        let ratio = f64::from(prod) / f64::from(cons);
        let step = ((quantum as f64) * ratio).ceil().max(1.0) as usize;
        let mut cursor = 0usize;
        let mut audible = 0usize;
        for _ in 0..40 {
            cursor = push_tone(&ring, cursor, step, prod);
            let mut out = vec![0.0f32; quantum * 2];
            let popped = ring.pop_interleaved(&mut out, quantum, 1.0);
            assert_eq!(popped.frames, quantum);
            if !popped.silence && out.iter().any(|sample| sample.abs() > 0.05) {
                audible += 1;
            }
        }
        assert_eq!(
            ring.underruns(),
            0,
            "underruns {} at {prod}->{cons} q {quantum}",
            ring.underruns()
        );
        assert!(
            audible > 0,
            "audible {audible} at {prod}->{cons} q {quantum}"
        );
    }

    #[test]
    fn lockstep_rates_stay_audible() {
        lockstep_stays_audible(44_100, 48_000, 512);
        lockstep_stays_audible(48_000, 44_100, 512);
        lockstep_stays_audible(48_000, 96_000, 512);
        lockstep_stays_audible(48_000, 48_000, 512);
        lockstep_stays_audible(96_000, 48_000, 512);
        lockstep_stays_audible(96_000, 48_000, 1024);
    }
}
