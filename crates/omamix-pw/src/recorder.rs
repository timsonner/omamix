//! Master WAV recorder. The loop thread starts and stops it. The writer
//! thread is the only consumer of the record ring. This module does not
//! open a PipeWire client.

#![cfg_attr(not(test), allow(dead_code))]

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use omamix_core::record::{
    DATA_BYTE_LIMIT, RecordReader, RecordShared, RecordState, RecordStatus, WriterControl,
    recording_file_names, run_writer, wav_header,
};
use omamix_core::scope::{ScopeConsumer, ScopeWatch};

/// Loop-thread owner of one recording. `pending` has no ring until the filter exists.
pub struct Recorder {
    consumer: Option<ScopeConsumer>,
    watch: Option<ScopeWatch>,
    armed: Arc<AtomicBool>,
    shared: Arc<RecordShared>,
    handle: Option<JoinHandle<ScopeConsumer>>,
    baseline: u64,
}

impl Recorder {
    pub fn pending() -> Self {
        Self {
            consumer: None,
            watch: None,
            armed: Arc::new(AtomicBool::new(false)),
            shared: Arc::new(RecordShared::new()),
            handle: None,
            baseline: 0,
        }
    }

    pub fn new(consumer: ScopeConsumer, watch: ScopeWatch, armed: Arc<AtomicBool>) -> Self {
        Self {
            consumer: Some(consumer),
            watch: Some(watch),
            armed,
            shared: Arc::new(RecordShared::new()),
            handle: None,
            baseline: 0,
        }
    }

    /// Swap in the filter's ring. A live writer keeps the ring it already has.
    pub fn install(&mut self, reader: RecordReader) {
        if self.handle.is_some() {
            return;
        }
        self.consumer = Some(reader.consumer);
        self.watch = Some(reader.watch);
        self.armed = reader.armed;
    }

    pub fn start(&mut self, rate_now: Arc<AtomicU32>, dir: &Path) {
        let secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_secs())
            .unwrap_or(0);
        self.start_at(rate_now, dir, secs);
    }

    pub fn start_at(&mut self, rate_now: Arc<AtomicU32>, dir: &Path, secs: u64) {
        self.poll();
        if self.handle.is_some()
            || matches!(
                self.shared.state(),
                RecordState::Recording | RecordState::Finishing
            )
        {
            return;
        }
        if self.consumer.is_none() {
            self.refuse("audio is not running");
            return;
        }
        let rate = rate_now.load(Ordering::Acquire);
        if rate == 0 {
            self.refuse("no audio yet");
            return;
        }
        if let Err(err) = prepare_dir(dir) {
            self.refuse(&err.to_string());
            return;
        }
        let (path, mut file) = match create_recording(dir, secs) {
            Ok(opened) => opened,
            Err(err) => {
                self.refuse(&err.to_string());
                return;
            }
        };
        if let Err(err) = file.write_all(&wav_header(rate, 0, 0)) {
            drop(file);
            let _ = fs::remove_file(&path);
            self.refuse(&err.to_string());
            return;
        }
        if let Some(watch) = &self.watch {
            watch.request_discard();
        }
        if let Some(consumer) = self.consumer.as_mut() {
            let mut left = [0.0f32; 1];
            let mut right = [0.0f32; 1];
            let _ = consumer.pop(&mut left, &mut right);
        }
        self.baseline = self
            .watch
            .as_ref()
            .map(ScopeWatch::dropped_frames)
            .unwrap_or(0);
        self.shared.clear_stop();
        self.shared.set_frames(0);
        self.shared.set_message("");
        self.shared.set_rate(rate);
        self.shared.set_path(&path.display().to_string());
        self.shared.set_state(RecordState::Recording);
        let Some(mut consumer) = self.consumer.take() else {
            drop(file);
            let _ = fs::remove_file(&path);
            self.refuse("audio is not running");
            return;
        };
        let shared = Arc::clone(&self.shared);
        let armed = Arc::clone(&self.armed);
        let spawned = thread::Builder::new()
            .name("omamix-record".to_string())
            .spawn(move || {
                let ctl = WriterControl {
                    shared: &shared,
                    rate_now: &rate_now,
                    armed: &armed,
                    data_limit: DATA_BYTE_LIMIT,
                };
                let wrote = run_writer(&mut consumer, &mut file, rate, &ctl);
                if let Err(err) = file.sync_all()
                    && shared.state() != RecordState::Failed
                {
                    shared.fail(&err.to_string());
                }
                if wrote.is_err() && shared.state() != RecordState::Failed {
                    shared.fail("recording write failed");
                }
                consumer
            });
        match spawned {
            Ok(handle) => {
                self.handle = Some(handle);
                if self.shared.state() == RecordState::Recording {
                    self.armed.store(true, Ordering::Release);
                }
            }
            Err(err) => {
                let _ = fs::remove_file(&path);
                self.refuse(&err.to_string());
            }
        }
    }

    pub fn stop(&mut self) {
        self.armed.store(false, Ordering::Release);
        self.shared.request_stop();
        self.shared.mark_finishing();
    }

    pub fn poll(&mut self) {
        let finished = self
            .handle
            .as_ref()
            .is_some_and(|handle| handle.is_finished());
        if !finished {
            return;
        }
        let Some(handle) = self.handle.take() else {
            return;
        };
        match handle.join() {
            Ok(consumer) => self.consumer = Some(consumer),
            Err(_) => self.shared.fail("recording thread stopped"),
        }
    }

    /// Disarm, ask the writer to finish, and wait about two seconds.
    pub fn shutdown(&mut self) {
        self.armed.store(false, Ordering::Release);
        self.shared.request_stop();
        self.shared.mark_finishing();
        let Some(handle) = self.handle.take() else {
            return;
        };
        let started = Instant::now();
        loop {
            if handle.is_finished() {
                match handle.join() {
                    Ok(consumer) => self.consumer = Some(consumer),
                    Err(_) => self.shared.fail("recording thread stopped"),
                }
                return;
            }
            if started.elapsed() >= Duration::from_secs(2) {
                drop(handle);
                return;
            }
            thread::sleep(Duration::from_millis(10));
        }
    }

    pub fn status(&self) -> RecordStatus {
        let dropped = self
            .watch
            .as_ref()
            .map(|watch| watch.dropped_frames().saturating_sub(self.baseline))
            .unwrap_or(0);
        RecordStatus {
            state: self.shared.state(),
            frames: self.shared.frames(),
            rate: self.shared.rate(),
            dropped,
            path: self.shared.path(),
            message: self.shared.message(),
        }
    }

    pub fn refuse(&mut self, message: &str) {
        self.armed.store(false, Ordering::Release);
        self.shared.fail(message);
    }

    fn is_running(&self) -> bool {
        self.handle.is_some()
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn prepare_dir(dir: &Path) -> io::Result<()> {
    if dir.is_dir() {
        return Ok(());
    }
    if dir.exists() {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "recording folder is not a directory",
        ));
    }
    fs::create_dir_all(dir)?;
    let mut perms = fs::metadata(dir)?.permissions();
    perms.set_mode(0o700);
    fs::set_permissions(dir, perms)?;
    Ok(())
}

