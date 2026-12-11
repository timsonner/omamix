//! Master recording tap, WAV writer, and file names.
//!
//! [`RecordTap::push`] loads one atomic and returns while recording is off,
//! so an idle mix does not touch the ring. The writer thread is the only
//! consumer. This module does not start that thread and does not open a
//! directory. Names are UTC because the standard library has no local zone.

use std::ffi::OsStr;
use std::io::{self, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use crate::scope::{self, ScopeConsumer, ScopeProducer, ScopeWatch};

/// Frames in the record ring. About 2.7 s at 48 kHz.
pub const RECORD_RING_FRAMES: usize = 131_072;

/// Largest data chunk, in bytes. RIFF sizes are `u32`.
pub const DATA_BYTE_LIMIT: u64 = 4_000_000_000;

const POP_FRAMES: usize = 4096;
const HEADER_LEN: usize = 58;

/// What the levels frame and the Master panel copy out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum RecordState {
    Idle = 0,
    Recording = 1,
    Finishing = 2,
    Failed = 3,
}

impl RecordState {
    pub fn token(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Recording => "recording",
            Self::Finishing => "finishing",
            Self::Failed => "failed",
        }
    }

    pub fn parse(text: &str) -> Self {
        match text {
            "recording" => Self::Recording,
            "finishing" => Self::Finishing,
            "failed" => Self::Failed,
            _ => Self::Idle,
        }
    }

    fn from_u8(value: u8) -> Self {
        match value {
            1 => Self::Recording,
            2 => Self::Finishing,
            3 => Self::Failed,
            _ => Self::Idle,
        }
    }
}

/// Plain snapshot for the UI and the levels frame.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecordStatus {
    pub state: RecordState,
    pub frames: u64,
    pub rate: u32,
    pub dropped: u64,
    pub path: String,
    pub message: String,
}

impl RecordStatus {
    pub fn idle() -> Self {
        Self {
            state: RecordState::Idle,
            frames: 0,
            rate: 0,
            dropped: 0,
            path: String::new(),
            message: String::new(),
        }
    }
}

impl Default for RecordStatus {
    fn default() -> Self {
        Self::idle()
    }
}

/// Counters shared by the loop thread and the writer thread.
///
/// `message` and `path` are mutexes because they are strings. The audio
/// callback does not lock them. It only loads the tap's armed flag.
pub struct RecordShared {
    state: AtomicU8,
    frames: AtomicU64,
    stop: AtomicBool,
    rate: AtomicU32,
    message: Mutex<String>,
    path: Mutex<String>,
}

impl RecordShared {
    pub fn new() -> Self {
        Self {
            state: AtomicU8::new(RecordState::Idle as u8),
            frames: AtomicU64::new(0),
            stop: AtomicBool::new(false),
            rate: AtomicU32::new(0),
            message: Mutex::new(String::new()),
            path: Mutex::new(String::new()),
        }
    }

    pub fn state(&self) -> RecordState {
        RecordState::from_u8(self.state.load(Ordering::Acquire))
    }

    pub fn set_state(&self, state: RecordState) {
        self.state.store(state as u8, Ordering::Release);
    }

    /// `Recording` becomes `Finishing`. Any other state is left alone.
    pub fn mark_finishing(&self) {
        let _ = self.state.compare_exchange(
            RecordState::Recording as u8,
            RecordState::Finishing as u8,
            Ordering::AcqRel,
            Ordering::Acquire,
        );
    }

    /// `Recording` or `Finishing` becomes `Idle`. `Failed` stays.
    pub fn mark_idle(&self) {
        loop {
            let current = self.state.load(Ordering::Acquire);
            if current != RecordState::Recording as u8 && current != RecordState::Finishing as u8 {
                return;
            }
            if self
                .state
                .compare_exchange(
                    current,
                    RecordState::Idle as u8,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                )
                .is_ok()
            {
                return;
            }
        }
    }

    pub fn frames(&self) -> u64 {
        self.frames.load(Ordering::Relaxed)
    }

    pub fn set_frames(&self, frames: u64) {
        self.frames.store(frames, Ordering::Relaxed);
    }

