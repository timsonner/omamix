use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use omamix_core::loudness::{LoudnessReader, LoudnessReading};
use omamix_core::params::STRIP_SLOT_COUNT;
use omamix_core::scope::SCOPE_FRAMES;

pub const SCOPE_SNAPSHOT_POINTS: usize = 1024;

pub trait ScopeFeed: Send + Sync {
    fn sample_rate(&self) -> u32;
    fn pop_master(&self, left: &mut [f32], right: &mut [f32]) -> usize;
    fn pop_strip(&self, slot: u16, left: &mut [f32], right: &mut [f32]) -> usize;
    fn discard_master(&self);
    fn discard_strips(&self);
    fn discard_strip(&self, slot: u16);
}

pub struct DisplayAsk {
    pub lufs: bool,
    pub scope: bool,
    pub strips: Vec<u64>,
}

impl DisplayAsk {
    pub fn off() -> Self {
        Self {
            lufs: false,
            scope: false,
            strips: Vec::new(),
        }
    }

    pub fn wants(&self) -> bool {
        self.lufs || self.scope
    }
}

impl Clone for DisplayAsk {
    fn clone(&self) -> Self {
        Self {
            lufs: self.lufs,
            scope: self.scope,
            strips: self.strips.clone(),
        }
    }
}

pub struct DisplaySnap {
    pub momentary: f32,
    pub short_term: f32,
    pub integrated: Option<f32>,
    pub peak: f32,
    pub master_l: Vec<f32>,
    pub master_r: Vec<f32>,
    pub strips: Vec<(u64, Vec<f32>, Vec<f32>)>,
}

impl DisplaySnap {
    fn silence() -> Self {
        let reading = LoudnessReading::silence();
        Self {
            momentary: reading.momentary_lufs,
            short_term: reading.short_term_lufs,
            integrated: reading.integrated_lufs,
            peak: reading.peak_db,
            master_l: Vec::new(),
            master_r: Vec::new(),
            strips: Vec::new(),
        }
    }
}

impl Clone for DisplaySnap {
    fn clone(&self) -> Self {
        Self {
            momentary: self.momentary,
            short_term: self.short_term,
            integrated: self.integrated,
            peak: self.peak,
            master_l: self.master_l.clone(),
            master_r: self.master_r.clone(),
            strips: self.strips.clone(),
        }
    }
}

pub struct Displays {
    asks: Mutex<HashMap<u64, DisplayAsk>>,
    feed: Mutex<Option<Arc<dyn ScopeFeed>>>,
    slots: Mutex<Vec<(u64, u16)>>,
    snap: Mutex<DisplaySnap>,
    stop: AtomicBool,
    reset_integrated: AtomicBool,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl Displays {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            asks: Mutex::new(HashMap::new()),
            feed: Mutex::new(None),
            slots: Mutex::new(Vec::new()),
            snap: Mutex::new(DisplaySnap::silence()),
            stop: AtomicBool::new(false),
            reset_integrated: AtomicBool::new(false),
            thread: Mutex::new(None),
        })
    }

    pub fn attach_feed(&self, feed: Arc<dyn ScopeFeed>) {
        *lock(&self.feed) = Some(feed);
    }

    pub fn set_slots(&self, slots: Vec<(u64, u16)>) {
        *lock(&self.slots) = slots;
    }

    pub fn snap(&self) -> DisplaySnap {
        lock(&self.snap).clone()
    }

    pub fn set_ask(self: &Arc<Self>, id: u64, ask: DisplayAsk) {
        {
            let mut asks = lock(&self.asks);
            if ask.wants() {
                asks.insert(id, ask);
            } else {
                asks.remove(&id);
            }
        }
        self.sync_thread();
    }

    pub fn clear_ask(self: &Arc<Self>, id: u64) {
        self.set_ask(id, DisplayAsk::off());
    }

    pub fn consumer_running(&self) -> bool {
        lock(&self.thread)
            .as_ref()
            .is_some_and(|handle| !handle.is_finished())
    }

    pub fn request_integrated_reset(&self) {
        self.reset_integrated.store(true, Ordering::Relaxed);
    }

    pub fn discard_if_idle(&self) {
        if self.consumer_running() {
            return;
        }
        let feed = lock(&self.feed).clone();
        if let Some(feed) = feed {
            feed.discard_master();
            feed.discard_strips();
        }
    }

    fn sync_thread(self: &Arc<Self>) {
        let any = lock(&self.asks).values().any(DisplayAsk::wants);
        let mut slot = lock(&self.thread);
        if any {
            if slot.as_ref().is_some_and(|handle| handle.is_finished())
                && let Some(handle) = slot.take()
            {
                let _ = handle.join();
            }
            if slot.is_none() {
                self.stop.store(false, Ordering::Relaxed);
                let displays = Arc::clone(self);
                *slot = thread::Builder::new()
                    .name("omamix-scope".into())
                    .spawn(move || run(displays))
                    .ok();
            }
        } else if let Some(handle) = slot.take() {
            self.stop.store(true, Ordering::Relaxed);
            let _ = handle.join();
        }
    }
}

