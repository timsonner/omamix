use std::cell::Cell;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{FileTypeExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::display::{self, SCOPE_SNAPSHOT_POINTS};

use omamix_core::scope::SCOPE_FRAMES;

pub use crate::display::DisplayAsk;

use omamix_core::comp::CompUpdate;
use omamix_core::desktop_route::RouteState;
use omamix_core::effect::MasterChain;
use omamix_core::eq::EqUpdate;
use omamix_core::graph::Scene;
use omamix_core::limit::LimitUpdate;
use omamix_core::params::StripParamUpdate;
use omamix_core::route::{self, ListedKind, ListedNode, ListedSink};
use omamix_core::{scene_from_toml, scene_to_toml};

use crate::rt::{CommandSender, EngineCommand};

const MAX_FRAME: usize = 1_048_576;
const SOCKET_NAME: &str = "omamix.sock";
const IO_TIMEOUT: Duration = Duration::from_millis(200);
const SHUTDOWN_BOUND: Duration = Duration::from_millis(500);
const LOAD_HOLD_LIMIT: Duration = Duration::from_secs(2);

pub struct ControlError {
    message: String,
}

impl ControlError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl std::fmt::Display for ControlError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::fmt::Debug for ControlError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ControlError")
            .field("message", &self.message)
            .finish()
    }
}

impl std::error::Error for ControlError {}

pub fn socket_path_from(runtime_dir: Option<&std::ffi::OsStr>) -> Result<PathBuf, ControlError> {
    let Some(dir) = runtime_dir.filter(|value| !value.is_empty()) else {
        return Err(ControlError::new(
            "XDG_RUNTIME_DIR is unset, so there is no control socket",
        ));
    };
    Ok(PathBuf::from(dir).join(SOCKET_NAME))
}

pub fn default_socket_path() -> Result<PathBuf, ControlError> {
    socket_path_from(std::env::var_os("XDG_RUNTIME_DIR").as_deref())
}

pub fn bind_sine_demo(path: &Path) -> Result<(ControlServer, Scene), ControlError> {
    let mut scene = Scene::empty("sine");
    scene.master.show_lufs = true;
    scene.master.show_scope = true;
    scene.strips.push(omamix_core::Strip::new(
        1,
        "tone",
        omamix_core::route::SourceKind::DefaultSource,
    ));
    let queue = crate::rt::CommandQueue::new();
    let state = ControlState::new(scene.clone(), queue.sender());
    state.attach_feed(Arc::new(display::SineFeed::new(48_000)));
    let mut levels = Levels::silent();
    levels.published = true;
    levels.catalog_ready = true;
    levels.sample_rate = 48_000;
    levels.strip_slots.push((1, 0));
    state.publish(scene.clone(), levels);
    let server = ControlServer::bind(path, state)?;
    Ok((server, scene))
}

pub struct Levels {
    pub catalog: Vec<ListedNode>,
    pub sinks: Vec<ListedSink>,
    pub default_source: Option<String>,
    pub catalog_ready: bool,
    pub published: bool,
    pub failure: Option<String>,
    pub master_peak: f32,
    pub master_rms: f32,
    pub master_clip: u64,
    pub strips: Vec<(u64, f32, f32)>,
    pub strip_clips: Vec<(u64, u64)>,
    pub strip_gr: Vec<(u64, f32)>,
    pub master_gr: f32,
    pub master_limit_gr: f32,
    pub xruns: u64,
    pub listen_underruns: u64,
    pub listen_overruns: u64,
    pub listen_fill: u32,
    pub listen_rate_fault: bool,
    pub sample_rate: u32,
    pub quantum: u32,
    pub strip_slots: Vec<(u64, u16)>,
    pub strip_muted: Vec<(u64, bool)>,
    pub momentary_lufs: f32,
    pub short_term_lufs: f32,
    pub sample_peak: f32,
    pub integrated_lufs: Option<f32>,
    pub master_scope_l: Vec<f32>,
    pub master_scope_r: Vec<f32>,
    pub strip_scopes: Vec<(u64, Vec<f32>, Vec<f32>)>,
    pub strip_routes: Vec<(u64, RouteState)>,
    pub scene_epoch: u64,
    pub preset_epoch: u64,
    pub mix_mic_listeners: u32,
    pub publish_mix_minus: bool,
    pub mix_minus_exclude: Vec<(u64, bool)>,
    pub mix_minus_known: bool,
    pub listen_exclude: Vec<(u64, bool)>,
    pub listen_exclude_known: bool,
    pub null_cycles: u64,
    pub short_cycles: u64,
    pub nonfinite: u64,
    pub quantum_changes: u64,
    pub peer_rates: Vec<(u64, u32)>,
    pub double_capture: Vec<String>,
    pub record: omamix_core::record::RecordStatus,
}

impl Levels {
    pub fn silent() -> Self {
        Self {
            catalog: Vec::new(),
            sinks: Vec::new(),
            default_source: None,
            catalog_ready: false,
            published: false,
            failure: None,
            master_peak: f32::NEG_INFINITY,
            master_rms: f32::NEG_INFINITY,
            master_clip: 0,
            strips: Vec::new(),
            strip_clips: Vec::new(),
            strip_gr: Vec::new(),
            master_gr: 0.0,
            master_limit_gr: 0.0,
            xruns: 0,
            listen_underruns: 0,
            listen_overruns: 0,
            listen_fill: 0,
            listen_rate_fault: false,
            sample_rate: 0,
            quantum: 0,
            strip_slots: Vec::new(),
            strip_muted: Vec::new(),
            momentary_lufs: f32::NEG_INFINITY,
            short_term_lufs: f32::NEG_INFINITY,
            sample_peak: f32::NEG_INFINITY,
            integrated_lufs: None,
            master_scope_l: Vec::new(),
            master_scope_r: Vec::new(),
            strip_scopes: Vec::new(),
            strip_routes: Vec::new(),
            scene_epoch: 0,
            preset_epoch: 0,
            mix_mic_listeners: 0,
            publish_mix_minus: false,
            mix_minus_exclude: Vec::new(),
            mix_minus_known: false,
            listen_exclude: Vec::new(),
            listen_exclude_known: false,
            null_cycles: 0,
            short_cycles: 0,
            nonfinite: 0,
            quantum_changes: 0,
            peer_rates: Vec::new(),
            double_capture: Vec::new(),
            record: omamix_core::record::RecordStatus::idle(),
        }
    }
}

impl Clone for Levels {
    fn clone(&self) -> Self {
        Self {
            catalog: self.catalog.clone(),
            sinks: self.sinks.clone(),
            default_source: self.default_source.clone(),
            catalog_ready: self.catalog_ready,
            published: self.published,
            failure: self.failure.clone(),
            master_peak: self.master_peak,
            master_rms: self.master_rms,
            master_clip: self.master_clip,
            strips: self.strips.clone(),
            strip_clips: self.strip_clips.clone(),
            strip_gr: self.strip_gr.clone(),
            master_gr: self.master_gr,
            master_limit_gr: self.master_limit_gr,
            xruns: self.xruns,
            listen_underruns: self.listen_underruns,
            listen_overruns: self.listen_overruns,
            listen_fill: self.listen_fill,
            listen_rate_fault: self.listen_rate_fault,
            sample_rate: self.sample_rate,
            quantum: self.quantum,
            strip_slots: self.strip_slots.clone(),
            strip_muted: self.strip_muted.clone(),
            momentary_lufs: self.momentary_lufs,
            short_term_lufs: self.short_term_lufs,
            sample_peak: self.sample_peak,
            integrated_lufs: self.integrated_lufs,
            master_scope_l: self.master_scope_l.clone(),
            master_scope_r: self.master_scope_r.clone(),
            strip_scopes: self.strip_scopes.clone(),
            strip_routes: self.strip_routes.clone(),
            scene_epoch: self.scene_epoch,
            preset_epoch: self.preset_epoch,
            mix_mic_listeners: self.mix_mic_listeners,
            publish_mix_minus: self.publish_mix_minus,
            mix_minus_exclude: self.mix_minus_exclude.clone(),
            mix_minus_known: self.mix_minus_known,
            listen_exclude: self.listen_exclude.clone(),
            listen_exclude_known: self.listen_exclude_known,
            null_cycles: self.null_cycles,
            short_cycles: self.short_cycles,
            nonfinite: self.nonfinite,
            quantum_changes: self.quantum_changes,
            peer_rates: self.peer_rates.clone(),
            double_capture: self.double_capture.clone(),
            record: self.record.clone(),
        }
    }
}

#[derive(Clone)]
pub struct PresetSource {
    pub dir: PathBuf,
    pub auto_attach_default: bool,
}

pub struct ControlState {
    scene: Mutex<Scene>,
    levels: Mutex<Levels>,
    commands: CommandSender,
    displays: Arc<display::Displays>,
    scene_epoch: AtomicU64,
    mute_hold: AtomicBool,
    dirty_at: Mutex<Option<Instant>>,
    load_epoch: AtomicU64,
    client_seen: Mutex<Vec<(u64, u64)>>,
    presets: Mutex<Option<PresetSource>>,
    load_hold: Mutex<Option<(String, Vec<u64>, Instant)>>,
}

impl ControlState {
    pub fn new(scene: Scene, commands: CommandSender) -> Arc<Self> {
        Arc::new(Self {
            scene: Mutex::new(scene),
            levels: Mutex::new(Levels::silent()),
            commands,
            displays: display::Displays::new(),
            scene_epoch: AtomicU64::new(0),
            mute_hold: AtomicBool::new(false),
            dirty_at: Mutex::new(None),
            load_epoch: AtomicU64::new(0),
            client_seen: Mutex::new(Vec::new()),
            presets: Mutex::new(None),
            load_hold: Mutex::new(None),
        })
    }

    pub fn attach_feed(&self, feed: Arc<dyn display::ScopeFeed>) {
        self.displays.attach_feed(feed);
    }

    pub fn set_display_ask(&self, client: u64, ask: DisplayAsk) {
        self.displays.set_ask(client, ask);
    }

    pub fn end_client(&self, client: u64) {
        self.displays.clear_ask(client);
        lock(&self.client_seen).retain(|(id, _)| *id != client);
    }

    pub fn reset_integrated(&self) {
        self.displays.request_integrated_reset();
    }

    pub fn levels_for_ask(&self, ask: &DisplayAsk) -> Levels {
        let mut levels = self.levels();
        if !ask.wants() {
            return levels;
        }
        let snap = self.displays.snap();
        if ask.lufs {
            levels.momentary_lufs = snap.momentary;
            levels.short_term_lufs = snap.short_term;
            levels.sample_peak = snap.peak;
            levels.integrated_lufs = snap.integrated;
        }
        if ask.scope {
            levels.master_scope_l = snap.master_l;
            levels.master_scope_r = snap.master_r;
            levels.strip_scopes = snap
                .strips
                .into_iter()
                .filter(|(id, _, _)| ask.strips.contains(id))
                .collect();
        }
        levels
    }

    fn consumer_running(&self) -> bool {
        self.displays.consumer_running()
    }

    pub fn discard_if_idle(&self) {
        self.displays.discard_if_idle();
    }

    pub fn scene(&self) -> Scene {
        lock(&self.scene).clone()
    }

    pub fn levels(&self) -> Levels {
        lock(&self.levels).clone()
    }

    pub fn publish(&self, scene: Scene, levels: Levels) {
        self.publish_at(scene, levels, Instant::now());
    }

    fn publish_at(&self, mut scene: Scene, mut levels: Levels, now: Instant) {
        self.displays.set_slots(levels.strip_slots.clone());
        {
            let mut current = lock(&self.scene);
            let accept = {
                let mut hold = lock(&self.load_hold);
                match hold.as_ref() {
                    Some((name, ids, started)) => {
                        let same = scene.name == *name && strip_ids(&scene) == *ids;
                        let expired = now.saturating_duration_since(*started) > LOAD_HOLD_LIMIT;
                        if same || expired {
                            *hold = None;
                            self.mute_hold.store(false, Ordering::Release);
                            true
                        } else {
                            false
                        }
                    }
                    None => true,
                }
            };
            if accept {
                if self.mute_hold.load(Ordering::Acquire) {
                    if mute_flags(&current) == mute_flags(&scene) {
                        self.mute_hold.store(false, Ordering::Release);
                        *current = scene;
                    } else {
                        let kept = mute_flags(&current);
                        for strip in &mut scene.strips {
                            if let Some((_, mute)) = kept.iter().find(|(id, _)| *id == strip.id.0) {
                                strip.mute = *mute;
                            }
                        }
                        *current = scene;
                    }
                } else {
                    *current = scene;
                }
            }
        }
        levels.scene_epoch = self.scene_epoch.load(Ordering::Acquire);
        *lock(&self.levels) = levels;
    }

    pub fn scene_epoch(&self) -> u64 {
        self.scene_epoch.load(Ordering::Acquire)
    }

    pub fn load_epoch(&self) -> u64 {
        let _scene = lock(&self.scene);
        self.load_epoch.load(Ordering::Acquire)
    }

    pub fn set_preset_source(&self, source: Option<PresetSource>) {
        *lock(&self.presets) = source;
    }

    pub fn preset_names(&self) -> Result<Vec<String>, ControlError> {
        let source = lock(&self.presets).clone();
        let Some(source) = source else {
            return Err(ControlError::new("this service does not load presets"));
        };
        omamix_core::scene_file::list_scene_presets_in(&source.dir)
            .map_err(|err| ControlError::new(err.to_string()))
    }

    pub fn load_preset(&self, client: u64, name: &str) -> Result<(), ControlError> {
        let source = lock(&self.presets).clone();
        let Some(source) = source else {
            return Err(ControlError::new(
                "this service does not load presets. Nothing was changed",
            ));
        };
        let mut scene = omamix_core::scene_file::load_scene_preset_in(&source.dir, name)
            .map_err(|err| preset_load_error(name, err))?;
        if source.auto_attach_default {
            scene.ensure_default_capture_strip();
        }
        let mut held = lock(&self.scene);
        let previous = held.clone();
        let previous_hold = lock(&self.load_hold).clone();
        let previous_mute = self.mute_hold.load(Ordering::Acquire);
        let previous_scene_epoch = self.scene_epoch.fetch_add(1, Ordering::AcqRel);
        let previous_load_epoch = self.load_epoch.fetch_add(1, Ordering::AcqRel);
        let next = previous_load_epoch.wrapping_add(1);
        let ids = strip_ids(&scene);
        let scene_name = scene.name.clone();
        *held = scene.clone();
        *lock(&self.load_hold) = Some((scene_name, ids, Instant::now()));
        self.mute_hold.store(false, Ordering::Release);
        let previous_seen = {
            let mut seen = lock(&self.client_seen);
            let previous_seen = seen
                .iter()
                .find(|(id, _)| *id == client)
                .map(|(_, epoch)| *epoch);
            if let Some((_, have)) = seen.iter_mut().find(|(id, _)| *id == client) {
                *have = next;
            } else {
                seen.push((client, next));
            }
            previous_seen
        };
        let queued = self
            .commands
            .try_submit(EngineCommand::ReplaceScene(Box::new(scene)));
        if !queued {
            *held = previous;
            *lock(&self.load_hold) = previous_hold;
            self.mute_hold.store(previous_mute, Ordering::Release);
            self.scene_epoch
                .store(previous_scene_epoch, Ordering::Release);
            self.load_epoch
                .store(previous_load_epoch, Ordering::Release);
            let mut seen = lock(&self.client_seen);
            match previous_seen {
                Some(epoch) => {
                    if let Some((_, have)) = seen.iter_mut().find(|(id, _)| *id == client) {
                        *have = epoch;
                    }
                }
                None => seen.retain(|(id, _)| *id != client),
            }
            return Err(ControlError::new(
                "the engine command queue is closed. Nothing was changed",
            ));
        }
        self.mark_scene_dirty();
        Ok(())
    }

    pub fn hello_for(&self, client: u64) -> Scene {
        let scene = lock(&self.scene);
        let epoch = self.load_epoch.load(Ordering::Acquire);
        {
            let mut seen = lock(&self.client_seen);
            if let Some((_, have)) = seen.iter_mut().find(|(id, _)| *id == client) {
                *have = epoch;
            } else {
                seen.push((client, epoch));
            }
        }
        scene.clone()
    }