    pub fn rate(&self) -> u32 {
        self.rate.load(Ordering::Relaxed)
    }

    pub fn set_rate(&self, rate: u32) {
        self.rate.store(rate, Ordering::Relaxed);
    }

    pub fn request_stop(&self) {
        self.stop.store(true, Ordering::Release);
    }

    pub fn clear_stop(&self) {
        self.stop.store(false, Ordering::Release);
    }

    pub fn stop_requested(&self) -> bool {
        self.stop.load(Ordering::Acquire)
    }

    pub fn set_message(&self, message: &str) {
        *lock_string(&self.message) = single_line(message);
    }

    pub fn message(&self) -> String {
        lock_string(&self.message).clone()
    }

    pub fn set_path(&self, path: &str) {
        *lock_string(&self.path) = single_line(path);
    }

    pub fn path(&self) -> String {
        lock_string(&self.path).clone()
    }

    pub fn fail(&self, message: &str) {
        self.set_message(message);
        self.set_state(RecordState::Failed);
    }
}

impl Default for RecordShared {
    fn default() -> Self {
        Self::new()
    }
}

fn lock_string(mutex: &Mutex<String>) -> std::sync::MutexGuard<'_, String> {
    mutex.lock().unwrap_or_else(|err| err.into_inner())
}

/// Replace ASCII and Unicode controls so a path or message stays one line.
pub fn single_line(text: &str) -> String {
    text.chars()
        .map(|ch| if ch.is_control() { '?' } else { ch })
        .collect()
}

/// Producer side of the record ring. The data loop is the only caller of [`Self::push`].
pub struct RecordTap {
    producer: ScopeProducer,
    armed: Arc<AtomicBool>,
}

/// Consumer side. The recorder owns this and moves it onto the writer thread.
pub struct RecordReader {
    pub consumer: ScopeConsumer,
    pub watch: ScopeWatch,
    pub armed: Arc<AtomicBool>,
}

/// One producer and one reader. The ring is allocated here, not in `push`.
pub fn open_tap() -> (RecordTap, RecordReader) {
    open_with(RECORD_RING_FRAMES)
}

pub fn open_with(frames: usize) -> (RecordTap, RecordReader) {
    let (producer, consumer, watch) = scope::split(frames);
    let armed = Arc::new(AtomicBool::new(false));
    (
        RecordTap {
            producer,
            armed: Arc::clone(&armed),
        },
        RecordReader {
            consumer,
            watch,
            armed,
        },
    )
}

impl RecordTap {
    pub fn capacity(&self) -> usize {
        self.producer.capacity()
    }

    /// Push stereo frames when armed. Idle returns before the ring.
    pub fn push(&mut self, left: &[f32], right: &[f32]) {
        if !self.armed.load(Ordering::Relaxed) {
            return;
        }
        let _ = self.producer.push(left, right);
    }
}

/// 58-byte WAV header: IEEE float, stereo, format tag 3, with a `fact` chunk.
pub fn wav_header(rate: u32, data_bytes: u64, frames: u64) -> [u8; HEADER_LEN] {
    let mut header = [0u8; HEADER_LEN];
    header[0..4].copy_from_slice(b"RIFF");
    header[4..8].copy_from_slice(&riff_size(data_bytes).to_le_bytes());
    header[8..12].copy_from_slice(b"WAVE");
    header[12..16].copy_from_slice(b"fmt ");
    header[16..20].copy_from_slice(&18u32.to_le_bytes());
    header[20..22].copy_from_slice(&3u16.to_le_bytes());
    header[22..24].copy_from_slice(&2u16.to_le_bytes());
    header[24..28].copy_from_slice(&rate.to_le_bytes());
    header[28..32].copy_from_slice(&rate.saturating_mul(8).to_le_bytes());
    header[32..34].copy_from_slice(&8u16.to_le_bytes());
    header[34..36].copy_from_slice(&32u16.to_le_bytes());
    header[36..38].copy_from_slice(&0u16.to_le_bytes());
    header[38..42].copy_from_slice(b"fact");
    header[42..46].copy_from_slice(&4u32.to_le_bytes());
    header[46..50].copy_from_slice(&frames_u32(frames).to_le_bytes());
    header[50..54].copy_from_slice(b"data");
    header[54..58].copy_from_slice(&data_size(data_bytes).to_le_bytes());
    header
}