fn run(displays: Arc<Displays>) {
    let mut reader = LoudnessReader::new();
    let mut left = vec![0.0f32; SCOPE_FRAMES];
    let mut right = vec![0.0f32; SCOPE_FRAMES];
    let mut master_l = Vec::new();
    let mut master_r = Vec::new();
    let mut strips: Vec<(u64, Vec<f32>, Vec<f32>)> = Vec::new();
    while !displays.stop.load(Ordering::Relaxed) {
        if displays.reset_integrated.swap(false, Ordering::Relaxed) {
            reader.reset_integrated();
        }
        let asks: Vec<DisplayAsk> = lock(&displays.asks).values().cloned().collect();
        let want_lufs = asks.iter().any(|ask| ask.lufs);
        let want_scope = asks.iter().any(|ask| ask.scope);
        let mut wanted = HashSet::new();
        if want_scope {
            for ask in &asks {
                if ask.scope {
                    for id in &ask.strips {
                        wanted.insert(*id);
                    }
                }
            }
        }
        let feed = lock(&displays.feed).clone();
        if let Some(feed) = feed {
            if !want_lufs && !want_scope {
                feed.discard_master();
                feed.discard_strips();
                reader.reset();
                master_l.clear();
                master_r.clear();
                strips.clear();
            } else {
                let count = feed.pop_master(&mut left, &mut right);
                if want_lufs {
                    let rate = feed.sample_rate();
                    if count > 0 {
                        reader.push(rate, &left[..count], &right[..count]);
                    }
                } else {
                    reader.reset();
                }
                if want_scope {
                    if count > 0 {
                        roll(&mut master_l, &left[..count]);
                        roll(&mut master_r, &right[..count]);
                    }
                    let slots = lock(&displays.slots).clone();
                    let mut keep = Vec::new();
                    let mut seen = HashSet::new();
                    for (id, slot) in slots {
                        if !wanted.contains(&id) || !seen.insert(id) {
                            feed.discard_strip(slot);
                            continue;
                        }
                        let count = feed.pop_strip(slot, &mut left, &mut right);
                        let index = strips.iter().position(|entry| entry.0 == id);
                        let mut pair = if let Some(index) = index {
                            strips.swap_remove(index)
                        } else {
                            (id, Vec::new(), Vec::new())
                        };
                        if count > 0 {
                            roll(&mut pair.1, &left[..count]);
                            roll(&mut pair.2, &right[..count]);
                        }
                        keep.push(pair);
                    }
                    strips = keep;
                } else {
                    master_l.clear();
                    master_r.clear();
                    strips.clear();
                    feed.discard_strips();
                }
            }
        }
        let reading = if want_lufs {
            reader.reading()
        } else {
            LoudnessReading::silence()
        };
        *lock(&displays.snap) = DisplaySnap {
            momentary: reading.momentary_lufs,
            short_term: reading.short_term_lufs,
            integrated: reading.integrated_lufs,
            peak: reading.peak_db,
            master_l: if want_scope {
                master_l.clone()
            } else {
                Vec::new()
            },
            master_r: if want_scope {
                master_r.clone()
            } else {
                Vec::new()
            },
            strips: if want_scope {
                strips.clone()
            } else {
                Vec::new()
            },
        };
        pause(&displays.stop);
    }
    if let Some(feed) = lock(&displays.feed).clone() {
        feed.discard_master();
        feed.discard_strips();
    }
}

fn roll(buf: &mut Vec<f32>, incoming: &[f32]) {
    let cap = SCOPE_SNAPSHOT_POINTS;
    if incoming.len() >= cap {
        buf.clear();
        buf.extend_from_slice(&incoming[incoming.len() - cap..]);
        return;
    }
    buf.extend_from_slice(incoming);
    if buf.len() > cap {
        let extra = buf.len() - cap;
        buf.drain(..extra);
    }
}

fn pause(stop: &AtomicBool) {
    for _ in 0..4 {
        if stop.load(Ordering::Relaxed) {
            return;
        }
        thread::sleep(Duration::from_millis(5));
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|err| err.into_inner())
}

pub struct SineFeed {
    rate: u32,
    master_phase: AtomicU32,
    strip_phase: AtomicU32,
}