    pub fn take_autosave(&self, debounce: Duration) -> Option<Scene> {
        let epoch = self.scene_epoch.load(Ordering::Acquire);
        {
            let dirty = lock(&self.dirty_at);
            match *dirty {
                Some(at) if at.elapsed() >= debounce => {}
                _ => return None,
            }
        }
        let scene = self.scene();
        if self.scene_epoch.load(Ordering::Acquire) != epoch {
            return None;
        }
        {
            let mut dirty = lock(&self.dirty_at);
            if self.scene_epoch.load(Ordering::Acquire) != epoch {
                return None;
            }
            *dirty = None;
        }
        Some(scene)
    }

    pub fn mark_scene_dirty(&self) {
        *lock(&self.dirty_at) = Some(Instant::now());
    }

    pub fn submit(&self, command: EngineCommand) -> Result<(), ControlError> {
        self.submit_gated(None, command)
    }

    pub fn submit_from(&self, client: u64, command: EngineCommand) -> Result<(), ControlError> {
        self.submit_gated(Some(client), command)
    }

    fn submit_gated(
        &self,
        client: Option<u64>,
        command: EngineCommand,
    ) -> Result<(), ControlError> {
        if matches!(command, EngineCommand::Shutdown) {
            return Err(ControlError::new(
                "an attached client cannot stop the engine",
            ));
        }
        let levels = self.levels();
        let mut scene = lock(&self.scene);
        if let Some(client) = client {
            let current = self.load_epoch.load(Ordering::Acquire);
            let seen = {
                let mut map = lock(&self.client_seen);
                remembered_epoch(&mut map, client, current)
            };
            if seen < current {
                return Err(ControlError::new(
                    "the scene was replaced by a preset load. Fetch hello and retry",
                ));
            }
        }
        let before = mute_flags(&scene);
        apply_command_to_scene(&mut scene, &levels, &command);
        if before != mute_flags(&scene) {
            self.scene_epoch.fetch_add(1, Ordering::AcqRel);
            self.mute_hold.store(true, Ordering::Release);
            self.mark_scene_dirty();
        }
        self.commands.submit(command);
        Ok(())
    }

    fn note_client(&self, client: u64) {
        let _scene = lock(&self.scene);
        let mut seen = lock(&self.client_seen);
        if seen.iter().any(|(id, _)| *id == client) {
            return;
        }
        let epoch = self.load_epoch.load(Ordering::Acquire);
        seen.push((client, epoch));
    }
}

fn mute_flags(scene: &Scene) -> Vec<(u64, bool)> {
    scene
        .strips
        .iter()
        .map(|strip| (strip.id.0, strip.mute))
        .collect()
}

fn strip_ids(scene: &Scene) -> Vec<u64> {
    scene.strips.iter().map(|strip| strip.id.0).collect()
}

fn remembered_epoch(seen: &mut Vec<(u64, u64)>, client: u64, current: u64) -> u64 {
    if let Some((_, epoch)) = seen.iter().find(|(id, _)| *id == client) {
        *epoch
    } else {
        seen.push((client, current));
        current
    }
}

fn apply_command_to_scene(scene: &mut Scene, levels: &Levels, command: &EngineCommand) {
    match command {
        EngineCommand::ReplaceScene(next) => {
            *scene = (**next).clone();
        }
        EngineCommand::SetMasterFaderDb(db) => {
            scene.master.set_fader_db(*db);
        }
        EngineCommand::SetMonitorMix(on) => {
            scene.master.monitor_mix = *on;
        }
        EngineCommand::SetStripParam { slot, update } => {
            let _ = apply_strip_param(scene, levels, *slot, *update);
        }
        _ => {}
    }
}

fn preset_load_error(name: &str, err: omamix_core::SceneFileError) -> ControlError {
    let message = if err.is_missing() {
        format!("no preset named {name}")
    } else if matches!(err, omamix_core::SceneFileError::InvalidPresetName) {
        "scene preset name is invalid".to_string()
    } else {
        format!("preset {name} could not be read: {err}")
    };
    ControlError::new(format!("{message}. Nothing was changed"))
}

fn apply_strip_param(
    scene: &mut Scene,
    levels: &Levels,
    slot: u16,
    update: StripParamUpdate,
) -> bool {
    let Some(index) = strip_param_index(scene, levels, slot) else {
        return false;
    };
    let Some(strip) = scene.strips.get_mut(index) else {
        return false;
    };
    omamix_core::params::apply_strip_update(strip, update)
}

fn strip_param_index(scene: &Scene, levels: &Levels, slot: u16) -> Option<usize> {
    if let Some((id, _)) = levels
        .strip_slots
        .iter()
        .find(|(_, mapped)| *mapped == slot)
        && let Some(index) = scene.strips.iter().position(|strip| strip.id.0 == *id)
    {
        return Some(index);
    }
    let index = usize::from(slot);
    if index < scene.strips.len() {
        Some(index)
    } else {
        None
    }
}

pub struct ControlServer {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    path: PathBuf,
    live: Arc<Mutex<Vec<(u64, UnixStream)>>>,
    lock_file: fs::File,
}

impl ControlServer {
    pub fn bind(path: &Path, state: Arc<ControlState>) -> Result<Self, ControlError> {
        let lock_file = lock_socket(path)?;
        prepare_socket_path(path)?;
        let listener = bind_socket(path)?;
        listener
            .set_nonblocking(true)
            .map_err(|err| ControlError::new(format!("control socket: {err}")))?;
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);
        let live = Arc::new(Mutex::new(Vec::new()));
        let live_flag = Arc::clone(&live);
        let thread = match thread::Builder::new()
            .name("omamix-ctl".into())
            .spawn(move || accept_loop(listener, state, stop_flag, live_flag))
        {
            Ok(thread) => thread,
            Err(err) => {
                remove_socket_file(path);
                return Err(ControlError::new(format!("control socket: {err}")));
            }
        };
        Ok(Self {
            stop,
            thread: Some(thread),
            path: path.to_path_buf(),
            live,
            lock_file,
        })
    }
}

impl Drop for ControlServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        for (_, stream) in lock(&self.live).drain(..) {
            let _ = stream.shutdown(std::net::Shutdown::Both);
        }
        if let Ok(stream) = UnixStream::connect(&self.path) {
            drop(stream);
        }
        if let Some(thread) = self.thread.take() {
            let started = Instant::now();
            while !thread.is_finished() && started.elapsed() < SHUTDOWN_BOUND {
                thread::sleep(Duration::from_millis(10));
            }
            if thread.is_finished() {
                let _ = thread.join();
            }
        }
        remove_socket_file(&self.path);
        let _held = &self.lock_file;
    }
}

pub struct ControlClient {
    stream: UnixStream,
}

impl ControlClient {
    pub fn connect(path: &Path) -> Result<Self, ControlError> {
        let stream = UnixStream::connect(path).map_err(|_| {
            ControlError::new(format!(
                "no engine is listening at {}. Start the headless service, or run omamix without --attach",
                path.display()
            ))
        })?;
        stream
            .set_read_timeout(Some(Duration::from_millis(500)))
            .map_err(|err| ControlError::new(format!("control socket: {err}")))?;
        stream
            .set_write_timeout(Some(Duration::from_millis(500)))
            .map_err(|err| ControlError::new(format!("control socket: {err}")))?;
        Ok(Self { stream })
    }

    pub fn hello(&mut self) -> Result<Scene, ControlError> {
        let reply = self.roundtrip("hello")?;
        let Some(body) = reply.strip_prefix("hello\n") else {
            return Err(unexpected(&reply));
        };
        scene_from_toml(body).map_err(|err| ControlError::new(err.to_string()))
    }

    pub fn levels(&mut self) -> Result<Levels, ControlError> {
        let reply = self.roundtrip("levels")?;
        let Some(body) = reply.strip_prefix("levels\n") else {
            return Err(unexpected(&reply));
        };
        decode_levels(body)
    }

    pub fn levels_v2(&mut self, ask: &DisplayAsk) -> Result<Levels, ControlError> {
        let mut strips = String::new();
        for (index, id) in ask.strips.iter().enumerate() {
            if index > 0 {
                strips.push(',');
            }
            strips.push_str(&id.to_string());
        }
        let frame = format!(
            "levels\nv=2\nlufs={}\nscope={}\nstrips={strips}",
            flag(ask.lufs),
            flag(ask.scope)
        );
        let reply = self.roundtrip(&frame)?;
        let Some(body) = reply.strip_prefix("levels\n") else {
            return Err(unexpected(&reply));
        };
        decode_levels(body)
    }

    pub fn reset_integrated(&mut self) -> Result<(), ControlError> {
        let reply = self.roundtrip("reset-integrated")?;
        expect_ok(&reply)
    }

    pub fn presets(&mut self) -> Result<Vec<String>, ControlError> {
        let reply = self.roundtrip("presets")?;
        let mut lines = reply.split('\n');
        if lines.next() != Some("presets") {
            return Err(unexpected(&reply));
        }
        Ok(lines
            .filter(|line| !line.is_empty())
            .map(str::to_string)
            .collect())
    }

    pub fn load_preset(&mut self, name: &str) -> Result<(), ControlError> {
        let reply = self.roundtrip(&format!("load-preset\n{name}"))?;
        expect_ok(&reply)
    }

    pub fn submit(&mut self, command: EngineCommand) -> Result<(), ControlError> {
        if matches!(command, EngineCommand::Shutdown) {
            return Err(ControlError::new(
                "an attached client cannot stop the engine",
            ));
        }
        let body = encode_command(&command)?;
        let reply = self.roundtrip(&format!("command\n{body}"))?;
        expect_ok(&reply)
    }

    fn roundtrip(&mut self, frame: &str) -> Result<String, ControlError> {
        write_frame(&mut self.stream, frame)
            .map_err(|err| ControlError::new(format!("control socket: {err}")))?;
        read_client_frame(&mut self.stream)
            .map_err(|err| ControlError::new(format!("control socket: {err}")))
    }
}

pub struct ControlSession {
    client: Arc<Mutex<ControlClient>>,
    levels: Arc<Mutex<Levels>>,
    failure: Arc<Mutex<Option<String>>>,
    ask: Arc<Mutex<DisplayAsk>>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    server: Option<ControlServer>,
    cleanup: Option<PathBuf>,
}

impl ControlSession {
    pub fn start(client: ControlClient) -> Self {
        let client = Arc::new(Mutex::new(client));
        let levels = Arc::new(Mutex::new(Levels::silent()));
        let failure = Arc::new(Mutex::new(None));
        let ask = Arc::new(Mutex::new(DisplayAsk::off()));
        let stop = Arc::new(AtomicBool::new(false));
        let client_thread = Arc::clone(&client);
        let levels_thread = Arc::clone(&levels);
        let failure_thread = Arc::clone(&failure);
        let ask_thread = Arc::clone(&ask);
        let stop_thread = Arc::clone(&stop);
        let thread = thread::Builder::new()
            .name("omamix-attach".into())
            .spawn(move || {
                poll_levels(
                    client_thread,
                    levels_thread,
                    failure_thread,
                    ask_thread,
                    stop_thread,
                )
            })
            .ok();
        Self {
            client,
            levels,
            failure,
            ask,
            stop,
            thread,
            server: None,
            cleanup: None,
        }
    }

    pub fn set_display(&self, ask: DisplayAsk) {
        *lock(&self.ask) = ask;
    }

    pub fn reset_integrated(&self) -> Result<(), ControlError> {
        lock(&self.client).reset_integrated()
    }

    pub fn keep_server(&mut self, server: ControlServer) {
        self.server = Some(server);
    }

    pub fn cleanup_dir(&mut self, path: PathBuf) {
        self.cleanup = Some(path);
    }

    pub fn submit(&self, command: EngineCommand) -> Result<(), ControlError> {
        let result = lock(&self.client).submit(command);
        if let Err(err) = &result {
            *lock(&self.failure) = Some(err.to_string());
        }
        result
    }

    pub fn levels(&self) -> Levels {
        lock(&self.levels).clone()
    }

    pub fn hello(&self) -> Result<Scene, ControlError> {
        lock(&self.client).hello()
    }

    pub fn failure(&self) -> Option<String> {
        lock(&self.failure).clone()
    }

    pub fn disconnect(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for ControlSession {
    fn drop(&mut self) {
        self.disconnect();
        self.server.take();
        if let Some(path) = self.cleanup.take() {
            let _ = fs::remove_dir_all(path);
        }
    }
}

fn poll_levels(
    client: Arc<Mutex<ControlClient>>,
    levels: Arc<Mutex<Levels>>,
    failure: Arc<Mutex<Option<String>>>,
    ask: Arc<Mutex<DisplayAsk>>,
    stop: Arc<AtomicBool>,
) {
    while !stop.load(Ordering::Relaxed) {
        let wanted = lock(&ask).clone();
        let first = lock(&client).levels_v2(&wanted);
        let read = match first {
            Err(err) if err.to_string().contains("unknown control request") => {
                lock(&client).levels()
            }
            other => other,
        };
        match read {
            Ok(next) => *lock(&levels) = next,
            Err(err) => {
                *lock(&failure) = Some(err.to_string());
                break;
            }
        }
        for _ in 0..6 {
            if stop.load(Ordering::Relaxed) {
                return;
            }
            thread::sleep(Duration::from_millis(5));
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|err| err.into_inner())
}

fn accept_loop(
    listener: UnixListener,
    state: Arc<ControlState>,
    stop: Arc<AtomicBool>,
    live: Arc<Mutex<Vec<(u64, UnixStream)>>>,
) {
    let mut workers = Vec::new();
    let mut next_id = 1u64;
    while !stop.load(Ordering::Relaxed) {
        match listener.accept() {
            Ok((stream, _)) => {
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                if !accept_peer(&stream) {
                    eprintln!("omamix: control client refused");
                    continue;
                }
                let _ = stream.set_nonblocking(false);
                let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
                let _ = stream.set_write_timeout(Some(IO_TIMEOUT));
                let id = next_id;
                next_id = next_id.wrapping_add(1);
                if let Ok(cloned) = stream.try_clone() {
                    lock(&live).push((id, cloned));
                }
                eprintln!("omamix: control client attached");
                let state_client = Arc::clone(&state);
                let stop_client = Arc::clone(&stop);
                let live_client = Arc::clone(&live);
                workers.push(thread::spawn(move || {
                    serve_client(stream, &state_client, &stop_client, id);
                    lock(&live_client).retain(|(have, _)| *have != id);
                }));
                workers.retain(|worker| !worker.is_finished());
            }
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(20));
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }
    for worker in workers {
        let _ = worker.join();
    }
}

fn accept_peer(stream: &UnixStream) -> bool {
    let peer = rustix::net::sockopt::socket_peercred(stream)
        .ok()
        .map(|cred| cred.uid);
    peer_uid_allowed(peer)
}

fn peer_uid_allowed(peer: Option<rustix::process::Uid>) -> bool {
    match peer {
        Some(uid) => uid == rustix::process::geteuid(),
        None => false,
    }
}

fn serve_client(mut stream: UnixStream, state: &ControlState, stop: &AtomicBool, client: u64) {
    let _end = ClientEnd { state, client };
    state.note_client(client);
    loop {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        let frame = match read_frame(&mut stream, stop) {
            Ok(frame) => frame,
            Err(err) if err.kind() == io::ErrorKind::TimedOut => continue,
            Err(err)
                if err.kind() == io::ErrorKind::Interrupted && !stop.load(Ordering::Relaxed) =>
            {
                continue;
            }
            Err(_) => break,
        };
        if stop.load(Ordering::Relaxed) {
            break;
        }
        let reply = dispatch(&frame, state, client);
        if stop.load(Ordering::Relaxed) {
            break;
        }
        if write_frame(&mut stream, &reply).is_err() {
            break;
        }
    }
}

struct ClientEnd<'a> {
    state: &'a ControlState,
    client: u64,
}

impl Drop for ClientEnd<'_> {
    fn drop(&mut self) {
        self.state.end_client(self.client);
    }
}

fn dispatch(frame: &str, state: &ControlState, client: u64) -> String {
    state.note_client(client);
    if frame == "hello" {
        return match scene_to_toml(&state.hello_for(client)) {
            Ok(text) => format!("hello\n{text}"),
            Err(err) => format!("err\n{err}"),
        };
    }
    if frame == "presets" {
        return match state.preset_names() {
            Ok(names) => {
                let mut text = String::from("presets");
                for name in names {
                    text.push('\n');
                    text.push_str(&name.replace(['\n', '\r', '\t'], " "));
                }
                text
            }
            Err(err) => format!("err\n{err}"),
        };
    }
    if let Some(body) = frame.strip_prefix("load-preset\n") {
        let name = body.strip_suffix('\n').unwrap_or(body);
        return match state.load_preset(client, name) {
            Ok(()) => "ok".to_string(),
            Err(err) => format!("err\n{err}"),
        };
    }
    if frame == "levels" {
        state.set_display_ask(client, DisplayAsk::off());
        return format!("levels\n{}", encode_levels(&state.levels()));
    }
    if frame == "reset-integrated" {
        state.reset_integrated();
        return "ok".to_string();
    }
    if let Some(body) = frame.strip_prefix("levels\n") {
        return match parse_display_ask(body) {
            Ok(ask) => {
                state.set_display_ask(client, ask.clone());
                let levels = state.levels_for_ask(&ask);
                format!(
                    "levels\n{}",
                    finish_levels(state, encode_levels_for(&levels, &ask))
                )
            }
            Err(err) => format!("err\n{err}"),
        };
    }
    if let Some(body) = frame.strip_prefix("command\n") {
        return match decode_command(body) {
            Ok(command) => match state.submit_from(client, command) {
                Ok(()) => "ok".to_string(),
                Err(err) => format!("err\n{err}"),
            },
            Err(err) => format!("err\n{err}"),
        };
    }
    "err\nunknown control request".to_string()
}

fn prepare_socket_path(path: &Path) -> Result<(), ControlError> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_socket() => {
            if UnixStream::connect(path).is_ok() {
                return Err(ControlError::new(format!(
                    "an engine is already listening at {}",
                    path.display()
                )));
            }
            remove_socket_file(path);
            Ok(())
        }
        Ok(_) => Err(ControlError::new(format!(
            "refusing to replace {}",
            path.display()
        ))),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(ControlError::new(format!("control socket: {err}"))),
    }
}