fn riff_size(data_bytes: u64) -> u32 {
    u32::try_from(50u64.saturating_add(data_bytes)).unwrap_or(u32::MAX)
}

fn data_size(data_bytes: u64) -> u32 {
    u32::try_from(data_bytes).unwrap_or(u32::MAX)
}

fn frames_u32(frames: u64) -> u32 {
    u32::try_from(frames).unwrap_or(u32::MAX)
}

/// Patch the RIFF size, the fact frame count, and the data size.
pub fn patch_sizes(out: &mut (impl Write + Seek), data_bytes: u64, frames: u64) -> io::Result<()> {
    out.seek(SeekFrom::Start(4))?;
    out.write_all(&riff_size(data_bytes).to_le_bytes())?;
    out.seek(SeekFrom::Start(46))?;
    out.write_all(&frames_u32(frames).to_le_bytes())?;
    out.seek(SeekFrom::Start(54))?;
    out.write_all(&data_size(data_bytes).to_le_bytes())?;
    Ok(())
}

fn encode_frames(left: &[f32], right: &[f32], out: &mut Vec<u8>) {
    let count = left.len().min(right.len());
    out.clear();
    out.reserve(count.saturating_mul(8));
    for index in 0..count {
        out.extend_from_slice(&left[index].to_le_bytes());
        out.extend_from_slice(&right[index].to_le_bytes());
    }
}

/// What [`run_writer`] reports after the header is patched.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RecordSummary {
    pub frames: u64,
    pub data_bytes: u64,
}

/// Borrowed knobs for one writer run. `data_limit` is [`DATA_BYTE_LIMIT`] in production.
pub struct WriterControl<'a> {
    pub shared: &'a RecordShared,
    pub rate_now: &'a AtomicU32,
    pub armed: &'a AtomicBool,
    pub data_limit: u64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum StopKind {
    Stop,
    Limit,
    Rate,
}

enum Step {
    Wrote,
    Limit,
    Err(io::Error),
}

struct Progress {
    data_bytes: u64,
    frames: u64,
}

/// Drain `consumer` into `out` until stop, the size cap, a rate change, or a write error.
///
/// The caller writes the header first and leaves the cursor after it.
/// `sync_all` is the caller's job when `out` is a file.
pub fn run_writer<W: Write + Seek>(
    consumer: &mut ScopeConsumer,
    out: &mut W,
    rate: u32,
    ctl: &WriterControl<'_>,
) -> io::Result<RecordSummary> {
    let mut left = vec![0.0f32; POP_FRAMES];
    let mut right = vec![0.0f32; POP_FRAMES];
    let mut scratch = Vec::with_capacity(POP_FRAMES * 8);
    let mut progress = Progress {
        data_bytes: 0,
        frames: 0,
    };
    let kind = loop {
        let count = consumer.pop(&mut left, &mut right);
        if count > 0 {
            match write_chunk(
                out,
                &left[..count],
                &right[..count],
                &mut scratch,
                &mut progress,
                ctl.data_limit,
            ) {
                Step::Wrote => {
                    ctl.shared.set_frames(progress.frames);
                    continue;
                }
                Step::Limit => break StopKind::Limit,
                Step::Err(err) => return Err(fail_write(ctl, out, &progress, err)),
            }
        }
        if ctl.rate_now.load(Ordering::Acquire) != rate {
            break StopKind::Rate;
        }
        if ctl.shared.stop_requested() {
            break StopKind::Stop;
        }
        thread::sleep(Duration::from_millis(10));
    };
    ctl.armed.store(false, Ordering::Release);
    let kind = if kind == StopKind::Limit {
        kind
    } else {
        let mut kind = kind;
        loop {
            let count = consumer.pop(&mut left, &mut right);
            if count == 0 {
                break;
            }
            match write_chunk(
                out,
                &left[..count],
                &right[..count],
                &mut scratch,
                &mut progress,
                ctl.data_limit,
            ) {
                Step::Wrote => ctl.shared.set_frames(progress.frames),
                Step::Limit => {
                    kind = StopKind::Limit;
                    break;
                }
                Step::Err(err) => return Err(fail_write(ctl, out, &progress, err)),
            }
        }
        kind
    };
    finish(out, &progress, ctl, kind)
}