impl SineFeed {
    pub fn new(rate: u32) -> Self {
        Self {
            rate,
            master_phase: AtomicU32::new(0),
            strip_phase: AtomicU32::new(0),
        }
    }

    fn fill(&self, phase: &AtomicU32, left: &mut [f32], right: &mut [f32]) -> usize {
        let count = left
            .len()
            .min(right.len())
            .min((self.rate as usize / 50).max(1));
        let mut cursor = f32::from_bits(phase.load(Ordering::Relaxed));
        let step = 1000.0 / self.rate.max(1) as f32;
        for index in 0..count {
            let sample = (cursor * std::f32::consts::TAU).sin() * 0.1;
            left[index] = sample;
            right[index] = sample;
            cursor += step;
            if cursor >= 1.0 {
                cursor -= 1.0;
            }
        }
        phase.store(cursor.to_bits(), Ordering::Relaxed);
        count
    }
}

impl ScopeFeed for SineFeed {
    fn sample_rate(&self) -> u32 {
        self.rate
    }

    fn pop_master(&self, left: &mut [f32], right: &mut [f32]) -> usize {
        self.fill(&self.master_phase, left, right)
    }

    fn pop_strip(&self, _slot: u16, left: &mut [f32], right: &mut [f32]) -> usize {
        self.fill(&self.strip_phase, left, right)
    }

    fn discard_master(&self) {}

    fn discard_strips(&self) {}

    fn discard_strip(&self, _slot: u16) {}
}

pub fn cap_strip_ids(ids: Vec<u64>) -> Vec<u64> {
    let mut out = ids;
    out.truncate(STRIP_SLOT_COUNT);
    out
}

#[cfg(test)]
mod integrated_off_tests {
    use super::*;
    use std::sync::atomic::AtomicU64;

    struct ToneFeed {
        rate: u32,
        cursor: AtomicU64,
        limit: u64,
    }

    impl ToneFeed {
        fn new(rate: u32, seconds: f32) -> Self {
            Self {
                rate,
                cursor: AtomicU64::new(0),
                limit: (rate as f32 * seconds).round() as u64,
            }
        }
    }

    impl ScopeFeed for ToneFeed {
        fn sample_rate(&self) -> u32 {
            self.rate
        }

        fn pop_master(&self, left: &mut [f32], right: &mut [f32]) -> usize {
            let start = self.cursor.load(Ordering::Relaxed);
            if start >= self.limit {
                return 0;
            }
            let count = left
                .len()
                .min(right.len())
                .min((self.limit - start) as usize);
            let step = 1000.0 / self.rate.max(1) as f32;
            for index in 0..count {
                let phase = (start as f32 + index as f32) * step;
                let sample = (phase * std::f32::consts::TAU).sin() * 0.1;
                left[index] = sample;
                right[index] = sample;
            }
            self.cursor.store(start + count as u64, Ordering::Relaxed);
            count
        }

        fn pop_strip(&self, _slot: u16, _left: &mut [f32], _right: &mut [f32]) -> usize {
            0
        }

        fn discard_master(&self) {}

        fn discard_strips(&self) {}

        fn discard_strip(&self, _slot: u16) {}
    }

    fn wait_until(mut ready: impl FnMut() -> bool) -> bool {
        for _ in 0..80 {
            if ready() {
                return true;
            }
            thread::sleep(Duration::from_millis(20));
        }
        false
    }

    #[test]
    fn lufs_off_does_not_integrate_and_reset_clears_i() {
        let off = Displays::new();
        off.attach_feed(Arc::new(ToneFeed::new(48_000, 0.5)));
        off.set_ask(
            1,
            DisplayAsk {
                lufs: false,
                scope: true,
                strips: Vec::new(),
            },
        );
        assert!(wait_until(|| !off.snap().master_l.is_empty()));
        let snap = off.snap();
        assert!(snap.integrated.is_none());
        assert!(snap.momentary.is_infinite());
        off.clear_ask(1);

        let on = Displays::new();
        on.attach_feed(Arc::new(ToneFeed::new(48_000, 0.5)));
        on.set_ask(
            1,
            DisplayAsk {
                lufs: true,
                scope: false,
                strips: Vec::new(),
            },
        );
        assert!(wait_until(|| on.snap().integrated.is_some()));
        let snap = on.snap();
        let value = snap.integrated.expect("integrated");
        assert!((value - (-20.0)).abs() < 1.0, "service reader {value}");
        assert!(snap.momentary.is_finite());
        on.request_integrated_reset();
        assert!(wait_until(|| {
            let snap = on.snap();
            snap.integrated.is_none() && snap.momentary.is_finite()
        }));
        on.clear_ask(1);
        assert!(!on.consumer_running());
    }
}