fn bind_socket(path: &Path) -> Result<UnixListener, ControlError> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        omamix_core::ensure_dir(parent)
            .map_err(|err| ControlError::new(format!("control socket: {err}")))?;
    }
    let _private = UmaskGuard::private();
    let listener = UnixListener::bind(path)
        .map_err(|err| ControlError::new(format!("control socket: {err}")))?;
    let mode = match fs::metadata(path) {
        Ok(meta) => meta.permissions().mode() & 0o777,
        Err(err) => {
            remove_socket_file(path);
            return Err(ControlError::new(format!("control socket: {err}")));
        }
    };
    if mode != 0o600 {
        remove_socket_file(path);
        return Err(ControlError::new(format!(
            "control socket mode is {mode:o}, wanted 600"
        )));
    }
    Ok(listener)
}

fn lock_socket(path: &Path) -> Result<fs::File, ControlError> {
    let lock_path = socket_lock_path(path);
    if let Some(parent) = lock_path.parent()
        && !parent.as_os_str().is_empty()
    {
        omamix_core::ensure_dir(parent)
            .map_err(|err| ControlError::new(format!("control socket: {err}")))?;
    }
    let file = {
        let _private = UmaskGuard::private();
        OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(&lock_path)
            .map_err(|err| ControlError::new(format!("control socket: {err}")))?
    };
    let mut permissions = file
        .metadata()
        .map_err(|err| ControlError::new(format!("control socket: {err}")))?
        .permissions();
    permissions.set_mode(0o600);
    fs::set_permissions(&lock_path, permissions)
        .map_err(|err| ControlError::new(format!("control socket: {err}")))?;
    rustix::fs::flock(&file, rustix::fs::FlockOperation::LockExclusive)
        .map_err(|err| ControlError::new(format!("control socket: {err}")))?;
    Ok(file)
}

fn socket_lock_path(path: &Path) -> PathBuf {
    let mut name = path
        .file_name()
        .unwrap_or(std::ffi::OsStr::new(SOCKET_NAME))
        .to_os_string();
    name.push(".lock");
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join(name),
        _ => PathBuf::from(name),
    }
}

struct UmaskGuard {
    previous: rustix::fs::Mode,
    lock: Option<MutexGuard<'static, ()>>,
}

fn umask_lock() -> &'static Mutex<()> {
    static LOCK: Mutex<()> = Mutex::new(());
    &LOCK
}

thread_local! {
    static UMASK_DEPTH: Cell<u32> = const { Cell::new(0) };
}

impl UmaskGuard {
    fn private() -> Self {
        Self::enter(0o177)
    }

    fn clear() -> Self {
        Self::enter(0)
    }

    fn enter(mode: u32) -> Self {
        let lock = UMASK_DEPTH.with(|depth| {
            let current = depth.get();
            depth.set(current.saturating_add(1));
            if current == 0 {
                Some(umask_lock().lock().unwrap_or_else(|err| err.into_inner()))
            } else {
                None
            }
        });
        let previous = rustix::process::umask(rustix::fs::Mode::from_raw_mode(mode));
        Self { previous, lock }
    }
}

impl Drop for UmaskGuard {
    fn drop(&mut self) {
        let _ = rustix::process::umask(self.previous);
        UMASK_DEPTH.with(|depth| depth.set(depth.get().saturating_sub(1)));
        drop(self.lock.take());
    }
}

fn remove_socket_file(path: &Path) {
    if fs::symlink_metadata(path)
        .map(|meta| meta.file_type().is_socket())
        .unwrap_or(false)
    {
        let _ = fs::remove_file(path);
    }
}

fn write_frame(stream: &mut UnixStream, payload: &str) -> io::Result<()> {
    if payload.len() > MAX_FRAME {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "control frame is too large",
        ));
    }
    let len = (payload.len() as u32).to_le_bytes();
    stream.write_all(&len)?;
    stream.write_all(payload.as_bytes())?;
    stream.flush()?;
    Ok(())
}

fn read_client_frame(stream: &mut UnixStream) -> io::Result<String> {
    static STOP: AtomicBool = AtomicBool::new(false);
    read_frame(stream, &STOP)
}

fn read_frame(stream: &mut UnixStream, stop: &AtomicBool) -> io::Result<String> {
    let mut len_buf = [0u8; 4];
    read_exact(stream, &mut len_buf, stop)?;
    let len = u32::from_le_bytes(len_buf) as usize;
    if len > MAX_FRAME {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "control frame is too large",
        ));
    }
    let mut buf = vec![0u8; len];
    if len > 0 {
        read_exact(stream, &mut buf, stop)?;
    }
    String::from_utf8(buf)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "control frame is not utf-8"))
}

fn read_exact(stream: &mut UnixStream, buf: &mut [u8], stop: &AtomicBool) -> io::Result<()> {
    let mut filled = 0;
    while filled < buf.len() {
        if stop.load(Ordering::Relaxed) {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "control socket stopping",
            ));
        }
        match stream.read(&mut buf[filled..]) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "control socket closed",
                ));
            }
            Ok(count) => filled += count,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

fn unexpected(reply: &str) -> ControlError {
    if let Some(message) = reply.strip_prefix("err\n") {
        ControlError::new(message.to_string())
    } else {
        ControlError::new(format!("control socket: {reply}"))
    }
}

fn expect_ok(reply: &str) -> Result<(), ControlError> {
    if reply == "ok" {
        Ok(())
    } else {
        Err(unexpected(reply))
    }
}

fn encode_command(command: &EngineCommand) -> Result<String, ControlError> {
    Ok(match command {
        EngineCommand::Shutdown => "shutdown".to_string(),
        EngineCommand::SetMasterFaderDb(db) => format!("master-fader\n{}", hex_f32(*db)),
        EngineCommand::SetMonitorMix(on) => format!("monitor\n{}", flag(*on)),
        EngineCommand::SetRecord(on) => format!("record\n{}", flag(*on)),
        EngineCommand::SetStripParam { slot, update } => {
            format!("strip-param\n{slot}\n{}", encode_strip_param(update))
        }
        EngineCommand::SetStripEq { slot, update } => {
            format!("strip-eq\n{slot}\n{}", encode_eq(update))
        }
        EngineCommand::SetMasterEq(update) => format!("master-eq\n{}", encode_eq(update)),
        EngineCommand::SetStripComp { slot, update } => {
            format!("strip-comp\n{slot}\n{}", encode_comp(update))
        }
        EngineCommand::SetMasterComp(update) => format!("master-comp\n{}", encode_comp(update)),
        EngineCommand::SetMasterLimit(update) => format!("master-limit\n{}", encode_limit(update)),
        EngineCommand::SetMasterChain(chain) => {
            format!("master-chain\n{}", chain_toml(chain)?)
        }
        EngineCommand::ReplaceScene(scene) => {
            let text = scene_to_toml(scene).map_err(|err| ControlError::new(err.to_string()))?;
            format!("replace\n{text}")
        }
    })
}

fn chain_toml(chain: &MasterChain) -> Result<String, ControlError> {
    let mut scene = Scene::empty("chain");
    scene.master.chain = *chain;
    scene_to_toml(&scene).map_err(|err| ControlError::new(err.to_string()))
}

fn encode_strip_param(update: &StripParamUpdate) -> String {
    match update {
        StripParamUpdate::TrimDb(db) => format!("trim\n{}", hex_f32(*db)),
        StripParamUpdate::FaderDb(db) => format!("fader\n{}", hex_f32(*db)),
        StripParamUpdate::Pan(pan) => format!("pan\n{}", hex_f32(*pan)),
        StripParamUpdate::Mute(on) => format!("mute\n{}", flag(*on)),
        StripParamUpdate::Solo(on) => format!("solo\n{}", flag(*on)),
        StripParamUpdate::Enabled(on) => format!("enabled\n{}", flag(*on)),
        StripParamUpdate::MixMinusExclude(on) => format!("mix-minus\n{}", flag(*on)),
        StripParamUpdate::ListenExclude(on) => format!("listen-exclude\n{}", flag(*on)),
    }
}

fn encode_eq(update: &EqUpdate) -> String {
    match update {
        EqUpdate::Band { index, gain_db } => format!("band\n{index}\n{}", hex_f32(*gain_db)),
        EqUpdate::HighPassEnabled(on) => format!("hpf\n{}", flag(*on)),
        EqUpdate::HighPassHz(hz) => format!("hpf-hz\n{}", hex_f32(*hz)),
        EqUpdate::Reset => "reset".to_string(),
    }
}

fn encode_comp(update: &CompUpdate) -> String {
    match update {
        CompUpdate::Enabled(on) => format!("enabled\n{}", flag(*on)),
        CompUpdate::ThresholdDb(db) => format!("threshold\n{}", hex_f32(*db)),
        CompUpdate::Ratio(ratio) => format!("ratio\n{}", hex_f32(*ratio)),
        CompUpdate::AttackMs(ms) => format!("attack\n{}", hex_f32(*ms)),
        CompUpdate::ReleaseMs(ms) => format!("release\n{}", hex_f32(*ms)),
        CompUpdate::KneeDb(db) => format!("knee\n{}", hex_f32(*db)),
        CompUpdate::MakeupDb(db) => format!("makeup\n{}", hex_f32(*db)),
        CompUpdate::Reset => "reset".to_string(),
    }
}

fn encode_limit(update: &LimitUpdate) -> String {
    match update {
        LimitUpdate::Enabled(on) => format!("enabled\n{}", flag(*on)),
        LimitUpdate::CeilingDb(db) => format!("ceiling\n{}", hex_f32(*db)),
        LimitUpdate::LookaheadMs(ms) => format!("lookahead\n{}", hex_f32(*ms)),
        LimitUpdate::Reset => "reset".to_string(),
    }
}

fn decode_command(body: &str) -> Result<EngineCommand, ControlError> {
    let (verb, rest) = split_verb(body);
    match verb {
        "shutdown" => Ok(EngineCommand::Shutdown),
        "master-fader" => Ok(EngineCommand::SetMasterFaderDb(parse_f32(first_line(
            rest,
        )?)?)),
        "monitor" => Ok(EngineCommand::SetMonitorMix(parse_flag(first_line(rest)?)?)),
        "record" => Ok(EngineCommand::SetRecord(parse_flag(first_line(rest)?)?)),
        "strip-param" => {
            let mut lines = LineReader::new(rest);
            let slot = parse_slot(lines.next()?)?;
            let update = decode_strip_param(lines.next()?, lines.rest())?;
            Ok(EngineCommand::SetStripParam { slot, update })
        }
        "strip-eq" => {
            let mut lines = LineReader::new(rest);
            let slot = parse_slot(lines.next()?)?;
            let update = decode_eq(lines.next()?, lines.rest())?;
            Ok(EngineCommand::SetStripEq { slot, update })
        }
        "master-eq" => {
            let mut lines = LineReader::new(rest);
            Ok(EngineCommand::SetMasterEq(decode_eq(
                lines.next()?,
                lines.rest(),
            )?))
        }
        "strip-comp" => {
            let mut lines = LineReader::new(rest);
            let slot = parse_slot(lines.next()?)?;
            let update = decode_comp(lines.next()?, lines.rest())?;
            Ok(EngineCommand::SetStripComp { slot, update })
        }
        "master-comp" => {
            let mut lines = LineReader::new(rest);
            Ok(EngineCommand::SetMasterComp(decode_comp(
                lines.next()?,
                lines.rest(),
            )?))
        }
        "master-limit" => {
            let mut lines = LineReader::new(rest);
            Ok(EngineCommand::SetMasterLimit(decode_limit(
                lines.next()?,
                lines.rest(),
            )?))
        }
        "master-chain" => {
            let scene = scene_from_toml(rest).map_err(|err| ControlError::new(err.to_string()))?;
            Ok(EngineCommand::SetMasterChain(Box::new(scene.master.chain)))
        }
        "replace" => {
            let scene = scene_from_toml(rest).map_err(|err| ControlError::new(err.to_string()))?;
            Ok(EngineCommand::ReplaceScene(Box::new(scene)))
        }
        other => Err(ControlError::new(format!(
            "unknown control command {other}"
        ))),
    }
}

fn decode_strip_param(kind: &str, rest: &str) -> Result<StripParamUpdate, ControlError> {
    let value = first_line(rest)?;
    match kind {
        "trim" => Ok(StripParamUpdate::TrimDb(parse_f32(value)?)),
        "fader" => Ok(StripParamUpdate::FaderDb(parse_f32(value)?)),
        "pan" => Ok(StripParamUpdate::Pan(parse_f32(value)?)),
        "mute" => Ok(StripParamUpdate::Mute(parse_flag(value)?)),
        "solo" => Ok(StripParamUpdate::Solo(parse_flag(value)?)),
        "enabled" => Ok(StripParamUpdate::Enabled(parse_flag(value)?)),
        "mix-minus" => Ok(StripParamUpdate::MixMinusExclude(parse_flag(value)?)),
        "listen-exclude" => Ok(StripParamUpdate::ListenExclude(parse_flag(value)?)),
        other => Err(ControlError::new(format!("unknown strip param {other}"))),
    }
}

fn decode_eq(kind: &str, rest: &str) -> Result<EqUpdate, ControlError> {
    match kind {
        "band" => {
            let mut lines = LineReader::new(rest);
            let index = parse_u8(lines.next()?)?;
            let gain_db = parse_f32(lines.next()?)?;
            Ok(EqUpdate::Band { index, gain_db })
        }
        "hpf" => Ok(EqUpdate::HighPassEnabled(parse_flag(first_line(rest)?)?)),
        "hpf-hz" => Ok(EqUpdate::HighPassHz(parse_f32(first_line(rest)?)?)),
        "reset" => Ok(EqUpdate::Reset),
        other => Err(ControlError::new(format!("unknown eq command {other}"))),
    }
}

fn decode_comp(kind: &str, rest: &str) -> Result<CompUpdate, ControlError> {
    if kind == "reset" {
        return Ok(CompUpdate::Reset);
    }
    let value = first_line(rest)?;
    match kind {
        "enabled" => Ok(CompUpdate::Enabled(parse_flag(value)?)),
        "threshold" => Ok(CompUpdate::ThresholdDb(parse_f32(value)?)),
        "ratio" => Ok(CompUpdate::Ratio(parse_f32(value)?)),
        "attack" => Ok(CompUpdate::AttackMs(parse_f32(value)?)),
        "release" => Ok(CompUpdate::ReleaseMs(parse_f32(value)?)),
        "knee" => Ok(CompUpdate::KneeDb(parse_f32(value)?)),
        "makeup" => Ok(CompUpdate::MakeupDb(parse_f32(value)?)),
        other => Err(ControlError::new(format!("unknown comp command {other}"))),
    }
}