fn finish<W: Write + Seek>(
    out: &mut W,
    progress: &Progress,
    ctl: &WriterControl<'_>,
    kind: StopKind,
) -> io::Result<RecordSummary> {
    if let Err(err) = patch_sizes(out, progress.data_bytes, progress.frames) {
        ctl.shared.fail(&err.to_string());
        return Err(err);
    }
    if let Err(err) = out.flush() {
        ctl.shared.fail(&err.to_string());
        return Err(err);
    }
    ctl.shared.set_frames(progress.frames);
    match kind {
        StopKind::Limit => {
            ctl.shared.set_message("stopped: size limit");
            ctl.shared.mark_idle();
        }
        StopKind::Rate => {
            ctl.shared.set_message("rate changed");
            ctl.shared.set_state(RecordState::Failed);
        }
        StopKind::Stop => ctl.shared.mark_idle(),
    }
    Ok(RecordSummary {
        frames: progress.frames,
        data_bytes: progress.data_bytes,
    })
}

fn fail_write<W: Write + Seek>(
    ctl: &WriterControl<'_>,
    out: &mut W,
    progress: &Progress,
    err: io::Error,
) -> io::Error {
    ctl.armed.store(false, Ordering::Release);
    ctl.shared.fail(&err.to_string());
    let _ = patch_sizes(out, progress.data_bytes, progress.frames);
    let _ = out.flush();
    err
}

fn write_chunk<W: Write>(
    out: &mut W,
    left: &[f32],
    right: &[f32],
    scratch: &mut Vec<u8>,
    progress: &mut Progress,
    limit: u64,
) -> Step {
    let room = limit.saturating_sub(progress.data_bytes);
    let max_frames = usize::try_from(room / 8).unwrap_or(usize::MAX);
    let take = left.len().min(right.len()).min(max_frames);
    if take == 0 {
        return Step::Limit;
    }
    encode_frames(&left[..take], &right[..take], scratch);
    if let Err(err) = out.write_all(scratch) {
        return Step::Err(err);
    }
    progress.data_bytes = progress
        .data_bytes
        .saturating_add((take as u64).saturating_mul(8));
    progress.frames = progress.frames.saturating_add(take as u64);
    if take < left.len().min(right.len()) || progress.data_bytes >= limit {
        Step::Limit
    } else {
        Step::Wrote
    }
}

/// `XDG_MUSIC_DIR/omamix` when that value is absolute, otherwise `HOME/Recordings/omamix`.
pub fn record_dir_from(xdg_music: Option<&OsStr>, home: Option<&OsStr>) -> Option<PathBuf> {
    if let Some(dir) = absolute_clean(xdg_music) {
        return Some(PathBuf::from(dir).join("omamix"));
    }
    if let Some(dir) = absolute_clean(home) {
        return Some(PathBuf::from(dir).join("Recordings").join("omamix"));
    }
    None
}

/// Resolve the recordings folder from the process environment. Nothing is created.
pub fn record_dir() -> Option<PathBuf> {
    record_dir_from(
        std::env::var_os("XDG_MUSIC_DIR").as_deref(),
        std::env::var_os("HOME").as_deref(),
    )
}

fn absolute_clean(value: Option<&OsStr>) -> Option<&OsStr> {
    let value = value?;
    if value.is_empty() || has_control_os(value) || !Path::new(value).is_absolute() {
        return None;
    }
    Some(value)
}

fn has_control_os(value: &OsStr) -> bool {
    value
        .as_encoded_bytes()
        .iter()
        .any(|byte| byte.is_ascii_control())
}