fn create_recording(dir: &Path, secs: u64) -> io::Result<(PathBuf, File)> {
    for name in recording_file_names(secs) {
        let path = dir.join(&name);
        match OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
        {
            Ok(file) => {
                let mut perms = file.metadata()?.permissions();
                perms.set_mode(0o600);
                file.set_permissions(perms)?;
                return Ok((path, file));
            }
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(err),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "recording name is taken",
    ))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::time::{Duration, Instant};

    use omamix_core::record::{RecordState, open_with};

    use super::*;

    fn settle(recorder: &mut Recorder) {
        let started = Instant::now();
        while recorder.is_running() {
            recorder.poll();
            if started.elapsed() > Duration::from_secs(3) {
                panic!("writer did not finish");
            }
            thread::sleep(Duration::from_millis(10));
        }
        recorder.poll();
    }

    fn fresh_dir(label: &str) -> std::path::PathBuf {
        let dir = omamix_core::test_temp_dir(label);
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    fn u32_at(bytes: &[u8], offset: usize) -> u32 {
        u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap())
    }

    fn mode_of(path: &Path) -> u32 {
        fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn start_stop_writes_a_valid_file() {
        let dir = fresh_dir("record-start");
        let (mut tap, reader) = open_with(1024);
        let mut recorder = Recorder::new(reader.consumer, reader.watch, Arc::clone(&reader.armed));
        let rate = Arc::new(AtomicU32::new(48_000));
        recorder.start(Arc::clone(&rate), &dir);
        assert_eq!(recorder.status().state, RecordState::Recording);
        assert!(reader.armed.load(Ordering::Relaxed));
        let block: Vec<f32> = (0..100).map(|index| index as f32 * 0.01).collect();
        tap.push(&block, &block);
        recorder.stop();
        settle(&mut recorder);
        let status = recorder.status();
        assert_eq!(status.state, RecordState::Idle);
        assert_eq!(status.frames, 100);
        assert_eq!(mode_of(Path::new(&status.path)), 0o600);
        assert_eq!(mode_of(&dir), 0o700);
        let bytes = fs::read(&status.path).unwrap();
        assert_eq!(&bytes[0..4], b"RIFF");
        assert_eq!(u32_at(&bytes, 46), 100);
        assert_eq!(u32_at(&bytes, 54), 800);
        assert_eq!(bytes.len(), 58 + 800);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn second_recording_reuses_the_ring_and_never_overwrites() {
        let dir = fresh_dir("record-second");
        let (mut tap, reader) = open_with(1024);
        let mut recorder = Recorder::new(reader.consumer, reader.watch, Arc::clone(&reader.armed));
        let rate = Arc::new(AtomicU32::new(48_000));
        let secs = 1_700_000_000u64;
        recorder.start_at(Arc::clone(&rate), &dir, secs);
        let first_path = recorder.status().path.clone();
        tap.push(&[0.25], &[0.5]);
        recorder.stop();
        settle(&mut recorder);
        let first_bytes = fs::read(&first_path).unwrap();
        recorder.start_at(Arc::clone(&rate), &dir, secs);
        let second = recorder.status().path.clone();
        assert!(second.ends_with("-2.wav"), "{second}");
        tap.push(&[0.75], &[1.0]);
        recorder.stop();
        settle(&mut recorder);
        assert_eq!(fs::read(&first_path).unwrap(), first_bytes);
        assert_ne!(second, first_path);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn pending_refuses_until_the_ring_is_installed() {
        let dir = fresh_dir("record-pending");
        let mut recorder = Recorder::pending();
        let rate = Arc::new(AtomicU32::new(48_000));
        recorder.start(Arc::clone(&rate), &dir);
        let status = recorder.status();
        assert_eq!(status.state, RecordState::Failed);
        assert!(
            status.message.contains("audio is not running"),
            "{}",
            status.message
        );
        assert!(!dir.exists());
        let (mut tap, reader) = open_with(64);
        recorder.install(reader);
        recorder.start(rate, &dir);
        assert_eq!(recorder.status().state, RecordState::Recording);
        tap.push(&[0.2], &[0.2]);
        recorder.stop();
        settle(&mut recorder);
        assert_eq!(recorder.status().frames, 1);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn start_without_rate_fails_cleanly() {
        let dir = fresh_dir("record-no-rate");
        let (_tap, reader) = open_with(64);
        let armed = Arc::clone(&reader.armed);
        let mut recorder = Recorder::new(reader.consumer, reader.watch, reader.armed);
        let rate = Arc::new(AtomicU32::new(0));
        recorder.start(rate, &dir);
        let status = recorder.status();
        assert_eq!(status.state, RecordState::Failed);
        assert!(
            status.message.contains("no audio yet"),
            "{}",
            status.message
        );
        assert!(!dir.exists());
        assert!(!recorder.is_running());
        assert!(!armed.load(Ordering::Relaxed));
    }

    #[test]
    fn start_when_dir_is_a_file_fails_cleanly() {
        let parent = fresh_dir("record-file-dir");
        fs::create_dir_all(&parent).unwrap();
        let path = parent.join("blocked");
        fs::write(&path, b"keep").unwrap();
        let (_tap, reader) = open_with(64);
        let armed = Arc::clone(&reader.armed);
        let mut recorder = Recorder::new(reader.consumer, reader.watch, reader.armed);
        let rate = Arc::new(AtomicU32::new(48_000));
        recorder.start(rate, &path);
        let status = recorder.status();
        assert_eq!(status.state, RecordState::Failed);
        assert!(
            status.message.contains("not a directory"),
            "{}",
            status.message
        );
        assert!(!recorder.is_running());
        assert!(!armed.load(Ordering::Relaxed));
        assert_eq!(fs::read(&path).unwrap(), b"keep");
        let _ = fs::remove_dir_all(&parent);
    }

    #[test]
    fn rate_change_finalizes() {
        let dir = fresh_dir("record-rate");
        let (mut tap, reader) = open_with(1024);
        let mut recorder = Recorder::new(reader.consumer, reader.watch, Arc::clone(&reader.armed));
        let rate = Arc::new(AtomicU32::new(48_000));
        recorder.start(Arc::clone(&rate), &dir);
        let block = vec![0.2f32; 64];
        tap.push(&block, &block);
        thread::sleep(Duration::from_millis(50));
        rate.store(44_100, Ordering::Release);
        settle(&mut recorder);
        let status = recorder.status();
        assert!(
            matches!(status.state, RecordState::Failed | RecordState::Idle),
            "{:?}",
            status.state
        );
        assert!(
            status.message.contains("rate changed"),
            "{}",
            status.message
        );
        let bytes = fs::read(&status.path).unwrap();
        let frames = u32_at(&bytes, 46);
        assert_eq!(bytes.len(), 58 + frames as usize * 8);
        assert_eq!(u32_at(&bytes, 54), frames * 8);
        assert!(frames >= 64, "{frames}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn shutdown_finalizes_header() {
        let dir = fresh_dir("record-shutdown");
        let (mut tap, reader) = open_with(1024);
        let mut recorder = Recorder::new(reader.consumer, reader.watch, Arc::clone(&reader.armed));
        let rate = Arc::new(AtomicU32::new(48_000));
        recorder.start(rate, &dir);
        let path = recorder.status().path.clone();
        tap.push(&[0.1, 0.2, 0.3], &[0.4, 0.5, 0.6]);
        recorder.shutdown();
        let bytes = fs::read(&path).unwrap();
        let frames = u32_at(&bytes, 46);
        assert!(frames > 0, "{frames}");
        assert_eq!(u32_at(&bytes, 54), frames * 8);
        assert_eq!(u32_at(&bytes, 4), 50 + frames * 8);
        assert_eq!(bytes.len(), 58 + frames as usize * 8);
        assert!(!recorder.is_running());
        let _ = fs::remove_dir_all(&dir);
    }
}