fn decode_limit(kind: &str, rest: &str) -> Result<LimitUpdate, ControlError> {
    if kind == "reset" {
        return Ok(LimitUpdate::Reset);
    }
    let value = first_line(rest)?;
    match kind {
        "enabled" => Ok(LimitUpdate::Enabled(parse_flag(value)?)),
        "ceiling" => Ok(LimitUpdate::CeilingDb(parse_f32(value)?)),
        "lookahead" => Ok(LimitUpdate::LookaheadMs(parse_f32(value)?)),
        other => Err(ControlError::new(format!("unknown limit command {other}"))),
    }
}

struct LineReader<'a> {
    rest: &'a str,
}

impl<'a> LineReader<'a> {
    fn new(rest: &'a str) -> Self {
        Self { rest }
    }

    fn next(&mut self) -> Result<&'a str, ControlError> {
        if self.rest.is_empty() {
            return Err(ControlError::new("control command ended early"));
        }
        if let Some((line, tail)) = self.rest.split_once('\n') {
            self.rest = tail;
            Ok(line)
        } else {
            let line = self.rest;
            self.rest = "";
            Ok(line)
        }
    }

    fn rest(&self) -> &'a str {
        self.rest
    }
}

fn split_verb(body: &str) -> (&str, &str) {
    body.split_once('\n').unwrap_or((body, ""))
}

fn first_line(text: &str) -> Result<&str, ControlError> {
    LineReader::new(text).next()
}

fn parse_slot(text: &str) -> Result<u16, ControlError> {
    text.parse()
        .map_err(|_| ControlError::new(format!("bad slot {text}")))
}

fn parse_u8(text: &str) -> Result<u8, ControlError> {
    text.parse()
        .map_err(|_| ControlError::new(format!("bad index {text}")))
}

fn parse_f32(text: &str) -> Result<f32, ControlError> {
    let bits = u32::from_str_radix(text.trim(), 16)
        .map_err(|_| ControlError::new(format!("bad float {text}")))?;
    Ok(f32::from_bits(bits))
}

fn parse_flag(text: &str) -> Result<bool, ControlError> {
    match text.trim() {
        "1" => Ok(true),
        "0" => Ok(false),
        other => Err(ControlError::new(format!("bad flag {other}"))),
    }
}

fn hex_f32(value: f32) -> String {
    format!("{:08x}", value.to_bits())
}

fn flag(on: bool) -> &'static str {
    if on { "1" } else { "0" }
}

fn finish_levels(state: &ControlState, body: String) -> String {
    let loaded = state.load_epoch();
    format!("{body}\nscene={}\nloaded={loaded}", state.scene_epoch())
}

fn listed_node_has_role(node: &route::ListedNode) -> bool {
    !node.form_factor.is_empty()
        || !node.device_id.is_empty()
        || !node.bus.is_empty()
        || !node.bluez_profile.is_empty()
}

fn listed_sink_has_role(sink: &ListedSink) -> bool {
    !sink.form_factor.is_empty()
        || !sink.device_id.is_empty()
        || !sink.bus.is_empty()
        || !sink.bluez_profile.is_empty()
}

fn apply_node_role(catalog: &mut [route::ListedNode], rest: &str) {
    let fields: Vec<&str> = rest.split('\t').collect();
    let Some(token) = fields.first().copied().filter(|token| !token.is_empty()) else {
        return;
    };
    let Some(node) = catalog
        .iter_mut()
        .find(|node| route::strips_token(node) == token)
    else {
        return;
    };
    node.form_factor = fields.get(1).copied().unwrap_or("").to_string();
    node.device_id = fields.get(2).copied().unwrap_or("").to_string();
    node.bus = fields.get(3).copied().unwrap_or("").to_string();
    node.bluez_profile = fields.get(4).copied().unwrap_or("").to_string();
}

fn apply_sink_role(sinks: &mut [ListedSink], rest: &str) {
    let fields: Vec<&str> = rest.split('\t').collect();
    let Some(name) = fields.first().copied().filter(|name| !name.is_empty()) else {
        return;
    };
    let Some(sink) = sinks.iter_mut().find(|sink| sink.node_name == name) else {
        return;
    };
    sink.form_factor = fields.get(1).copied().unwrap_or("").to_string();
    sink.device_id = fields.get(2).copied().unwrap_or("").to_string();
    sink.bus = fields.get(3).copied().unwrap_or("").to_string();
    sink.bluez_profile = fields.get(4).copied().unwrap_or("").to_string();
}

fn encode_levels(levels: &Levels) -> String {
    let mut lines = Vec::new();
    lines.push(format!("published={}", flag(levels.published)));
    lines.push(format!("mix_minus={}", flag(levels.publish_mix_minus)));
    for (id, on) in &levels.mix_minus_exclude {
        lines.push(format!("minus\t{id}\t{}", flag(*on)));
    }
    for (id, on) in &levels.listen_exclude {
        lines.push(format!("listen_out\t{id}\t{}", flag(*on)));
    }
    lines.push(format!("ready={}", flag(levels.catalog_ready)));
    lines.push(format!(
        "failure={}",
        levels
            .failure
            .as_deref()
            .unwrap_or("")
            .replace(['\n', '\r'], " ")
    ));
    lines.push(format!("master_peak={}", hex_f32(levels.master_peak)));
    lines.push(format!("master_rms={}", hex_f32(levels.master_rms)));
    lines.push(format!("master_clip={}", levels.master_clip));
    lines.push(format!("master_gr={}", hex_f32(levels.master_gr)));
    lines.push(format!(
        "master_limit_gr={}",
        hex_f32(levels.master_limit_gr)
    ));
    lines.push(format!("xruns={}", levels.xruns));
    lines.push(format!("listen_underruns={}", levels.listen_underruns));
    lines.push(format!("listen_overruns={}", levels.listen_overruns));
    lines.push(format!("listen_fill={}", levels.listen_fill));
    lines.push(format!(
        "listen_rate_fault={}",
        flag(levels.listen_rate_fault)
    ));
    lines.push(format!("rate={}", levels.sample_rate));
    lines.push(format!("quantum={}", levels.quantum));
    lines.push(format!(
        "default={}",
        levels
            .default_source
            .as_deref()
            .unwrap_or("")
            .replace(['\n', '\r', '\t'], " ")
    ));
    for (id, peak, rms) in &levels.strips {
        lines.push(format!(
            "strip\t{id}\t{}\t{}",
            hex_f32(*peak),
            hex_f32(*rms)
        ));
    }
    for (id, count) in &levels.strip_clips {
        lines.push(format!("clip\t{id}\t{count}"));
    }
    for (id, gr) in &levels.strip_gr {
        lines.push(format!("gr\t{id}\t{}", hex_f32(*gr)));
    }
    for (id, slot) in &levels.strip_slots {
        lines.push(format!("slot\t{id}\t{slot}"));
    }
    for (id, muted) in &levels.strip_muted {
        lines.push(format!("muted\t{id}\t{}", flag(*muted)));
    }
    for node in &levels.catalog {
        lines.push(format!("node\t{}", route::format_listed_node(node)));
        if listed_node_has_role(node) {
            lines.push(format!(
                "noderole\t{}\t{}\t{}\t{}\t{}",
                route::strips_token(node),
                one_line(&node.form_factor),
                one_line(&node.device_id),
                one_line(&node.bus),
                one_line(&node.bluez_profile)
            ));
        }
    }
    for sink in &levels.sinks {
        lines.push(format!(
            "sink\t{}\t{}",
            one_line(&sink.node_name),
            one_line(&sink.description)
        ));
        if listed_sink_has_role(sink) {
            lines.push(format!(
                "sinkrole\t{}\t{}\t{}\t{}\t{}",
                one_line(&sink.node_name),
                one_line(&sink.form_factor),
                one_line(&sink.device_id),
                one_line(&sink.bus),
                one_line(&sink.bluez_profile)
            ));
        }
    }
    for (id, state) in &levels.strip_routes {
        lines.push(format!("route\t{id}\t{}", state.token()));
    }
    if levels.mix_mic_listeners != 0 {
        lines.push(format!("listeners={}", levels.mix_mic_listeners));
    }
    if levels.null_cycles != 0 {
        lines.push(format!("null_cycles={}", levels.null_cycles));
    }
    if levels.short_cycles != 0 {
        lines.push(format!("short_cycles={}", levels.short_cycles));
    }
    if levels.nonfinite != 0 {
        lines.push(format!("nonfinite={}", levels.nonfinite));
    }
    if levels.quantum_changes != 0 {
        lines.push(format!("quantum_changes={}", levels.quantum_changes));
    }
    for (id, rate) in &levels.peer_rates {
        lines.push(format!("peer_rate\t{id}\t{rate}"));
    }
    for app in &levels.double_capture {
        lines.push(format!(
            "double_capture={}",
            app.replace(['\n', '\r', '\t'], " ")
        ));
    }
    if levels.record != omamix_core::record::RecordStatus::idle() {
        lines.push(format!("record={}", levels.record.state.token()));
        lines.push(format!("record_frames={}", levels.record.frames));
        lines.push(format!("record_dropped={}", levels.record.dropped));
        lines.push(format!("record_rate={}", levels.record.rate));
        lines.push(format!(
            "record_path={}",
            omamix_core::record::single_line(&levels.record.path)
        ));
        lines.push(format!(
            "record_message={}",
            omamix_core::record::single_line(&levels.record.message)
        ));
    }
    lines.join("\n")
}

fn encode_levels_for(levels: &Levels, ask: &DisplayAsk) -> String {
    let mut body = encode_levels(levels);
    if ask.lufs {
        body.push('\n');
        body.push_str(&format!("momentary={}", hex_f32(levels.momentary_lufs)));
        body.push('\n');
        body.push_str(&format!("short={}", hex_f32(levels.short_term_lufs)));
        body.push('\n');
        body.push_str(&format!("sample_peak={}", hex_f32(levels.sample_peak)));
        if let Some(integrated) = levels.integrated_lufs {
            body.push('\n');
            body.push_str(&format!("integrated_lufs={}", hex_f32(integrated)));
        }
    }
    if ask.scope {
        body.push('\n');
        body.push_str(&encode_scope(
            "master",
            &levels.master_scope_l,
            &levels.master_scope_r,
        ));
        for (id, left, right) in levels
            .strip_scopes
            .iter()
            .take(omamix_core::params::STRIP_SLOT_COUNT)
        {
            body.push('\n');
            body.push_str(&encode_scope(&id.to_string(), left, right));
        }
    }
    body
}

fn encode_scope(label: &str, left: &[f32], right: &[f32]) -> String {
    let count = left.len().min(right.len()).min(SCOPE_SNAPSHOT_POINTS);
    let mut line = format!("scope\t{label}\t{count}");
    for index in 0..count {
        line.push('\t');
        line.push_str(&hex_f32(left[index]));
        line.push('\t');
        line.push_str(&hex_f32(right[index]));
    }
    line
}

fn parse_display_ask(body: &str) -> Result<DisplayAsk, ControlError> {
    let mut version = None;
    let mut lufs = false;
    let mut scope = false;
    let mut strips = Vec::new();
    for line in body.split('\n') {
        if line.is_empty() {
            continue;
        }
        if let Some(rest) = line.strip_prefix("v=") {
            version = Some(rest.trim().to_string());
        } else if let Some(rest) = line.strip_prefix("lufs=") {
            lufs = parse_flag(rest)?;
        } else if let Some(rest) = line.strip_prefix("scope=") {
            scope = parse_flag(rest)?;
        } else if let Some(rest) = line.strip_prefix("strips=") {
            strips = parse_strip_ids(rest)?;
        } else {
            return Err(ControlError::new(format!("bad levels line {line}")));
        }
    }
    if version.as_deref() != Some("2") {
        return Err(ControlError::new("unknown levels version"));
    }
    Ok(DisplayAsk {
        lufs,
        scope,
        strips: display::cap_strip_ids(strips),
    })
}

fn parse_strip_ids(text: &str) -> Result<Vec<u64>, ControlError> {
    let text = text.trim();
    if text.is_empty() {
        return Ok(Vec::new());
    }
    let mut ids = Vec::new();
    for part in text.split(',') {
        ids.push(parse_u64(part.trim())?);
    }
    Ok(ids)
}

fn one_line(value: &str) -> String {
    value.replace(['\n', '\r', '\t'], " ")
}