/// UTC calendar fields from seconds since 1970-01-01. The clock is integer days.
pub fn civil_from_unix(secs: u64) -> (i32, u32, u32, u32, u32, u32) {
    let days = (secs / 86_400) as i64;
    let tod = (secs % 86_400) as u32;
    let hour = tod / 3_600;
    let minute = (tod % 3_600) / 60;
    let second = tod % 60;
    let (year, month, day) = civil_from_days(days);
    (year, month, day, hour, minute, second)
}

fn civil_from_days(days: i64) -> (i32, u32, u32) {
    let z = days + 719_468;
    let era = (if z >= 0 { z } else { z - 146_096 }) / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { year + 1 } else { year };
    (year as i32, month as u32, day as u32)
}

/// `omamix-YYYYMMDD-HHMMSS.wav` in UTC.
pub fn file_name(secs: u64) -> String {
    let (year, month, day, hour, minute, second) = civil_from_unix(secs);
    format!("omamix-{year:04}{month:02}{day:02}-{hour:02}{minute:02}{second:02}.wav")
}

/// The base name, then `-2` through `-99`. An existing file is never truncated.
pub fn recording_file_names(secs: u64) -> Vec<String> {
    let stem = file_name(secs);
    let stem = stem.trim_end_matches(".wav");
    let mut names = Vec::with_capacity(99);
    names.push(format!("{stem}.wav"));
    for index in 2..=99 {
        names.push(format!("{stem}-{index}.wav"));
    }
    names
}

#[cfg(test)]
mod tests {
    use std::io::{Cursor, Seek, Write};
    use std::sync::atomic::{AtomicU32, Ordering};

    use super::*;