fn decode_levels(body: &str) -> Result<Levels, ControlError> {
    let mut levels = Levels::silent();
    for line in body.split('\n') {
        if line.is_empty() {
            continue;
        }
        if let Some(rest) = line.strip_prefix("published=") {
            levels.published = parse_flag(rest)?;
        } else if let Some(rest) = line.strip_prefix("mix_minus=") {
            levels.publish_mix_minus = parse_flag(rest)?;
            levels.mix_minus_known = true;
        } else if let Some(rest) = line.strip_prefix("minus\t") {
            let mut parts = rest.split('\t');
            let id = parse_u64(parts.next().unwrap_or(""))?;
            let on = parse_flag(parts.next().unwrap_or(""))?;
            levels.mix_minus_exclude.push((id, on));
            levels.mix_minus_known = true;
        } else if let Some(rest) = line.strip_prefix("listen_out\t") {
            let mut parts = rest.split('\t');
            let id = parse_u64(parts.next().unwrap_or(""))?;
            let on = parse_flag(parts.next().unwrap_or(""))?;
            levels.listen_exclude.push((id, on));
            levels.listen_exclude_known = true;
        } else if let Some(rest) = line.strip_prefix("ready=") {
            levels.catalog_ready = parse_flag(rest)?;
        } else if let Some(rest) = line.strip_prefix("failure=") {
            if !rest.is_empty() {
                levels.failure = Some(rest.to_string());
            }
        } else if let Some(rest) = line.strip_prefix("master_peak=") {
            levels.master_peak = parse_f32(rest)?;
        } else if let Some(rest) = line.strip_prefix("master_rms=") {
            levels.master_rms = parse_f32(rest)?;
        } else if let Some(rest) = line.strip_prefix("master_clip=") {
            levels.master_clip = parse_u64(rest)?;
        } else if let Some(rest) = line.strip_prefix("master_gr=") {
            levels.master_gr = parse_f32(rest)?;
        } else if let Some(rest) = line.strip_prefix("master_limit_gr=") {
            levels.master_limit_gr = parse_f32(rest)?;
        } else if let Some(rest) = line.strip_prefix("xruns=") {
            levels.xruns = parse_u64(rest)?;
        } else if let Some(rest) = line.strip_prefix("listen_underruns=") {
            levels.listen_underruns = parse_u64(rest)?;
        } else if let Some(rest) = line.strip_prefix("listen_overruns=") {
            levels.listen_overruns = parse_u64(rest)?;
        } else if let Some(rest) = line.strip_prefix("listen_fill=") {
            levels.listen_fill = parse_u32(rest)?;
        } else if let Some(rest) = line.strip_prefix("listen_rate_fault=") {
            levels.listen_rate_fault = parse_flag(rest)?;
        } else if let Some(rest) = line.strip_prefix("rate=") {
            levels.sample_rate = parse_u32(rest)?;
        } else if let Some(rest) = line.strip_prefix("quantum=") {
            levels.quantum = parse_u32(rest)?;
        } else if let Some(rest) = line.strip_prefix("default=") {
            if !rest.is_empty() {
                levels.default_source = Some(rest.to_string());
            }
        } else if let Some(rest) = line.strip_prefix("strip\t") {
            let mut parts = rest.split('\t');
            let id = parse_u64(parts.next().unwrap_or(""))?;
            let peak = parse_f32(parts.next().unwrap_or(""))?;
            let rms = parse_f32(parts.next().unwrap_or(""))?;
            levels.strips.push((id, peak, rms));
        } else if let Some(rest) = line.strip_prefix("clip\t") {
            let mut parts = rest.split('\t');
            let id = parse_u64(parts.next().unwrap_or(""))?;
            let count = parse_u64(parts.next().unwrap_or(""))?;
            levels.strip_clips.push((id, count));
        } else if let Some(rest) = line.strip_prefix("gr\t") {
            let mut parts = rest.split('\t');
            let id = parse_u64(parts.next().unwrap_or(""))?;
            let gr = parse_f32(parts.next().unwrap_or(""))?;
            levels.strip_gr.push((id, gr));
        } else if let Some(rest) = line.strip_prefix("slot\t") {
            let mut parts = rest.split('\t');
            let id = parse_u64(parts.next().unwrap_or(""))?;
            let slot = parse_slot(parts.next().unwrap_or(""))?;
            levels.strip_slots.push((id, slot));
        } else if let Some(rest) = line.strip_prefix("scene=") {
            levels.scene_epoch = parse_u64(rest)?;
        } else if let Some(rest) = line.strip_prefix("loaded=") {
            levels.preset_epoch = parse_u64(rest)?;
        } else if let Some(rest) = line.strip_prefix("muted\t") {
            let mut parts = rest.split('\t');
            let id = parse_u64(parts.next().unwrap_or(""))?;
            let muted = parse_flag(parts.next().unwrap_or(""))?;
            levels.strip_muted.push((id, muted));
        } else if let Some(rest) = line.strip_prefix("noderole\t") {
            apply_node_role(&mut levels.catalog, rest);
        } else if let Some(rest) = line.strip_prefix("node\t") {
            let Some(node) = route::parse_listed_line(rest) else {
                return Err(ControlError::new(format!("bad catalog line {rest}")));
            };
            levels.catalog.push(node);
        } else if let Some(rest) = line.strip_prefix("sinkrole\t") {
            apply_sink_role(&mut levels.sinks, rest);
        } else if let Some(rest) = line.strip_prefix("sink\t") {
            let fields: Vec<&str> = rest.split('\t').collect();
            if fields.len() < 2 {
                return Err(ControlError::new(format!("bad sink line {rest}")));
            }
            levels.sinks.push(ListedSink {
                node_name: fields[0].to_string(),
                description: fields[1].to_string(),
                form_factor: fields.get(2).unwrap_or(&"").to_string(),
                device_id: fields.get(3).unwrap_or(&"").to_string(),
                bus: fields.get(4).unwrap_or(&"").to_string(),
                bluez_profile: fields.get(5).unwrap_or(&"").to_string(),
            });
        } else if let Some(rest) = line.strip_prefix("listeners=") {
            levels.mix_mic_listeners = parse_u32(rest)?;
        } else if let Some(rest) = line.strip_prefix("momentary=") {
            levels.momentary_lufs = parse_f32(rest)?;
        } else if let Some(rest) = line.strip_prefix("short=") {
            levels.short_term_lufs = parse_f32(rest)?;
        } else if let Some(rest) = line.strip_prefix("sample_peak=") {
            levels.sample_peak = parse_f32(rest)?;
        } else if let Some(rest) = line.strip_prefix("integrated_lufs=") {
            levels.integrated_lufs = Some(parse_f32(rest)?);
        } else if let Some(rest) = line.strip_prefix("route\t") {
            let mut parts = rest.split('\t');
            let id = parse_u64(parts.next().unwrap_or(""))?;
            let Some(state) = RouteState::from_token(parts.next().unwrap_or("")) else {
                return Err(ControlError::new(format!("bad route line {rest}")));
            };
            levels.strip_routes.push((id, state));
        } else if let Some(rest) = line.strip_prefix("scope\t") {
            decode_scope_line(rest, &mut levels)?;
        } else if let Some(rest) = line.strip_prefix("null_cycles=") {
            levels.null_cycles = parse_u64(rest)?;
        } else if let Some(rest) = line.strip_prefix("short_cycles=") {
            levels.short_cycles = parse_u64(rest)?;
        } else if let Some(rest) = line.strip_prefix("nonfinite=") {
            levels.nonfinite = parse_u64(rest)?;
        } else if let Some(rest) = line.strip_prefix("quantum_changes=") {
            levels.quantum_changes = parse_u64(rest)?;
        } else if let Some(rest) = line.strip_prefix("peer_rate\t") {
            let mut parts = rest.split('\t');
            let id = parse_u64(parts.next().unwrap_or(""))?;
            let rate = parse_u32(parts.next().unwrap_or(""))?;
            levels.peer_rates.push((id, rate));
        } else if let Some(rest) = line.strip_prefix("double_capture=")
            && !rest.is_empty()
        {
            levels.double_capture.push(rest.to_string());
        } else if let Some(rest) = line.strip_prefix("record_frames=") {
            levels.record.frames = parse_u64(rest)?;
        } else if let Some(rest) = line.strip_prefix("record_dropped=") {
            levels.record.dropped = parse_u64(rest)?;
        } else if let Some(rest) = line.strip_prefix("record_rate=") {
            levels.record.rate = parse_u32(rest)?;
        } else if let Some(rest) = line.strip_prefix("record_path=") {
            levels.record.path = omamix_core::record::single_line(rest);
        } else if let Some(rest) = line.strip_prefix("record_message=") {
            levels.record.message = omamix_core::record::single_line(rest);
        } else if let Some(rest) = line.strip_prefix("record=") {
            levels.record.state = omamix_core::record::RecordState::parse(rest);
        }
    }
    Ok(levels)
}

fn decode_scope_line(rest: &str, levels: &mut Levels) -> Result<(), ControlError> {
    let mut parts = rest.split('\t');
    let label = parts.next().unwrap_or("");
    let count = parse_usize(parts.next().unwrap_or(""))?;
    if count > SCOPE_SNAPSHOT_POINTS {
        return Err(ControlError::new("scope snapshot is too large"));
    }
    let mut left = Vec::with_capacity(count);
    let mut right = Vec::with_capacity(count);
    for _ in 0..count {
        left.push(parse_f32(parts.next().unwrap_or(""))?);
        right.push(parse_f32(parts.next().unwrap_or(""))?);
    }
    if label == "master" {
        levels.master_scope_l = left;
        levels.master_scope_r = right;
    } else {
        let id = parse_u64(label)?;
        levels.strip_scopes.push((id, left, right));
    }
    Ok(())
}

fn parse_usize(text: &str) -> Result<usize, ControlError> {
    text.parse()
        .map_err(|_| ControlError::new(format!("bad number {text}")))
}

fn parse_u32(text: &str) -> Result<u32, ControlError> {
    text.parse()
        .map_err(|_| ControlError::new(format!("bad number {text}")))
}

fn parse_u64(text: &str) -> Result<u64, ControlError> {
    text.parse()
        .map_err(|_| ControlError::new(format!("bad number {text}")))
}

pub fn level_drop_is_master_fader(drop_db: f32) -> bool {
    (4.5..=7.5).contains(&drop_db)
}

pub fn exercise_control_protocol() {
    let before = assert_tone_drop();
    let dir = std::env::temp_dir().join(format!(
        "omamix-ctl-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or(0)
    ));
    let _ = fs::remove_dir_all(&dir);
    omamix_core::ensure_dir(&dir).unwrap();
    let guard = DirGuard(dir.clone());
    let path = dir.join(SOCKET_NAME);
    assert_eq!(socket_path_from(Some(dir.as_os_str())).unwrap(), path);
    let queue = crate::rt::CommandQueue::new();
    let state = ControlState::new(Scene::empty("service"), queue.sender());
    let server = ControlServer::bind(&path, Arc::clone(&state)).unwrap();
    let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
    let missing = dir.join("missing.sock");
    match ControlClient::connect(&missing) {
        Err(err) => assert!(err.to_string().contains("no engine is listening")),
        Ok(_) => panic!("missing socket should fail"),
    }
    exercise_commands(&path, &queue, &state);
    exercise_levels(&path, &queue, &state, before);
    drop(server);
    exercise_stale_socket(&path, state);
    exercise_socket_mode(&dir);
    exercise_one_listener(&dir);
    exercise_shutdown_bound(&dir);
    exercise_displays(&dir);
    drop(guard);
}

fn assert_tone_drop() -> f32 {
    assert!(socket_path_from(None).is_err());
    assert!(socket_path_from(Some(std::ffi::OsStr::new(""))).is_err());
    let before = omamix_core::linear_to_db(0.2);
    let after = omamix_core::linear_to_db(0.2 * omamix_core::db_to_linear(-6.0));
    let drop_db = before - after;
    assert!((drop_db - 6.0).abs() < 0.05, "{drop_db}");
    assert!(level_drop_is_master_fader(drop_db));
    assert!(!level_drop_is_master_fader(0.0));
    assert!(!level_drop_is_master_fader(12.0));
    assert!(!level_drop_is_master_fader(-6.0));
    before
}

fn exercise_commands(path: &Path, queue: &crate::rt::CommandQueue, state: &ControlState) {
    let mut client = ControlClient::connect(path).unwrap();
    let scene = client.hello().unwrap();
    assert_eq!(scene.name, "service");
    assert!(client.submit(EngineCommand::Shutdown).is_err());
    assert!(queue.try_recv().is_none());
    let probe = client.roundtrip("command\nshutdown").unwrap();
    assert!(probe.starts_with("err\n"));
    assert!(probe.contains("cannot stop"));
    assert!(queue.try_recv().is_none());
    client
        .submit(EngineCommand::SetMasterFaderDb(-6.0))
        .unwrap();
    match queue.try_recv() {
        Some(EngineCommand::SetMasterFaderDb(db)) => assert!((db - (-6.0)).abs() < 1.0e-6),
        other => panic!("master fader was {other:?}"),
    }
    assert!((state.scene().master.fader_db() - (-6.0)).abs() < 1.0e-6);
    exercise_param_commands(&mut client, queue);
    exercise_scene_replace(&mut client, queue);
}

fn exercise_param_commands(client: &mut ControlClient, queue: &crate::rt::CommandQueue) {
    client.submit(EngineCommand::SetMonitorMix(true)).unwrap();
    assert!(matches!(
        queue.try_recv(),
        Some(EngineCommand::SetMonitorMix(true))
    ));
    client
        .submit(EngineCommand::SetStripParam {
            slot: 2,
            update: StripParamUpdate::FaderDb(-3.0),
        })
        .unwrap();
    match queue.try_recv() {
        Some(EngineCommand::SetStripParam { slot, update }) => {
            assert_eq!(slot, 2);
            assert_eq!(update, StripParamUpdate::FaderDb(-3.0));
        }
        other => panic!("strip param was {other:?}"),
    }
    client
        .submit(EngineCommand::SetStripEq {
            slot: 1,
            update: EqUpdate::Band {
                index: 3,
                gain_db: 2.5,
            },
        })
        .unwrap();
    assert!(matches!(
        queue.try_recv(),
        Some(EngineCommand::SetStripEq { slot: 1, .. })
    ));
    client
        .submit(EngineCommand::SetMasterEq(EqUpdate::Reset))
        .unwrap();
    assert!(matches!(
        queue.try_recv(),
        Some(EngineCommand::SetMasterEq(EqUpdate::Reset))
    ));
    client
        .submit(EngineCommand::SetStripComp {
            slot: 1,
            update: CompUpdate::Enabled(true),
        })
        .unwrap();
    assert!(matches!(
        queue.try_recv(),
        Some(EngineCommand::SetStripComp { slot: 1, .. })
    ));
    client
        .submit(EngineCommand::SetMasterComp(CompUpdate::ThresholdDb(-24.0)))
        .unwrap();
    assert!(matches!(
        queue.try_recv(),
        Some(EngineCommand::SetMasterComp(_))
    ));
    client
        .submit(EngineCommand::SetMasterLimit(LimitUpdate::LookaheadMs(8.0)))
        .unwrap();
    assert!(matches!(
        queue.try_recv(),
        Some(EngineCommand::SetMasterLimit(_))
    ));
    let mut chain = MasterChain::standard();
    assert!(chain.set_bypass(0, true));
    client
        .submit(EngineCommand::SetMasterChain(Box::new(chain)))
        .unwrap();
    match queue.try_recv() {
        Some(EngineCommand::SetMasterChain(got)) => {
            assert!(got.blocks()[0].bypassed());
        }
        other => panic!("chain was {other:?}"),
    }
}

fn exercise_scene_replace(client: &mut ControlClient, queue: &crate::rt::CommandQueue) {
    let mut edited = Scene::empty("attached");
    edited.master.set_fader_db(-6.0);
    edited.strips.push(omamix_core::Strip::new(
        1,
        "voice",
        omamix_core::route::SourceKind::DefaultSource,
    ));
    edited.strips[0].fader_db = -3.0;
    client
        .submit(EngineCommand::ReplaceScene(Box::new(edited)))
        .unwrap();
    match queue.try_recv() {
        Some(EngineCommand::ReplaceScene(got)) => {
            assert!((got.master.fader_db() - (-6.0)).abs() < 1.0e-4);
            assert!((got.strips[0].fader_db - (-3.0)).abs() < 1.0e-4);
            assert_eq!(got.strips[0].name, "voice");
        }
        other => panic!("replace was {other:?}"),
    }
    let again = client.hello().unwrap();
    assert!((again.master.fader_db() - (-6.0)).abs() < 1.0e-4);
    assert!((again.strips[0].fader_db - (-3.0)).abs() < 1.0e-4);
}

fn exercise_levels(
    path: &Path,
    queue: &crate::rt::CommandQueue,
    state: &ControlState,
    before: f32,
) {
    let mut client = ControlClient::connect(path).unwrap();
    let again = client.hello().unwrap();
    let sample = sample_levels(before);
    state.publish(again, sample);
    let got = client.levels().unwrap();
    assert!(got.published);
    assert!(got.catalog_ready);
    assert!((got.master_peak - before).abs() < 1.0e-4);
    assert!((got.master_rms - (before - 3.0)).abs() < 1.0e-4);
    assert_eq!(got.sample_rate, 48_000);
    assert_eq!(got.quantum, 1024);
    assert_eq!(got.default_source.as_deref(), Some("private-source"));
    assert_eq!(got.strips, vec![(1, -20.0, -23.0)]);
    assert_eq!(got.strip_slots, vec![(1, 4)]);
    assert_eq!(got.catalog.len(), 1);
    assert_eq!(got.catalog[0].node_name, "node-a");
    assert_eq!(got.sinks[0].node_name, "sink-a");
    assert_eq!(got.failure.as_deref(), Some("none yet"));
    drop(client);
    let session_client = ControlClient::connect(path).unwrap();
    let mut session = ControlSession::start(session_client);
    let mut saw = false;
    for _ in 0..40 {
        if (session.levels().master_peak - before).abs() < 1.0e-3 {
            saw = true;
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    assert!(saw, "attached session did not see the mix level");
    session
        .submit(EngineCommand::SetMasterFaderDb(-6.0))
        .unwrap();
    assert!(matches!(
        queue.try_recv(),
        Some(EngineCommand::SetMasterFaderDb(_))
    ));
    session.disconnect();
    assert!(queue.try_recv().is_none());
}

struct BurstFeed {
    pops: AtomicU64,
    discards: AtomicU64,
}

impl BurstFeed {
    fn new() -> Self {
        Self {
            pops: AtomicU64::new(0),
            discards: AtomicU64::new(0),
        }
    }

    fn pops(&self) -> u64 {
        self.pops.load(Ordering::Relaxed)
    }

    fn discards(&self) -> u64 {
        self.discards.load(Ordering::Relaxed)
    }

    fn fill(left: &mut [f32], right: &mut [f32]) -> usize {
        let count = left.len().min(right.len());
        for index in 0..count {
            left[index] = 0.1;
            right[index] = -0.1;
        }
        count
    }
}

impl display::ScopeFeed for BurstFeed {
    fn sample_rate(&self) -> u32 {
        48_000
    }

    fn pop_master(&self, left: &mut [f32], right: &mut [f32]) -> usize {
        self.pops.fetch_add(1, Ordering::Relaxed);
        Self::fill(left, right)
    }

    fn pop_strip(&self, _slot: u16, left: &mut [f32], right: &mut [f32]) -> usize {
        self.pops.fetch_add(1, Ordering::Relaxed);
        Self::fill(left, right)
    }

    fn discard_master(&self) {
        self.discards.fetch_add(1, Ordering::Relaxed);
    }

    fn discard_strips(&self) {
        self.discards.fetch_add(1, Ordering::Relaxed);
    }

    fn discard_strip(&self, _slot: u16) {
        self.discards.fetch_add(1, Ordering::Relaxed);
    }
}

fn legacy_levels_body(body: &str) -> bool {
    for line in body.split('\n') {
        if line.is_empty() {
            continue;
        }
        let ok = line.starts_with("published=")
            || line.starts_with("mix_minus=")
            || line.starts_with("minus\t")
            || line.starts_with("ready=")
            || line.starts_with("failure=")
            || line.starts_with("master_peak=")
            || line.starts_with("master_rms=")
            || line.starts_with("master_clip=")
            || line.starts_with("master_gr=")
            || line.starts_with("master_limit_gr=")
            || line.starts_with("xruns=")
            || line.starts_with("listen_underruns=")
            || line.starts_with("listen_overruns=")
            || line.starts_with("listen_fill=")
            || line.starts_with("listen_rate_fault=")
            || line.starts_with("rate=")
            || line.starts_with("quantum=")
            || line.starts_with("default=")
            || line.starts_with("strip\t")
            || line.starts_with("clip\t")
            || line.starts_with("gr\t")
            || line.starts_with("slot\t")
            || line.starts_with("muted\t")
            || line.starts_with("node\t")
            || line.starts_with("sink\t");
        if !ok {
            return false;
        }
    }
    true
}

fn exercise_displays(dir: &Path) {
    let path = dir.join("disp.sock");
    let state = ControlState::new(
        Scene::empty("disp"),
        crate::rt::CommandQueue::new().sender(),
    );
    let feed = Arc::new(BurstFeed::new());
    state.attach_feed(Arc::clone(&feed) as Arc<dyn display::ScopeFeed>);
    let mut levels = sample_levels(-20.0);
    levels.momentary_lufs = -12.0;
    levels.short_term_lufs = -14.0;
    levels.sample_peak = -6.0;
    levels.master_scope_l = vec![0.5; SCOPE_FRAMES];
    levels.strip_slots = (0..omamix_core::params::STRIP_SLOT_COUNT)
        .map(|index| ((index as u64) + 1, index as u16))
        .collect();
    state.publish(Scene::empty("disp"), levels);
    assert!(!state.consumer_running());
    state.discard_if_idle();
    assert!(feed.discards() >= 2, "idle discard {}", feed.discards());
    assert_eq!(feed.pops(), 0);
    let plain = encode_levels(&state.levels());
    assert!(legacy_levels_body(&plain), "{plain}");
    assert!(!plain.contains("momentary"));
    assert!(!plain.contains("sample_peak"));
    assert!(!plain.contains("scope\t"));
    let decoded = decode_levels(&plain).unwrap();
    assert!(decoded.momentary_lufs.is_infinite());
    assert!(decoded.short_term_lufs.is_infinite());
    assert!(decoded.sample_peak.is_infinite());
    assert!(decoded.master_scope_l.is_empty());
    assert!(decoded.strip_scopes.is_empty());
    let wide = wide_snapshot();
    let encoded = encode_levels_for(
        &wide,
        &DisplayAsk {
            lufs: true,
            scope: true,
            strips: (1..=80).collect(),
        },
    );
    assert!(encoded.len() < MAX_FRAME, "frame {}", encoded.len());
    assert!(!legacy_levels_body(&encoded));
    let wide_decoded = decode_levels(&encoded).unwrap();
    assert_eq!(wide_decoded.master_scope_l.len(), SCOPE_SNAPSHOT_POINTS);
    assert_eq!(wide_decoded.master_scope_r.len(), SCOPE_SNAPSHOT_POINTS);
    assert!(wide_decoded.strip_scopes.len() <= omamix_core::params::STRIP_SLOT_COUNT);
    assert!(
        wide_decoded
            .strip_scopes
            .iter()
            .all(|(_, left, right)| left.len() <= SCOPE_SNAPSHOT_POINTS
                && right.len() <= SCOPE_SNAPSHOT_POINTS)
    );
    const _: () = assert!(SCOPE_SNAPSHOT_POINTS <= SCOPE_FRAMES);
    let server = ControlServer::bind(&path, Arc::clone(&state)).unwrap();
    let mut old = ControlClient::connect(&path).unwrap();
    let raw = old.roundtrip("levels").unwrap();
    let body = raw.strip_prefix("levels\n").unwrap();
    assert!(legacy_levels_body(body), "{body}");
    assert!(!state.consumer_running());
    assert_eq!(feed.pops(), 0);
    let ask = DisplayAsk {
        lufs: true,
        scope: true,
        strips: (1..=80).collect(),
    };
    let mut client = ControlClient::connect(&path).unwrap();
    let mut saw = false;
    let mut got_len = 0;
    for _ in 0..40 {
        let got = client.levels_v2(&ask).unwrap();
        got_len = got.master_scope_l.len();
        if got_len == SCOPE_SNAPSHOT_POINTS {
            assert_eq!(got.master_scope_r.len(), SCOPE_SNAPSHOT_POINTS);
            assert!(!got.strip_scopes.is_empty());
            assert!(got.strip_scopes.len() <= omamix_core::params::STRIP_SLOT_COUNT);
            assert!(got.strip_scopes.iter().all(|(_, left, right)| {
                left.len() <= SCOPE_SNAPSHOT_POINTS && right.len() <= SCOPE_SNAPSHOT_POINTS
            }));
            saw = true;
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    assert!(saw, "snapshot len {got_len}");
    assert!(state.consumer_running());
    assert!(feed.pops() > 0);
    let raw_old = old.roundtrip("levels").unwrap();
    let old_body = raw_old.strip_prefix("levels\n").unwrap();
    assert!(legacy_levels_body(old_body), "{old_body}");
    assert!(!old_body.contains("momentary"));
    assert!(state.consumer_running());
    let mut second = ControlClient::connect(&path).unwrap();
    second.levels_v2(&ask).unwrap();
    client.levels_v2(&ask).unwrap();
    assert!(state.consumer_running());
    client.levels_v2(&DisplayAsk::off()).unwrap();
    assert!(
        state.consumer_running(),
        "one subscriber should keep the thread"
    );
    drop(second);
    let mut stopped = false;
    for _ in 0..40 {
        if !state.consumer_running() {
            stopped = true;
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    assert!(
        stopped,
        "the thread stayed up after the last subscriber left"
    );
    let pops = feed.pops();
    thread::sleep(Duration::from_millis(40));
    assert_eq!(feed.pops(), pops);
    drop(client);
    drop(old);
    drop(server);
}

fn wide_snapshot() -> Levels {
    let mut levels = sample_levels(-20.0);
    levels.momentary_lufs = -20.0;
    levels.short_term_lufs = -20.0;
    levels.sample_peak = -20.0;
    levels.master_scope_l = vec![0.1; SCOPE_FRAMES];
    levels.master_scope_r = vec![0.1; SCOPE_FRAMES];
    for index in 0..omamix_core::params::STRIP_SLOT_COUNT {
        levels.strip_scopes.push((
            (index as u64) + 1,
            vec![0.1; SCOPE_FRAMES],
            vec![-0.1; SCOPE_FRAMES],
        ));
    }
    levels
}

fn sample_levels(before: f32) -> Levels {
    let mut sample = Levels::silent();
    sample.published = true;
    sample.catalog_ready = true;
    sample.master_peak = before;
    sample.master_rms = before - 3.0;
    sample.master_gr = -1.5;
    sample.sample_rate = 48_000;
    sample.quantum = 1024;
    sample.default_source = Some("private-source".to_string());
    sample.strips.push((1, -20.0, -23.0));
    sample.strip_gr.push((1, -2.0));
    sample.strip_slots.push((1, 4));
    sample.strip_muted.push((1, false));
    sample.catalog.push(ListedNode {
        kind: ListedKind::Device,
        node_name: "node-a".to_string(),
        description: "A node".to_string(),
        application_name: String::new(),
        binary: String::new(),
        form_factor: String::new(),
        device_id: String::new(),
        bus: String::new(),
        bluez_profile: String::new(),
    });
    sample.sinks.push(ListedSink {
        node_name: "sink-a".to_string(),
        description: "A sink".to_string(),
        ..ListedSink::default()
    });
    sample.failure = Some("none yet".to_string());
    sample
}

fn exercise_socket_mode(dir: &Path) {
    let ours = rustix::process::geteuid();
    assert!(peer_uid_allowed(Some(ours)));
    assert!(!peer_uid_allowed(Some(rustix::process::Uid::from_raw(
        ours.as_raw().wrapping_add(1)
    ))));
    assert!(!peer_uid_allowed(None));
    if ours.is_root() {
        assert!(!peer_uid_allowed(Some(rustix::process::Uid::from_raw(1))));
    } else {
        assert!(!peer_uid_allowed(Some(rustix::process::Uid::ROOT)));
    }
    let path = dir.join("mode.sock");
    let wide = Arc::new(AtomicBool::new(false));
    let stop = Arc::new(AtomicBool::new(false));
    let watch_path = path.clone();
    let watch_wide = Arc::clone(&wide);
    let watch_stop = Arc::clone(&stop);
    let watcher = thread::spawn(move || {
        while !watch_stop.load(Ordering::Relaxed) {
            if let Ok(meta) = fs::symlink_metadata(&watch_path)
                && meta.permissions().mode() & 0o777 & !0o600 != 0
            {
                watch_wide.store(true, Ordering::Relaxed);
            }
        }
    });
    let _umask = UmaskGuard::clear();
    for index in 0..8 {
        let state = ControlState::new(
            Scene::empty("mode"),
            crate::rt::CommandQueue::new().sender(),
        );
        let server = ControlServer::bind(&path, state).unwrap();
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "{index}");
        let lock_mode = fs::metadata(socket_lock_path(&path))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(lock_mode, 0o600);
        if index == 0 {
            let mut client = ControlClient::connect(&path).unwrap();
            assert_eq!(client.hello().unwrap().name, "mode");
        }
        drop(server);
    }
    let now = rustix::process::umask(rustix::fs::Mode::from_raw_mode(0));
    assert_eq!(now.as_raw_mode(), 0);
    stop.store(true, Ordering::Relaxed);
    watcher.join().unwrap();
    assert!(!wide.load(Ordering::Relaxed));
}

fn exercise_one_listener(dir: &Path) {
    let foreign_path = dir.join("foreign.sock");
    let foreign = UnixListener::bind(&foreign_path).unwrap();
    let foreign_state = ControlState::new(
        Scene::empty("foreign"),
        crate::rt::CommandQueue::new().sender(),
    );
    match ControlServer::bind(&foreign_path, foreign_state) {
        Err(err) => assert!(err.to_string().contains("already listening")),
        Ok(_) => panic!("a live socket should be refused"),
    }
    drop(foreign);
    let _ = fs::remove_file(&foreign_path);
    let path = dir.join("dual.sock");
    let stale = UnixListener::bind(&path).unwrap();
    drop(stale);
    let state = ControlState::new(
        Scene::empty("dual"),
        crate::rt::CommandQueue::new().sender(),
    );
    let path_a = path.clone();
    let state_a = Arc::clone(&state);
    let first = thread::spawn(move || ControlServer::bind(&path_a, state_a));
    let path_b = path.clone();
    let state_b = Arc::clone(&state);
    let second = thread::spawn(move || ControlServer::bind(&path_b, state_b));
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        let finished = usize::from(first.is_finished()) + usize::from(second.is_finished());
        if finished >= 1 {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    thread::sleep(Duration::from_millis(100));
    let finished = usize::from(first.is_finished()) + usize::from(second.is_finished());
    assert_eq!(finished, 1);
    let (ready, waiting) = if first.is_finished() {
        (first, second)
    } else {
        (second, first)
    };
    let server = ready.join().unwrap().unwrap();
    let mut client = ControlClient::connect(&path).unwrap();
    assert_eq!(client.hello().unwrap().name, "dual");
    drop(client);
    let late_path = path.clone();
    let late_state = Arc::clone(&state);
    let late = thread::spawn(move || ControlServer::bind(&late_path, late_state));
    thread::sleep(Duration::from_millis(200));
    assert!(!late.is_finished());
    assert!(!waiting.is_finished());
    drop(server);
    release_starters(&path, [waiting, late]);
}

fn release_starters(path: &Path, starters: [JoinHandle<Result<ControlServer, ControlError>>; 2]) {
    let [first, second] = starters;
    let mut pending = [Some(first), Some(second)];
    let mut saw = 0;
    let deadline = Instant::now() + Duration::from_secs(2);
    while pending.iter().any(|slot| slot.is_some()) {
        if Instant::now() > deadline {
            panic!("a starter stayed blocked after the lock was released");
        }
        for slot in &mut pending {
            let Some(handle) = slot.take_if(|handle| handle.is_finished()) else {
                continue;
            };
            let next = handle.join().unwrap().unwrap();
            let mut client = ControlClient::connect(path).unwrap();
            assert_eq!(client.hello().unwrap().name, "dual");
            drop(client);
            drop(next);
            saw += 1;
        }
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(saw, 2);
}

fn exercise_shutdown_bound(dir: &Path) {
    exercise_unread_shutdown(dir);
    exercise_dribble_shutdown(dir);
}

fn exercise_unread_shutdown(dir: &Path) {
    let path = dir.join("hang.sock");
    let state = ControlState::new(
        Scene::empty("hang"),
        crate::rt::CommandQueue::new().sender(),
    );
    let server = ControlServer::bind(&path, state).unwrap();
    let stream = UnixStream::connect(&path).unwrap();
    let worker = thread::spawn(move || pump_until_error(stream));
    thread::sleep(Duration::from_millis(200));
    let started = Instant::now();
    drop(server);
    let elapsed = started.elapsed();
    let _ = worker.join();
    assert!(
        elapsed < Duration::from_millis(1000),
        "shutdown waited {elapsed:?}"
    );
}

fn pump_until_error(mut stream: UnixStream) {
    let payload = b"hello";
    let mut frame = (payload.len() as u32).to_le_bytes().to_vec();
    frame.extend_from_slice(payload);
    loop {
        if stream.write_all(&frame).is_err() {
            break;
        }
    }
}

fn exercise_dribble_shutdown(dir: &Path) {
    let path = dir.join("dribble.sock");
    let state = ControlState::new(
        Scene::empty("dribble"),
        crate::rt::CommandQueue::new().sender(),
    );
    let server = ControlServer::bind(&path, state).unwrap();
    let stream = UnixStream::connect(&path).unwrap();
    let worker = thread::spawn(move || {
        let mut stream = stream;
        let mut piece = 1u32.to_le_bytes().to_vec();
        piece.push(b'h');
        loop {
            if stream.write_all(&piece).is_err() {
                break;
            }
            thread::sleep(Duration::from_millis(50));
        }
    });
    thread::sleep(Duration::from_millis(120));
    let started = Instant::now();
    drop(server);
    let elapsed = started.elapsed();
    let _ = worker.join();
    assert!(
        elapsed < Duration::from_millis(1000),
        "dribble shutdown waited {elapsed:?}"
    );
}

fn exercise_stale_socket(path: &Path, state: Arc<ControlState>) {
    let stale = UnixListener::bind(path).unwrap();
    drop(stale);
    let recovered = ControlServer::bind(path, state).unwrap();
    assert_eq!(
        fs::metadata(path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    drop(recovered);
    assert!(fs::symlink_metadata(path).is_err());
}

struct DirGuard(PathBuf);

impl Drop for DirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[cfg(test)]
mod levels_protocol_tests {
    use super::*;

    #[test]
    fn delivery_counters_round_trip_and_an_older_body_stays_silent() {
        let mut levels = Levels::silent();
        levels.null_cycles = 4;
        levels.short_cycles = 2;
        levels.nonfinite = 1;
        levels.quantum_changes = 3;
        levels.peer_rates.push((9, 44_100));
        levels.double_capture.push("Recorder".to_string());
        let text = encode_levels(&levels);
        assert!(text.contains("null_cycles=4"), "{text}");
        assert!(text.contains("double_capture=Recorder"), "{text}");
        assert!(text.contains("peer_rate\t9\t44100"), "{text}");
        let decoded = decode_levels(&text).unwrap();
        assert_eq!(decoded.null_cycles, 4);
        assert_eq!(decoded.short_cycles, 2);
        assert_eq!(decoded.nonfinite, 1);
        assert_eq!(decoded.quantum_changes, 3);
        assert_eq!(decoded.peer_rates, vec![(9, 44_100)]);
        assert_eq!(decoded.double_capture, vec!["Recorder".to_string()]);
        let older = decode_levels("published=1\nready=1\nrate=48000\nquantum=1024\n").unwrap();
        assert_eq!(older.null_cycles, 0);
        assert!(older.double_capture.is_empty());
        assert_eq!(older.sample_rate, 48_000);
        assert_eq!(older.master_clip, 0);
        assert!(older.strip_clips.is_empty());
    }

    #[test]
    fn clip_counts_round_trip_and_absent_lines_are_zero() {
        let mut levels = sample_levels(-20.0);
        levels.master_clip = 4;
        levels.strip_clips.push((1, 7));
        let encoded = encode_levels(&levels);
        assert!(encoded.contains("master_clip=4"), "{encoded}");
        assert!(encoded.contains("clip\t1\t7"), "{encoded}");
        let decoded = decode_levels(&encoded).unwrap();
        assert_eq!(decoded.master_clip, 4);
        assert_eq!(decoded.strip_clips, vec![(1, 7)]);
        let older = decode_levels("published=1\nready=1\nmaster_peak=ff800000\n").unwrap();
        assert_eq!(older.master_clip, 0);
        assert!(older.strip_clips.is_empty());
    }

    fn encode_levels_legacy(levels: &Levels) -> String {
        let mut lines = Vec::new();
        lines.push(format!("published={}", flag(levels.published)));
        lines.push(format!("ready={}", flag(levels.catalog_ready)));
        lines.push(format!(
            "failure={}",
            levels
                .failure
                .as_deref()
                .unwrap_or("")
                .replace(['\n', '\r'], " ")
        ));
        lines.push(format!("master_peak={}", hex_f32(levels.master_peak)));
        lines.push(format!("master_rms={}", hex_f32(levels.master_rms)));
        lines.push(format!("master_gr={}", hex_f32(levels.master_gr)));
        lines.push(format!("rate={}", levels.sample_rate));
        lines.push(format!("quantum={}", levels.quantum));
        lines.push(format!(
            "default={}",
            levels
                .default_source
                .as_deref()
                .unwrap_or("")
                .replace(['\n', '\r', '\t'], " ")
        ));
        lines.join("\n")
    }

    #[test]
    fn levels_fail_on_old_round_trip_both_ways() {
        let legacy = encode_levels_legacy(&Levels::silent());
        assert!(legacy_levels_body(&legacy), "{legacy}");
        let from_legacy = decode_levels(&legacy).unwrap();
        assert_eq!(from_legacy.xruns, 0);
        assert_eq!(from_legacy.master_limit_gr, 0.0);

        let mut modern = Levels::silent();
        modern.xruns = 4;
        modern.master_limit_gr = -1.25;
        let encoded = encode_levels(&modern);
        assert!(legacy_levels_body(&encoded), "{encoded}");
        let round = decode_levels(&encoded).unwrap();
        assert_eq!(round.xruns, 4);
        assert!((round.master_limit_gr - -1.25).abs() < 1.0e-6);

        let again = decode_levels(&legacy).unwrap();
        assert_eq!(again.xruns, 0);
        assert_eq!(again.master_limit_gr, 0.0);
    }

    #[test]
    fn strip_routes_round_trip_and_absent_lines_are_empty() {
        let mut levels = sample_levels(-12.0);
        levels.strip_routes = vec![
            (1, RouteState::Routed),
            (4, RouteState::CouldNotMove),
            (9, RouteState::ReleasedLoopGuard),
        ];
        let encoded = encode_levels(&levels);
        assert!(encoded.contains("route\t1\trouted"));
        assert!(encoded.contains("route\t4\tpinned"));
        assert!(encoded.contains("route\t9\tloop"));
        let decoded = decode_levels(&encoded).unwrap();
        assert_eq!(decoded.strip_routes, levels.strip_routes);
        assert_eq!(decoded.xruns, levels.xruns);
        assert_eq!(decoded.default_source, levels.default_source);
        let bare = encoded
            .lines()
            .filter(|line| !line.starts_with("route\t"))
            .collect::<Vec<_>>()
            .join("\n");
        let old = decode_levels(&bare).unwrap();
        assert!(old.strip_routes.is_empty());
        assert_eq!(old.strips, levels.strips);
        assert_eq!(old.sinks, levels.sinks);
        let without = encode_levels(&sample_levels(-12.0));
        assert!(!without.lines().any(|line| line.starts_with("route\t")));
        assert!(decode_levels(&without).unwrap().strip_routes.is_empty());
    }

    #[test]
    fn mix_mic_listeners_round_trip_and_absent_is_zero() {
        let mut levels = sample_levels(-12.0);
        levels.mix_mic_listeners = 3;
        levels.sinks[0].form_factor = "headset".into();
        levels.sinks[0].device_id = "dev-1".into();
        levels.sinks[0].bus = "usb".into();
        levels.catalog[0].form_factor = "headset".into();
        levels.catalog[0].device_id = "dev-1".into();
        levels.catalog[0].bus = "usb".into();
        let encoded = encode_levels(&levels);
        assert!(encoded.contains("listeners=3"));
        let decoded = decode_levels(&encoded).unwrap();
        assert_eq!(decoded.mix_mic_listeners, 3);
        assert_eq!(decoded.sinks[0].form_factor, "headset");
        assert_eq!(decoded.sinks[0].device_id, "dev-1");
        assert_eq!(decoded.sinks[0].bus, "usb");
        assert!(decoded.sinks[0].bluez_profile.is_empty());
        assert_eq!(decoded.catalog[0].device_id, "dev-1");
        assert_eq!(decoded.catalog[0].form_factor, "headset");
        assert_eq!(decoded.catalog[0].bus, "usb");
        let node_line = encoded
            .lines()
            .find(|line| line.starts_with("node\t"))
            .unwrap();
        assert_eq!(node_line, "node\tdevice\tnode-a\tA node\tdevice:node-a");
        assert!(encoded.contains("noderole\tdevice:node-a\theadset\tdev-1\tusb\t"));
        assert!(
            encoded.contains("sink\tsink-a\tA sink\n")
                || encoded.lines().any(|line| line == "sink\tsink-a\tA sink")
        );
        assert!(encoded.contains("sinkrole\tsink-a\theadset\tdev-1\tusb\t"));
        let old_client = encoded
            .lines()
            .filter(|line| {
                !line.starts_with("noderole\t")
                    && !line.starts_with("sinkrole\t")
                    && !line.starts_with("listeners=")
            })
            .collect::<Vec<_>>()
            .join("\n");
        let old = decode_levels(&old_client).unwrap();
        assert_eq!(old.catalog[0].node_name, "node-a");
        assert!(old.catalog[0].form_factor.is_empty());
        assert!(old.catalog[0].device_id.is_empty());
        assert_eq!(old.sinks[0].description, "A sink");
        assert!(old.sinks[0].form_factor.is_empty());
        assert_eq!(old.mix_mic_listeners, 0);
        let bare = encoded
            .lines()
            .filter(|line| !line.starts_with("listeners="))
            .collect::<Vec<_>>()
            .join("\n");
        let old = decode_levels(&bare).unwrap();
        assert_eq!(old.mix_mic_listeners, 0);
        assert_eq!(old.strips, levels.strips);
        let legacy_sink = decode_levels("published=1\nsink\tsink-a\tA sink\n").unwrap();
        assert_eq!(legacy_sink.mix_mic_listeners, 0);
        assert!(legacy_sink.sinks[0].form_factor.is_empty());
        assert!(legacy_sink.sinks[0].device_id.is_empty());
        assert!(legacy_sink.sinks[0].bus.is_empty());
        assert!(legacy_sink.sinks[0].bluez_profile.is_empty());
        let legacy_node =
            decode_levels("published=1\nnode\tdevice\tnode-a\tA node\tdevice:node-a\n").unwrap();
        assert!(legacy_node.catalog[0].device_id.is_empty());
        assert!(legacy_node.catalog[0].form_factor.is_empty());
    }

    #[test]
    fn levels_unknown_line_decodes() {
        let mut modern = Levels::silent();
        modern.xruns = 2;
        let mut body = encode_levels(&modern);
        body.push_str("\nfuture_lra=-14.0\n");
        assert!(!legacy_levels_body(&body));
        let decoded = decode_levels(&body).unwrap();
        assert_eq!(decoded.xruns, 2);
    }

    #[test]
    fn listen_exclude_command_and_status_round_trip() {
        let on = encode_command(&EngineCommand::SetStripParam {
            slot: 3,
            update: StripParamUpdate::ListenExclude(true),
        })
        .unwrap();
        let off = encode_command(&EngineCommand::SetStripParam {
            slot: 3,
            update: StripParamUpdate::ListenExclude(false),
        })
        .unwrap();
        assert_eq!(on, "strip-param\n3\nlisten-exclude\n1");
        assert_eq!(off, "strip-param\n3\nlisten-exclude\n0");
        assert_eq!(
            decode_command(&on).unwrap(),
            EngineCommand::SetStripParam {
                slot: 3,
                update: StripParamUpdate::ListenExclude(true),
            }
        );
        assert_eq!(
            decode_command(&off).unwrap(),
            EngineCommand::SetStripParam {
                slot: 3,
                update: StripParamUpdate::ListenExclude(false),
            }
        );
        let mut levels = Levels::silent();
        levels.listen_exclude.push((7, true));
        levels.listen_exclude.push((8, false));
        let encoded = encode_levels(&levels);
        assert!(encoded.contains("listen_out\t7\t1"), "{encoded}");
        assert!(encoded.contains("listen_out\t8\t0"), "{encoded}");
        let decoded = decode_levels(&encoded).unwrap();
        assert!(decoded.listen_exclude_known);
        assert_eq!(decoded.listen_exclude, levels.listen_exclude);
        let older = decode_levels("published=1\nready=1\nrate=48000\n").unwrap();
        assert!(!older.listen_exclude_known);
        assert!(older.listen_exclude.is_empty());
    }

    #[test]
    fn record_command_round_trip() {
        let on = encode_command(&EngineCommand::SetRecord(true)).unwrap();
        let off = encode_command(&EngineCommand::SetRecord(false)).unwrap();
        assert_eq!(on, "record\n1");
        assert_eq!(off, "record\n0");
        assert_eq!(decode_command(&on).unwrap(), EngineCommand::SetRecord(true));
        assert_eq!(
            decode_command(&off).unwrap(),
            EngineCommand::SetRecord(false)
        );
    }

    #[test]
    fn levels_record_round_trip() {
        let mut levels = Levels::silent();
        levels.record = omamix_core::record::RecordStatus {
            state: omamix_core::record::RecordState::Recording,
            frames: 48_000,
            rate: 48_000,
            dropped: 3,
            path: "omamix-19700101-000000.wav".to_string(),
            message: "kept".to_string(),
        };
        let decoded = decode_levels(&encode_levels(&levels)).unwrap();
        assert_eq!(decoded.record, levels.record);
        levels.record.path = "a\u{1}b".to_string();
        levels.record.message = "c\nd".to_string();
        let encoded = encode_levels(&levels);
        assert!(!encoded.contains('\u{1}'));
        let decoded = decode_levels(&encoded).unwrap();
        assert_eq!(decoded.record.path, "a?b");
        assert_eq!(decoded.record.message, "c?d");
        let raw = "record_path=a\u{1}b\nrecord=recording\n";
        let decoded = decode_levels(raw).unwrap();
        assert_eq!(decoded.record.path, "a?b");
        assert_eq!(
            decoded.record.state,
            omamix_core::record::RecordState::Recording
        );
    }

    #[test]
    fn levels_without_record_line_is_idle() {
        let mut levels = Levels::silent();
        levels.record.state = omamix_core::record::RecordState::Recording;
        levels.record.frames = 9;
        levels.xruns = 4;
        let body = encode_levels(&levels)
            .lines()
            .filter(|line| !line.starts_with("record"))
            .collect::<Vec<_>>()
            .join("\n");
        let decoded = decode_levels(&body).unwrap();
        assert_eq!(decoded.record, omamix_core::record::RecordStatus::idle());
        assert_eq!(decoded.xruns, 4);
    }

    #[test]
    fn levels_malformed_known_line_errors() {
        let body = "published=1\nmaster_peak=not-a-float\n";
        assert!(decode_levels(body).is_err());
    }

    #[test]
    fn levels_integrated_lufs_round_trip() {
        let legacy = encode_levels_legacy(&Levels::silent());
        assert!(decode_levels(&legacy).unwrap().integrated_lufs.is_none());

        let mut absent = Levels::silent();
        absent.momentary_lufs = -20.0;
        absent.short_term_lufs = -21.0;
        let encoded_absent = encode_levels_for(
            &absent,
            &DisplayAsk {
                lufs: true,
                scope: false,
                strips: Vec::new(),
            },
        );
        assert!(
            !encoded_absent.contains("integrated_lufs="),
            "{encoded_absent}"
        );
        let decoded_absent = decode_levels(&encoded_absent).unwrap();
        assert!(decoded_absent.integrated_lufs.is_none());
        assert!((decoded_absent.momentary_lufs - (-20.0)).abs() < 1.0e-6);

        let mut present = absent;
        present.integrated_lufs = Some(-23.0);
        let encoded = encode_levels_for(
            &present,
            &DisplayAsk {
                lufs: true,
                scope: false,
                strips: Vec::new(),
            },
        );
        assert!(encoded.contains("integrated_lufs="), "{encoded}");
        let decoded = decode_levels(&encoded).unwrap();
        assert_eq!(
            decoded.integrated_lufs.map(f32::to_bits),
            Some((-23.0f32).to_bits())
        );
        let plain = encode_levels(&present);
        assert!(!plain.contains("integrated_lufs="), "{plain}");
        assert!(decode_levels(&plain).unwrap().integrated_lufs.is_none());

        let mut bad = encode_levels(&Levels::silent());
        bad.push_str("\nintegrated_lufs=zz\n");
        assert!(decode_levels(&bad).is_err());
    }

    #[test]
    fn set_strip_mute_updates_the_published_scene() {
        let dir = omamix_core::test_temp_dir("set_strip_mute_updates_the_published_scene");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("omamix.sock");
        let mut scene = Scene::empty("service");
        scene.strips.push(omamix_core::Strip::new(
            4,
            "voice",
            omamix_core::route::SourceKind::DefaultSource,
        ));
        let queue = crate::rt::CommandQueue::new();
        let state = ControlState::new(scene, queue.sender());
        let server = ControlServer::bind(&path, Arc::clone(&state)).unwrap();
        let mut client = ControlClient::connect(&path).unwrap();
        client
            .submit(EngineCommand::SetStripParam {
                slot: 0,
                update: StripParamUpdate::Mute(true),
            })
            .unwrap();
        assert!(
            state.scene().strips[0].mute,
            "published scene mute stayed false"
        );
        match queue.try_recv() {
            Some(EngineCommand::SetStripParam { slot, update }) => {
                assert_eq!(slot, 0);
                assert_eq!(update, StripParamUpdate::Mute(true));
            }
            other => panic!("mute command was {other:?}"),
        }
        let hello = client.hello().unwrap();
        assert!(hello.strips[0].mute, "hello mute stayed false");
        assert!(
            state.scene_epoch() >= 1,
            "scene epoch {}",
            state.scene_epoch()
        );
        let levels = client.levels_v2(&DisplayAsk::off()).expect("levels v2");
        assert!(
            levels.scene_epoch >= 1,
            "scene epoch {}",
            levels.scene_epoch
        );
        let saved = state
            .take_autosave(std::time::Duration::ZERO)
            .expect("mute should mark the scene dirty");
        assert!(saved.strips[0].mute);
        let mut stale = state.scene();
        stale.strips[0].mute = false;
        state.publish(stale, Levels::silent());
        assert!(
            state.scene().strips[0].mute,
            "a later publish cleared the socket mute"
        );
        assert!(client.hello().unwrap().strips[0].mute);
        let mut caught = state.scene();
        caught.strips[0].mute = true;
        state.publish(caught, Levels::silent());
        let mut later = state.scene();
        later.strips[0].mute = false;
        state.publish(later, Levels::silent());
        assert!(!state.scene().strips[0].mute);
        assert!(client.submit(EngineCommand::Shutdown).is_err());
        drop(client);
        drop(server);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn reset_integrated_does_not_queue_an_engine_command() {
        let queue = crate::rt::CommandQueue::new();
        let state = ControlState::new(Scene::empty("integrated"), queue.sender());
        let reply = dispatch("reset-integrated", &state, 1);
        assert_eq!(reply, "ok");
        assert!(queue.try_recv().is_none());
        let unknown = dispatch("command\nreset-integrated", &state, 1);
        assert!(unknown.starts_with("err\n"), "{unknown}");
        assert!(queue.try_recv().is_none());
    }
}

#[cfg(test)]
mod preset_protocol_tests {
    use super::*;
    use omamix_core::params::StripParamUpdate;
    use omamix_core::route::SourceKind;
    use std::sync::Barrier;
    use std::time::Duration;

    fn queue_and_state(name: &str) -> (crate::rt::CommandQueue, Arc<ControlState>) {
        let queue = crate::rt::CommandQueue::new();
        let state = ControlState::new(Scene::empty(name), queue.sender());
        (queue, state)
    }

    fn drain(queue: &crate::rt::CommandQueue) -> Vec<EngineCommand> {
        let mut commands = Vec::new();
        while let Some(command) = queue.try_recv() {
            commands.push(command);
        }
        commands
    }

    fn preset_dir(label: &str) -> std::path::PathBuf {
        let dir = omamix_core::test_temp_dir(label);
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn save_preset(dir: &std::path::Path, name: &str, scene: &Scene) {
        omamix_core::save_scene_file(&dir.join(format!("{name}.toml")), scene).unwrap();
    }

    fn capture_scene(name: &str, muted: bool) -> Scene {
        let mut scene = Scene::empty(name);
        let mut strip = omamix_core::Strip::new(
            3,
            "mic",
            SourceKind::CaptureDevice {
                node_name: "node-a".into(),
            },
        );
        strip.mute = muted;
        scene.strips.push(strip);
        scene
    }

    #[test]
    fn load_preset_replaces_the_scene_and_queues_one_replace() {
        let (queue, state) = queue_and_state("live");
        let dir = preset_dir("preset-load-replaces");
        let mut preset = capture_scene("Stream", false);
        preset.strips.push(omamix_core::Strip::new(
            4,
            "default",
            SourceKind::DefaultSource,
        ));
        save_preset(&dir, "Stream", &preset);
        state.set_preset_source(Some(PresetSource {
            dir: dir.clone(),
            auto_attach_default: false,
        }));
        assert_eq!(state.scene_epoch(), 0);
        assert_eq!(state.load_epoch(), 0);
        state.load_preset(1, "Stream").unwrap();
        assert_eq!(state.scene(), preset);
        assert_eq!(state.scene_epoch(), 1);
        assert_eq!(state.load_epoch(), 1);
        match drain(&queue).as_slice() {
            [EngineCommand::ReplaceScene(scene)] => assert_eq!(**scene, preset),
            other => panic!("queue was {other:?}"),
        }
        assert_eq!(state.take_autosave(Duration::ZERO).as_ref(), Some(&preset));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_preset_errors_leave_the_scene_and_queue_alone() {
        let (queue, state) = queue_and_state("live");
        let before = state.scene();
        let err = state.load_preset(1, "Stream").unwrap_err();
        assert_eq!(
            err.to_string(),
            "this service does not load presets. Nothing was changed"
        );
        assert_eq!(state.scene(), before);
        assert_eq!(state.scene_epoch(), 0);
        assert_eq!(state.load_epoch(), 0);
        assert!(state.take_autosave(Duration::ZERO).is_none());
        assert!(queue.try_recv().is_none());

        let dir = preset_dir("preset-load-errors");
        state.set_preset_source(Some(PresetSource {
            dir: dir.clone(),
            auto_attach_default: false,
        }));
        let err = state.load_preset(1, "../x").unwrap_err();
        assert_eq!(
            err.to_string(),
            "scene preset name is invalid. Nothing was changed"
        );
        let err = state.load_preset(1, "Gone").unwrap_err();
        assert_eq!(err.to_string(), "no preset named Gone. Nothing was changed");
        fs::write(dir.join("Bad.toml"), "{{{ not a scene").unwrap();
        let err = state.load_preset(1, "Bad").unwrap_err();
        assert!(
            err.to_string()
                .starts_with("preset Bad could not be read: scene file is invalid:"),
            "{err}"
        );
        assert!(err.to_string().ends_with(". Nothing was changed"), "{err}");
        assert_eq!(state.scene(), before);
        assert_eq!(state.scene_epoch(), 0);
        assert_eq!(state.load_epoch(), 0);
        assert!(state.take_autosave(Duration::ZERO).is_none());
        assert!(queue.try_recv().is_none());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn auto_attach_adds_a_default_strip_only_when_asked() {
        let dir = preset_dir("preset-auto-attach");
        let preset = capture_scene("Stream", false);
        save_preset(&dir, "Stream", &preset);
        let (queue, on) = queue_and_state("live");
        on.set_preset_source(Some(PresetSource {
            dir: dir.clone(),
            auto_attach_default: true,
        }));
        on.load_preset(1, "Stream").unwrap();
        let loaded = on.scene();
        assert!(
            loaded
                .strips
                .iter()
                .any(|strip| matches!(strip.source, SourceKind::DefaultSource))
        );
        assert_eq!(loaded.strips.len(), 2);
        match drain(&queue).as_slice() {
            [EngineCommand::ReplaceScene(scene)] => assert_eq!(scene.strips, loaded.strips),
            other => panic!("queue was {other:?}"),
        }
        let (queue, off) = queue_and_state("live");
        off.set_preset_source(Some(PresetSource {
            dir: dir.clone(),
            auto_attach_default: false,
        }));
        off.load_preset(1, "Stream").unwrap();
        assert_eq!(off.scene().strips, preset.strips);
        assert!(
            !off.scene()
                .strips
                .iter()
                .any(|strip| matches!(strip.source, SourceKind::DefaultSource))
        );
        let _ = drain(&queue);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_stale_client_cannot_write_until_hello() {
        let (queue, state) = queue_and_state("live");
        let dir = preset_dir("preset-stale-write");
        let preset = capture_scene("Stream", false);
        save_preset(&dir, "Stream", &preset);
        state.set_preset_source(Some(PresetSource {
            dir: dir.clone(),
            auto_attach_default: false,
        }));
        let old = state.hello_for(1);
        state.load_preset(2, "Stream").unwrap();
        assert!(drain(&queue).len() == 1);
        let refused = "the scene was replaced by a preset load. Fetch hello and retry";
        for command in [
            EngineCommand::ReplaceScene(Box::new(old.clone())),
            EngineCommand::SetStripParam {
                slot: 0,
                update: StripParamUpdate::Mute(true),
            },
            EngineCommand::SetMasterFaderDb(-3.0),
        ] {
            let err = state.submit_from(1, command).unwrap_err();
            assert_eq!(err.to_string(), refused);
            assert!(queue.try_recv().is_none());
        }
        assert_eq!(state.scene(), preset);
        let _ = state.hello_for(1);
        let mut next = preset.clone();
        next.name = "after-hello".into();
        state
            .submit_from(1, EngineCommand::ReplaceScene(Box::new(next.clone())))
            .unwrap();
        assert_eq!(state.scene().name, "after-hello");
        assert!(matches!(
            queue.try_recv(),
            Some(EngineCommand::ReplaceScene(_))
        ));

        state.load_preset(2, "Stream").unwrap();
        let _ = drain(&queue);
        state
            .submit_from(40, EngineCommand::SetMasterFaderDb(-4.0))
            .unwrap();
        assert_eq!(state.scene().master.fader_db(), -4.0);
        let _ = drain(&queue);

        let _ = state.hello_for(5);
        state.load_preset(2, "Stream").unwrap();
        let _ = drain(&queue);
        assert!(
            state
                .submit_from(5, EngineCommand::SetMasterFaderDb(1.0))
                .is_err()
        );
        assert!(queue.try_recv().is_none());
        state.end_client(5);
        state
            .submit_from(5, EngineCommand::SetMasterFaderDb(-2.0))
            .unwrap();
        assert_eq!(state.scene().master.fader_db(), -2.0);
        let _ = drain(&queue);

        let mut back = Scene::empty("back");
        back.strips = preset.strips.clone();
        state
            .submit(EngineCommand::ReplaceScene(Box::new(back.clone())))
            .unwrap();
        assert_eq!(state.scene().name, "back");
        assert!(state.submit(EngineCommand::Shutdown).is_err());
        assert_eq!(state.scene().name, "back");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_client_command_cannot_queue_after_the_load_that_made_it_stale() {
        let (queue, state) = queue_and_state("live");
        let dir = preset_dir("preset-load-race");
        let preset = capture_scene("Stream", false);
        save_preset(&dir, "Stream", &preset);
        state.set_preset_source(Some(PresetSource {
            dir: dir.clone(),
            auto_attach_default: false,
        }));
        let stale = capture_scene("stale", true);
        state.hello_for(1);
        for _ in 0..40 {
            let barrier = Arc::new(Barrier::new(2));
            let start_load = Arc::clone(&barrier);
            let start_client = Arc::clone(&barrier);
            thread::scope(|scope| {
                scope.spawn(|| {
                    start_load.wait();
                    state.load_preset(2, "Stream").unwrap();
                });
                scope.spawn(|| {
                    start_client.wait();
                    for _ in 0..24 {
                        let _ = state
                            .submit_from(1, EngineCommand::ReplaceScene(Box::new(stale.clone())));
                        let _ = state.submit_from(1, EngineCommand::SetMasterFaderDb(-9.0));
                        let _ = state.submit_from(
                            1,
                            EngineCommand::SetStripParam {
                                slot: 0,
                                update: StripParamUpdate::Mute(true),
                            },
                        );
                    }
                });
            });
            let mut seen_load = false;
            for command in drain(&queue) {
                if matches!(
                    command,
                    EngineCommand::ReplaceScene(ref scene) if scene.name == "Stream"
                ) {
                    seen_load = true;
                    continue;
                }
                assert!(
                    !seen_load,
                    "a client command landed after the preset load: {command:?}"
                );
            }
            assert!(seen_load, "the preset load was not queued");
            assert_eq!(state.scene(), preset);
            let _ = state.hello_for(1);
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_closed_command_queue_rolls_the_load_back() {
        let queue = crate::rt::CommandQueue::new();
        let state = ControlState::new(Scene::empty("live"), queue.sender());
        let dir = preset_dir("preset-load-closed");
        let preset = capture_scene("Stream", true);
        save_preset(&dir, "Stream", &preset);
        state.set_preset_source(Some(PresetSource {
            dir: dir.clone(),
            auto_attach_default: false,
        }));
        let before = state.scene();
        let _ = state.hello_for(7);
        let (extra, rx) = queue.split();
        drop(extra);
        drop(rx);
        let err = state.load_preset(7, "Stream").unwrap_err();
        assert_eq!(
            err.to_string(),
            "the engine command queue is closed. Nothing was changed"
        );
        assert_eq!(state.scene(), before);
        assert_eq!(state.scene_epoch(), 0);
        assert_eq!(state.load_epoch(), 0);
        assert!(state.take_autosave(Duration::ZERO).is_none());
        state
            .submit_from(7, EngineCommand::SetMasterFaderDb(-3.0))
            .unwrap();
        assert_eq!(state.scene().master.fader_db(), -3.0);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn publish_hold_keeps_the_loaded_scene_and_drops_a_stale_mute() {
        let (queue, state) = queue_and_state("live");
        let dir = preset_dir("preset-publish-hold");
        let preset = capture_scene("Stream", false);
        save_preset(&dir, "Stream", &preset);
        state.set_preset_source(Some(PresetSource {
            dir: dir.clone(),
            auto_attach_default: false,
        }));
        let mut live = capture_scene("live", false);
        state
            .submit(EngineCommand::ReplaceScene(Box::new(live.clone())))
            .unwrap();
        state
            .submit(EngineCommand::SetStripParam {
                slot: 0,
                update: StripParamUpdate::Mute(true),
            })
            .unwrap();
        assert!(state.scene().strips[0].mute);
        live.strips[0].mute = true;
        let _ = drain(&queue);
        state.load_preset(1, "Stream").unwrap();
        let _ = drain(&queue);
        let loaded = state.scene();
        assert!(!loaded.strips[0].mute);
        state.publish_at(live.clone(), Levels::silent(), Instant::now());
        assert_eq!(state.scene(), loaded);

        let mut caught = loaded.clone();
        match &mut caught.strips[0].source {
            SourceKind::CaptureDevice { node_name } => *node_name = "node-b".into(),
            other => panic!("source was {other:?}"),
        }
        state.publish_at(caught.clone(), Levels::silent(), Instant::now());
        assert_eq!(state.scene(), caught);
        let other = Scene::empty("other");
        state.publish_at(other.clone(), Levels::silent(), Instant::now());
        assert_eq!(state.scene(), other);

        state.load_preset(1, "Stream").unwrap();
        let _ = drain(&queue);
        let loaded = state.scene();
        let mark = Instant::now();
        state.publish_at(live.clone(), Levels::silent(), mark);
        assert_eq!(state.scene(), loaded);
        state.publish_at(
            live.clone(),
            Levels::silent(),
            mark + LOAD_HOLD_LIMIT + Duration::from_millis(1),
        );
        assert_eq!(state.scene(), live);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn levels_loaded_key_is_backward_compatible() {
        let (queue, state) = queue_and_state("live");
        let dir = preset_dir("preset-levels-loaded");
        let preset = capture_scene("Stream", false);
        save_preset(&dir, "Stream", &preset);
        state.set_preset_source(Some(PresetSource {
            dir: dir.clone(),
            auto_attach_default: false,
        }));
        state.load_preset(1, "Stream").unwrap();
        let _ = drain(&queue);
        let text = finish_levels(&state, "published=1".into());
        assert!(text.contains("scene=1\nloaded=1"), "{text}");
        let plain = encode_levels(&Levels::silent());
        assert!(!plain.contains("loaded="), "{plain}");

        let mut rich = sample_levels(-12.0);
        rich.scene_epoch = 4;
        rich.integrated_lufs = Some(-23.0);
        rich.momentary_lufs = -20.0;
        rich.short_term_lufs = -21.0;
        rich.sample_peak = -19.0;
        rich.master_scope_l = vec![0.1, 0.2];
        rich.master_scope_r = vec![0.3, 0.4];
        rich.xruns = 2;
        rich.null_cycles = 1;
        rich.publish_mix_minus = true;
        rich.mix_minus_exclude.push((1, true));
        rich.double_capture.push("Recorder".to_string());
        let ask = DisplayAsk {
            lufs: true,
            scope: true,
            strips: vec![1],
        };
        let base = format!("{}\nscene=4", encode_levels_for(&rich, &ask));
        let with_loaded = format!("{base}\nloaded=3");
        let without = decode_levels(&base).unwrap();
        let mut with = decode_levels(&with_loaded).unwrap();
        assert_eq!(without.preset_epoch, 0);
        assert_eq!(with.preset_epoch, 3);
        assert_eq!(without.scene_epoch, 4);
        assert_eq!(with.scene_epoch, without.scene_epoch);
        assert_eq!(without.xruns, 2);
        assert_eq!(without.null_cycles, 1);
        assert_eq!(without.double_capture, vec!["Recorder".to_string()]);
        assert_eq!(without.integrated_lufs, Some(-23.0));
        with.preset_epoch = 0;
        assert_eq!(
            encode_levels_for(&with, &ask),
            encode_levels_for(&without, &ask)
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn socket_round_trip_lists_loads_and_refuses_a_stale_command() {
        let dir = preset_dir("preset-socket-round");
        let files = preset_dir("preset-socket-files");
        let mut late = Scene::empty("Late\tnight");
        late.strips
            .push(omamix_core::Strip::new(1, "mic", SourceKind::DefaultSource));
        save_preset(&files, "Odd", &late);
        let day = Scene::empty("Day\nnight");
        save_preset(&files, "Day", &day);
        let stream = capture_scene("Stream", false);
        save_preset(&files, "Stream", &stream);
        let path = dir.join("omamix.sock");
        let (queue, state) = queue_and_state("live");
        state.set_preset_source(Some(PresetSource {
            dir: files.clone(),
            auto_attach_default: false,
        }));
        let server = ControlServer::bind(&path, Arc::clone(&state)).unwrap();
        let mut client = ControlClient::connect(&path).unwrap();
        assert_eq!(
            client.presets().unwrap(),
            vec!["Day".to_string(), "Odd".to_string(), "Stream".to_string()]
        );
        client.load_preset("Stream").unwrap();
        assert_eq!(client.hello().unwrap(), stream);
        assert_eq!(state.scene(), stream);

        let mut raw = UnixStream::connect(&path).unwrap();
        raw.set_read_timeout(Some(Duration::from_millis(500)))
            .unwrap();
        write_frame(&mut raw, "load-preset\n../x").unwrap();
        let reply = read_client_frame(&mut raw).unwrap();
        assert!(reply.starts_with("err\n"), "{reply}");
        assert!(reply.contains("scene preset name is invalid"), "{reply}");
        drop(raw);

        let mut early = ControlClient::connect(&path).unwrap();
        let _ = early.hello().unwrap();
        client.load_preset("Stream").unwrap();
        let err = early
            .submit(EngineCommand::SetMasterFaderDb(-3.0))
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "the scene was replaced by a preset load. Fetch hello and retry"
        );
        let _ = early.hello().unwrap();
        early.submit(EngineCommand::SetMasterFaderDb(-3.0)).unwrap();
        assert_eq!(state.scene().master.fader_db(), -3.0);
        drop(early);
        drop(client);
        drop(server);
        let _ = drain(&queue);
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&files);
    }
}