    fn u32_at(bytes: &[u8], offset: usize) -> u32 {
        u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap())
    }

    fn u16_at(bytes: &[u8], offset: usize) -> u16 {
        u16::from_le_bytes(bytes[offset..offset + 2].try_into().unwrap())
    }

    fn header_cursor(rate: u32) -> Cursor<Vec<u8>> {
        let mut out = Cursor::new(Vec::new());
        out.write_all(&wav_header(rate, 0, 0)).unwrap();
        out
    }

    fn parse_pairs(bytes: &[u8]) -> Vec<(u32, u32)> {
        let mut pairs = Vec::new();
        let mut offset = HEADER_LEN;
        while offset + 8 <= bytes.len() {
            let left = u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap());
            let right = u32::from_le_bytes(bytes[offset + 4..offset + 8].try_into().unwrap());
            pairs.push((left, right));
            offset += 8;
        }
        pairs
    }

    #[test]
    fn wav_header_layout() {
        let header = wav_header(48_000, 0, 0);
        assert_eq!(header.len(), 58);
        assert_eq!(&header[0..4], b"RIFF");
        assert_eq!(&header[8..12], b"WAVE");
        assert_eq!(&header[12..16], b"fmt ");
        assert_eq!(u32_at(&header, 16), 18);
        assert_eq!(u16_at(&header, 20), 3);
        assert_eq!(u16_at(&header, 22), 2);
        assert_eq!(u32_at(&header, 24), 48_000);
        assert_eq!(u32_at(&header, 28), 48_000 * 8);
        assert_eq!(u16_at(&header, 32), 8);
        assert_eq!(u16_at(&header, 34), 32);
        assert_eq!(u16_at(&header, 36), 0);
        assert_eq!(&header[38..42], b"fact");
        assert_eq!(u32_at(&header, 42), 4);
        assert_eq!(&header[50..54], b"data");
    }

    #[test]
    fn patch_sizes_sets_riff_data_and_fact() {
        let frames = 4u64;
        let mut out = header_cursor(44_100);
        let payload = vec![0u8; (frames * 8) as usize];
        out.write_all(&payload).unwrap();
        patch_sizes(&mut out, frames * 8, frames).unwrap();
        let bytes = out.into_inner();
        assert_eq!(bytes.len(), 58 + (frames * 8) as usize);
        assert_eq!(u32_at(&bytes, 4), 50 + (frames * 8) as u32);
        assert_eq!(u32_at(&bytes, 54), (frames * 8) as u32);
        assert_eq!(u32_at(&bytes, 46), frames as u32);
    }

    fn push_ramp(tap: &mut RecordTap, armed: &AtomicBool, samples: &[f32]) {
        armed.store(true, Ordering::Release);
        tap.push(samples, samples);
    }

    #[test]
    fn run_writer_round_trip() {
        let (mut tap, mut reader) = open_with(256);
        let mut samples = Vec::new();
        for chunk in [3usize, 5, 9] {
            let start = samples.len();
            let block: Vec<f32> = (0..chunk)
                .map(|index| (start + index) as f32 * 0.01)
                .collect();
            push_ramp(&mut tap, &reader.armed, &block);
            samples.extend(block);
        }
        let shared = RecordShared::new();
        shared.request_stop();
        let rate_now = AtomicU32::new(48_000);
        let mut out = header_cursor(48_000);
        let ctl = WriterControl {
            shared: &shared,
            rate_now: &rate_now,
            armed: &reader.armed,
            data_limit: DATA_BYTE_LIMIT,
        };
        let summary = run_writer(&mut reader.consumer, &mut out, 48_000, &ctl).unwrap();
        assert_eq!(summary.frames, samples.len() as u64);
        assert_eq!(shared.state(), RecordState::Idle);
        let bytes = out.into_inner();
        let pairs = parse_pairs(&bytes);
        assert_eq!(pairs.len(), samples.len());
        for (index, sample) in samples.iter().enumerate() {
            assert_eq!(pairs[index].0, sample.to_bits());
            assert_eq!(pairs[index].1, sample.to_bits());
        }
    }

    #[test]
    fn ring_overflow_counts_drops() {
        let (mut tap, mut reader) = open_with(8);
        let capacity = tap.capacity();
        assert_eq!(capacity, 8);
        reader.armed.store(true, Ordering::Release);
        let count = capacity + 12;
        let left: Vec<f32> = (0..count).map(|index| index as f32).collect();
        tap.push(&left, &left);
        assert_eq!(reader.watch.dropped_frames(), (count - capacity) as u64);
        let shared = RecordShared::new();
        shared.request_stop();
        let rate_now = AtomicU32::new(48_000);
        let mut out = header_cursor(48_000);
        let ctl = WriterControl {
            shared: &shared,
            rate_now: &rate_now,
            armed: &reader.armed,
            data_limit: DATA_BYTE_LIMIT,
        };
        let summary = run_writer(&mut reader.consumer, &mut out, 48_000, &ctl).unwrap();
        assert_eq!(summary.frames, capacity as u64);
        let bytes = out.into_inner();
        assert_eq!(bytes.len(), 58 + capacity * 8);
        assert_eq!(u32_at(&bytes, 46), capacity as u32);
        assert_eq!(u32_at(&bytes, 54), (capacity * 8) as u32);
        let pairs = parse_pairs(&bytes);
        assert_eq!(pairs[0].0, 0.0f32.to_bits());
        assert_eq!(pairs[capacity - 1].0, ((capacity - 1) as f32).to_bits());
    }

    struct BudgetWriter {
        inner: Cursor<Vec<u8>>,
        left: usize,
    }

    impl Write for BudgetWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            if self.left == 0 {
                return Err(io::Error::new(io::ErrorKind::WriteZero, "disk full"));
            }
            let count = buf.len().min(self.left);
            self.inner.write_all(&buf[..count])?;
            self.left -= count;
            if count < buf.len() {
                return Err(io::Error::new(io::ErrorKind::WriteZero, "disk full"));
            }
            Ok(count)
        }

        fn flush(&mut self) -> io::Result<()> {
            self.inner.flush()
        }
    }

    impl Seek for BudgetWriter {
        fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
            self.inner.seek(pos)
        }
    }

    #[test]
    fn write_error_sets_failed_and_disarms() {
        let (mut tap, mut reader) = open_with(64);
        reader.armed.store(true, Ordering::Release);
        let block = [0.25f32; 8];
        tap.push(&block, &block);
        let shared = RecordShared::new();
        shared.request_stop();
        let rate_now = AtomicU32::new(48_000);
        let mut out = BudgetWriter {
            inner: header_cursor(48_000),
            left: usize::MAX,
        };
        out.left = 8;
        let ctl = WriterControl {
            shared: &shared,
            rate_now: &rate_now,
            armed: &reader.armed,
            data_limit: DATA_BYTE_LIMIT,
        };
        let err = run_writer(&mut reader.consumer, &mut out, 48_000, &ctl).unwrap_err();
        assert!(err.to_string().contains("disk full"));
        assert_eq!(shared.state(), RecordState::Failed);
        assert!(shared.message().contains("disk full"));
        assert!(!reader.armed.load(Ordering::Relaxed));
        let before = reader.watch.dropped_frames();
        let big = vec![0.5f32; 100_000];
        tap.push(&big, &big);
        assert_eq!(reader.watch.dropped_frames(), before);
    }

    #[test]
    fn stop_flag_drains_then_finalizes() {
        let (mut tap, mut reader) = open_with(64);
        let block: Vec<f32> = (0..10).map(|index| index as f32).collect();
        push_ramp(&mut tap, &reader.armed, &block);
        let shared = RecordShared::new();
        shared.request_stop();
        let rate_now = AtomicU32::new(48_000);
        let mut out = header_cursor(48_000);
        let ctl = WriterControl {
            shared: &shared,
            rate_now: &rate_now,
            armed: &reader.armed,
            data_limit: DATA_BYTE_LIMIT,
        };
        let summary = run_writer(&mut reader.consumer, &mut out, 48_000, &ctl).unwrap();
        assert_eq!(summary.frames, 10);
        let bytes = out.into_inner();
        assert_eq!(bytes.len(), 58 + 80);
        assert_eq!(u32_at(&bytes, 4), 50 + 80);
        assert_eq!(u32_at(&bytes, 46), 10);
        assert_eq!(u32_at(&bytes, 54), 80);
        assert_eq!(parse_pairs(&bytes).len(), 10);
        assert_eq!(shared.state(), RecordState::Idle);
    }

    #[test]
    fn size_limit_finalizes() {
        let (mut tap, mut reader) = open_with(64);
        let block: Vec<f32> = (0..10).map(|index| index as f32 + 1.0).collect();
        push_ramp(&mut tap, &reader.armed, &block);
        let shared = RecordShared::new();
        let rate_now = AtomicU32::new(48_000);
        let mut out = header_cursor(48_000);
        let ctl = WriterControl {
            shared: &shared,
            rate_now: &rate_now,
            armed: &reader.armed,
            data_limit: 24,
        };
        let summary = run_writer(&mut reader.consumer, &mut out, 48_000, &ctl).unwrap();
        assert_eq!(summary.frames, 3);
        assert_eq!(summary.data_bytes, 24);
        assert_eq!(shared.state(), RecordState::Idle);
        assert_eq!(shared.message(), "stopped: size limit");
        let bytes = out.into_inner();
        assert_eq!(bytes.len(), 58 + 24);
        assert_eq!(u32_at(&bytes, 4), 50 + 24);
        assert_eq!(u32_at(&bytes, 46), 3);
        assert_eq!(u32_at(&bytes, 54), 24);
    }

    #[test]
    fn nonfinite_sample_is_zero() {
        let (mut tap, mut reader) = open_with(16);
        let block = [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, 0.25];
        push_ramp(&mut tap, &reader.armed, &block);
        let shared = RecordShared::new();
        shared.request_stop();
        let rate_now = AtomicU32::new(48_000);
        let mut out = header_cursor(48_000);
        let ctl = WriterControl {
            shared: &shared,
            rate_now: &rate_now,
            armed: &reader.armed,
            data_limit: DATA_BYTE_LIMIT,
        };
        run_writer(&mut reader.consumer, &mut out, 48_000, &ctl).unwrap();
        let pairs = parse_pairs(&out.into_inner());
        assert_eq!(pairs.len(), 4);
        assert_eq!(pairs[0].0, 0.0f32.to_bits());
        assert_eq!(pairs[1].0, 0.0f32.to_bits());
        assert_eq!(pairs[2].0, 0.0f32.to_bits());
        assert_eq!(pairs[3].0, 0.25f32.to_bits());
        assert_eq!(pairs[3].1, 0.25f32.to_bits());
    }

    #[test]
    fn record_dir_from_cases() {
        let root = std::env::temp_dir();
        let music = root.join("music-dir");
        let house = root.join("house");
        assert_eq!(
            record_dir_from(Some(music.as_os_str()), Some(house.as_os_str())),
            Some(music.join("omamix"))
        );
        assert_eq!(
            record_dir_from(Some(OsStr::new("")), Some(house.as_os_str())),
            Some(house.join("Recordings").join("omamix"))
        );
        assert_eq!(
            record_dir_from(Some(OsStr::new("relative/music")), Some(house.as_os_str())),
            Some(house.join("Recordings").join("omamix"))
        );
        assert_eq!(
            record_dir_from(Some(OsStr::new("relative/music")), None),
            None
        );
        assert_eq!(
            record_dir_from(None, Some(house.as_os_str())),
            Some(house.join("Recordings").join("omamix"))
        );
        assert_eq!(record_dir_from(None, None), None);
        let mut bad = music.as_os_str().to_os_string();
        bad.push("\n");
        assert_eq!(record_dir_from(Some(bad.as_os_str()), None), None);
    }

    #[test]
    fn civil_from_unix_known_values() {
        assert_eq!(civil_from_unix(0), (1970, 1, 1, 0, 0, 0));
        assert_eq!(civil_from_unix(951_782_400), (2000, 2, 29, 0, 0, 0));
        assert_eq!(civil_from_unix(946_684_799), (1999, 12, 31, 23, 59, 59));
        assert_eq!(civil_from_unix(946_684_800), (2000, 1, 1, 0, 0, 0));
        assert_eq!(civil_from_unix(4_107_456_000), (2100, 2, 28, 0, 0, 0));
        assert_eq!(civil_from_unix(4_107_542_400), (2100, 3, 1, 0, 0, 0));
    }

    #[test]
    fn file_name_format() {
        assert_eq!(file_name(0), "omamix-19700101-000000.wav");
        assert_eq!(file_name(951_782_400), "omamix-20000229-000000.wav");
        let names = recording_file_names(0);
        assert_eq!(names[0], "omamix-19700101-000000.wav");
        assert_eq!(names[1], "omamix-19700101-000000-2.wav");
        assert_eq!(names.last().unwrap(), "omamix-19700101-000000-99.wav");
        assert_eq!(names.len(), 99);
        assert!(file_name(946_684_799).ends_with(".wav"));
        assert_eq!(file_name(946_684_799), "omamix-19991231-235959.wav");
    }

    #[test]
    fn record_tap_idle_does_nothing_and_allocates_nothing() {
        let (mut tap, mut reader) = open_with(64);
        let left = [0.25f32; 32];
        let right = left;
        crate::test_alloc::arm();
        tap.push(&left, &right);
        let allocations = crate::test_alloc::disarm();
        assert_eq!(allocations, 0);
        let mut out_l = [1.0f32; 32];
        let mut out_r = [1.0f32; 32];
        assert_eq!(reader.consumer.pop(&mut out_l, &mut out_r), 0);
        assert_eq!(out_l, [1.0; 32]);
        assert!(!reader.armed.load(Ordering::Relaxed));
    }

    #[test]
    fn record_tap_armed_push_allocates_nothing() {
        let (mut tap, mut reader) = open_with(64);
        reader.armed.store(true, Ordering::Release);
        let left = [0.5f32; 16];
        let right = left;
        crate::test_alloc::arm();
        tap.push(&left, &right);
        let allocations = crate::test_alloc::disarm();
        assert_eq!(allocations, 0);
        let mut out_l = [0.0f32; 16];
        let mut out_r = [0.0f32; 16];
        assert_eq!(reader.consumer.pop(&mut out_l, &mut out_r), 16);
        assert_eq!(out_l, left);
        assert_eq!(out_r, right);
    }

    #[test]
    fn single_line_replaces_controls() {
        assert_eq!(single_line("a\nb\u{1}c"), "a?b?c");
    }
}
