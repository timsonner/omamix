//! PipeWire main loop on its own thread.
//!
//! Every PipeWire object lives on that thread. The control thread sends
//! [`LoopMsg`] through [`pipewire::channel`], which wakes the loop. A timer
//! on the same thread drains [`crate::rt::CommandQueue`]. `process()` does
//! neither: it writes the master [`crate::rt::AtomicMeter`], the per-strip
//! meters, and the scope rings, reads [`crate::rt::AtomicParams`], the per-strip
//! [`omamix_core::params::StripParamBank`], the published EQ coefficients, and
//! the published compressor block, writes each gain-reduction atomic, and
//! pushes the master block into the Listen ring.
//!
//! Mix Mic is an adapter node (`media.class` Audio/Source/Virtual,
//! `node.name` omamix.mix-mic) created with `support.null-audio-sink`. The
//! `pw_filter` is a separate internal node, `omamix.mix-engine`. Strip taps
//! are input ports on the filter. The filter's output ports link into the
//! adapter. The monitor is a separate `Stream/Output/Audio` stream. It is not
//! a second mixer. The monitor's `process` pops the Listen ring. That ring
//! holds the master mix, or the Listen bus when Listen is on and a strip is
//! left out. A strip left out of Listen stays in Mix Mic and in the recording.
//! There is still one monitor stream. This backend creates it when the scene's
//! `monitor_mix` flag is set (`--monitor-mix`). The stream does not set
//! `target.object` or `AUTOCONNECT`, so it does not attach itself to a sink.
//!
//! Each node that feeds a strip is read for its Props param (`mute`,
//! `channelVolumes`, and `softMute` / `softVolumes` when the pod has them).
//! The loop subscribes to later Props changes. It does not write volume or
//! mute. The strip is muted when that source's mute flag is set or every
//! channel volume is at or below -90 dB. An empty volume list with the mute
//! flag clear is not muted. A transition logs `omamix: source <id> muted`
//! or `omamix: source <id> unmuted`.
//!
//! Unit tests do not call [`run_headless`].

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::panic::AssertUnwindSafe;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use omamix_core::comp::CompUpdate;
use omamix_core::desktop_route::{self, RouteState};
use omamix_core::effect::{EffectKind, MasterChain};
use omamix_core::eq::EqUpdate;
use omamix_core::graph::{
    self, MONITOR_NODE_NAME, MasterBus, MonitorLink, MonitorSinkLock, Scene, Strip,
};
use omamix_core::limit::{
    LIMIT_CEILING_DEFAULT_DB, LIMIT_LOOKAHEAD_DEFAULT_MS, LIMIT_LOOKAHEAD_MAX_MS,
    LIMIT_LOOKAHEAD_MIN_MS, LimitSettings, LimitUpdate,
};
use omamix_core::link::{self, LinkPhase, PortEndpoint};
use omamix_core::metadata::{self, DefaultDeviceObservation};
use omamix_core::params::StripParamUpdate;
use omamix_core::route::{
    self, LinkEdge, LoopGraph, MIX_MIC_NODE_NAME, MIX_MINUS_NODE_NAME, NodeIdentity, NodeRef,
    OwnClient, PlaybackStream, SourceKind,
};
use pipewire as pw;
use pw::properties::PropertiesBox;
use pw::registry::GlobalObject;
use pw::spa::pod::Pod;

use crate::EngineError;
use crate::contract;
use crate::control::{ControlState, Levels, PresetSource};
use crate::display::ScopeFeed;
use crate::filter::{MixFilter, ProcessShared};
use crate::rt::{CommandQueue, DeliveryRing, EngineCommand, listen_frame_request};

const INSTANCE_KEY: &str = "omamix.instance";

static STOP: AtomicBool = AtomicBool::new(false);

/// What `--headless` asked for. `publish_mix_mic` false does not open a client.
pub struct HeadlessOptions {
    pub scene: Scene,
    pub duration: Option<Duration>,
    pub publish_mix_mic: bool,
    /// 440 Hz sine written by Mix Mic's `process`. Opt-in, so a recorder can
    /// measure this node. Off leaves the mix as the sum of the taps.
    pub tone: bool,
    pub fallback_missing_devices: bool,
    pub scene_path: Option<std::path::PathBuf>,
    pub preset_dir: Option<std::path::PathBuf>,
    pub auto_attach_default: bool,
}

/// Identifiers printed once the filter node is in the graph.
pub struct HeadlessReport {
    pub node_id: u32,
    pub client_id: u32,
}

enum LoopMsg {
    Shutdown,
    SetMasterFaderDb(f32),
    SetMonitorMix(bool),
    SetRecord(bool),
    SetStripParam { slot: u16, update: StripParamUpdate },
    SetStripEq { slot: u16, update: EqUpdate },
    SetMasterEq(EqUpdate),
    SetStripComp { slot: u16, update: CompUpdate },
    SetMasterComp(CompUpdate),
    SetMasterLimit(LimitUpdate),
    SetMasterChain(Box<MasterChain>),
    BypassLimiter(bool),
}

fn engine_command_msg(command: EngineCommand) -> Option<LoopMsg> {
    Some(match command {
        EngineCommand::Shutdown => LoopMsg::Shutdown,
        EngineCommand::SetMasterFaderDb(db) => LoopMsg::SetMasterFaderDb(db),
        EngineCommand::SetMonitorMix(on) => LoopMsg::SetMonitorMix(on),
        EngineCommand::SetRecord(on) => LoopMsg::SetRecord(on),
        EngineCommand::SetStripParam { slot, update } => LoopMsg::SetStripParam { slot, update },
        EngineCommand::SetStripEq { slot, update } => LoopMsg::SetStripEq { slot, update },
        EngineCommand::SetMasterEq(update) => LoopMsg::SetMasterEq(update),
        EngineCommand::SetStripComp { slot, update } => LoopMsg::SetStripComp { slot, update },
        EngineCommand::SetMasterComp(update) => LoopMsg::SetMasterComp(update),
        EngineCommand::SetMasterLimit(update) => LoopMsg::SetMasterLimit(update),
        EngineCommand::SetMasterChain(chain) => LoopMsg::SetMasterChain(chain),
        EngineCommand::ReplaceScene(_) => return None,
    })
}

struct Ready {
    node_id: u32,
    client_id: u32,
}

enum Boot {
    Ready(Ready),
    Failed(String),
    Usage(String),
}

pub struct WindowSnapshot {
    pub catalog: Vec<route::ListedNode>,
    pub sinks: Vec<route::ListedSink>,
    pub default_source: Option<String>,
    pub catalog_ready: bool,
    pub published: bool,
    pub failure: Option<String>,
    pub master_peak: f32,
    pub master_rms: f32,
    pub master_clip: u64,
    pub strips: Vec<(u64, f32, f32)>,
    pub strip_clips: Vec<(u64, u64)>,
    /// Block-minimum gain reduction per strip id, in dB. 0 is no reduction.
    pub strip_gr: Vec<(u64, f32)>,
    /// Master compressor gain reduction, in dB.
    pub master_gr: f32,
    pub master_limit_gr: f32,
    pub xruns: u64,
    pub listen_underruns: u64,
    pub listen_overruns: u64,
    pub listen_fill: u32,
    pub listen_rate_fault: bool,
    /// Callback rate. 0 until the first process.
    pub sample_rate: u32,
    /// Callback quantum. 0 until the first process.
    pub quantum: u32,
    /// Tap slot for a strip id, when the filter has claimed one.
    pub strip_slots: Vec<(u64, u16)>,
    /// Per strip id: true when every feeding source with a Props reading is muted.
    pub strip_muted: Vec<(u64, bool)>,
    pub strip_routes: Vec<(u64, RouteState)>,
    pub mix_mic_listeners: u32,
    pub null_cycles: u64,
    pub short_cycles: u64,
    pub nonfinite: u64,
    pub quantum_changes: u64,
    pub peer_rates: Vec<(u64, u32)>,
    pub double_capture: Vec<String>,
    pub record: omamix_core::record::RecordStatus,
}

struct WindowView {
    catalog: Mutex<Vec<route::ListedNode>>,
    sinks: Mutex<Vec<route::ListedSink>>,
    default_source: Mutex<Option<String>>,
    catalog_ready: AtomicBool,
    published: AtomicBool,
    failure: Mutex<Option<String>>,
    master_peak: Mutex<f32>,
    master_rms: Mutex<f32>,
    master_clip: Mutex<u64>,
    strips: Mutex<Vec<(u64, f32, f32)>>,
    strip_clips: Mutex<Vec<(u64, u64)>>,
    strip_gr: Mutex<Vec<(u64, f32)>>,
    master_gr: Mutex<f32>,
    master_limit_gr: Mutex<f32>,
    xruns: AtomicU64,
    listen_underruns: AtomicU64,
    listen_overruns: AtomicU64,
    listen_fill: AtomicU32,
    listen_rate_fault: AtomicBool,
    sample_rate: AtomicU32,
    quantum: AtomicU32,
    strip_slots: Mutex<Vec<(u64, u16)>>,
    strip_muted: Mutex<Vec<(u64, bool)>>,
    strip_routes: Mutex<Vec<(u64, RouteState)>>,
    mix_mic_listeners: AtomicU32,
    null_cycles: AtomicU64,
    short_cycles: AtomicU64,
    nonfinite: AtomicU64,
    quantum_changes: AtomicU64,
    peer_rates: Mutex<Vec<(u64, u32)>>,
    double_capture: Mutex<Vec<String>>,
    record: Mutex<omamix_core::record::RecordStatus>,
    audio: Mutex<Option<Arc<ProcessShared>>>,
}

impl WindowView {
    fn new() -> Self {
        Self {
            catalog: Mutex::new(Vec::new()),
            sinks: Mutex::new(Vec::new()),
            default_source: Mutex::new(None),
            catalog_ready: AtomicBool::new(false),
            published: AtomicBool::new(false),
            failure: Mutex::new(None),
            master_peak: Mutex::new(f32::NEG_INFINITY),
            master_rms: Mutex::new(f32::NEG_INFINITY),
            master_clip: Mutex::new(0),
            strips: Mutex::new(Vec::new()),
            strip_clips: Mutex::new(Vec::new()),
            strip_gr: Mutex::new(Vec::new()),
            master_gr: Mutex::new(0.0),
            master_limit_gr: Mutex::new(0.0),
            xruns: AtomicU64::new(0),
            listen_underruns: AtomicU64::new(0),
            listen_overruns: AtomicU64::new(0),
            listen_fill: AtomicU32::new(0),
            listen_rate_fault: AtomicBool::new(false),
            sample_rate: AtomicU32::new(0),
            quantum: AtomicU32::new(0),
            strip_slots: Mutex::new(Vec::new()),
            strip_muted: Mutex::new(Vec::new()),
            strip_routes: Mutex::new(Vec::new()),
            mix_mic_listeners: AtomicU32::new(0),
            null_cycles: AtomicU64::new(0),
            short_cycles: AtomicU64::new(0),
            nonfinite: AtomicU64::new(0),
            quantum_changes: AtomicU64::new(0),
            peer_rates: Mutex::new(Vec::new()),
            double_capture: Mutex::new(Vec::new()),
            record: Mutex::new(omamix_core::record::RecordStatus::idle()),
            audio: Mutex::new(None),
        }
    }

    fn set_audio(&self, shared: Arc<ProcessShared>) {
        *lock_mutex(&self.audio) = Some(shared);
    }

    fn note_failure(&self, message: &str) {
        let mut slot = lock_mutex(&self.failure);
        if slot.is_none() {
            *slot = Some(message.to_string());
        }
    }

    fn publish(&self, snap: WindowSnapshot) {
        *lock_mutex(&self.catalog) = snap.catalog;
        *lock_mutex(&self.sinks) = snap.sinks;
        *lock_mutex(&self.default_source) = snap.default_source;
        self.catalog_ready
            .store(snap.catalog_ready, Ordering::Relaxed);
        self.published.store(snap.published, Ordering::Relaxed);
        *lock_mutex(&self.master_peak) = snap.master_peak;
        *lock_mutex(&self.master_rms) = snap.master_rms;
        *lock_mutex(&self.master_clip) = snap.master_clip;
        *lock_mutex(&self.strips) = snap.strips;
        *lock_mutex(&self.strip_clips) = snap.strip_clips;
        *lock_mutex(&self.strip_gr) = snap.strip_gr;
        *lock_mutex(&self.master_gr) = snap.master_gr;
        *lock_mutex(&self.master_limit_gr) = snap.master_limit_gr;
        self.xruns.store(snap.xruns, Ordering::Relaxed);
        self.listen_underruns
            .store(snap.listen_underruns, Ordering::Relaxed);
        self.listen_overruns
            .store(snap.listen_overruns, Ordering::Relaxed);
        self.listen_fill.store(snap.listen_fill, Ordering::Relaxed);
        self.listen_rate_fault
            .store(snap.listen_rate_fault, Ordering::Relaxed);
        self.sample_rate.store(snap.sample_rate, Ordering::Relaxed);
        self.quantum.store(snap.quantum, Ordering::Relaxed);
        *lock_mutex(&self.strip_slots) = snap.strip_slots;
        *lock_mutex(&self.strip_muted) = snap.strip_muted;
        *lock_mutex(&self.strip_routes) = snap.strip_routes;
        self.mix_mic_listeners
            .store(snap.mix_mic_listeners, Ordering::Relaxed);
        self.null_cycles.store(snap.null_cycles, Ordering::Relaxed);
        self.short_cycles
            .store(snap.short_cycles, Ordering::Relaxed);
        self.nonfinite.store(snap.nonfinite, Ordering::Relaxed);
        self.quantum_changes
            .store(snap.quantum_changes, Ordering::Relaxed);
        *lock_mutex(&self.peer_rates) = snap.peer_rates;
        *lock_mutex(&self.double_capture) = snap.double_capture;
        *lock_mutex(&self.record) = snap.record;
    }
}

fn lock_mutex<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|err| err.into_inner())
}

struct ServiceFeed {
    audio: Arc<ProcessShared>,
}

impl ScopeFeed for ServiceFeed {
    fn sample_rate(&self) -> u32 {
        self.audio.observed_rate.load(Ordering::Relaxed)
    }

    fn pop_master(&self, left: &mut [f32], right: &mut [f32]) -> usize {
        self.audio.pop_master_scope(left, right)
    }

    fn pop_strip(&self, slot: u16, left: &mut [f32], right: &mut [f32]) -> usize {
        self.audio.pop_strip_scope(slot as usize, left, right)
    }

    fn discard_master(&self) {
        self.audio.discard_master_scope();
    }

    fn discard_strips(&self) {
        self.audio.discard_strip_scopes();
    }

    fn discard_strip(&self, slot: u16) {
        self.audio.discard_strip_scope(slot as usize);
    }
}

pub struct WindowEngine {
    commands: crate::rt::CommandSender,
    pw_tx: pw::channel::Sender<LoopMsg>,
    thread: Option<std::thread::JoinHandle<()>>,
    view: Arc<WindowView>,
}

impl WindowEngine {
    pub fn snapshot(&self) -> WindowSnapshot {
        WindowSnapshot {
            catalog: lock_mutex(&self.view.catalog).clone(),
            sinks: lock_mutex(&self.view.sinks).clone(),
            default_source: lock_mutex(&self.view.default_source).clone(),
            catalog_ready: self.view.catalog_ready.load(Ordering::Relaxed),
            published: self.view.published.load(Ordering::Relaxed),
            failure: lock_mutex(&self.view.failure).clone(),
            master_peak: *lock_mutex(&self.view.master_peak),
            master_rms: *lock_mutex(&self.view.master_rms),
            master_clip: *lock_mutex(&self.view.master_clip),
            strips: lock_mutex(&self.view.strips).clone(),
            strip_clips: lock_mutex(&self.view.strip_clips).clone(),
            strip_gr: lock_mutex(&self.view.strip_gr).clone(),
            master_gr: *lock_mutex(&self.view.master_gr),
            master_limit_gr: *lock_mutex(&self.view.master_limit_gr),
            xruns: self.view.xruns.load(Ordering::Relaxed),
            listen_underruns: self.view.listen_underruns.load(Ordering::Relaxed),
            listen_overruns: self.view.listen_overruns.load(Ordering::Relaxed),
            listen_fill: self.view.listen_fill.load(Ordering::Relaxed),
            listen_rate_fault: self.view.listen_rate_fault.load(Ordering::Relaxed),
            sample_rate: self.view.sample_rate.load(Ordering::Relaxed),
            quantum: self.view.quantum.load(Ordering::Relaxed),
            strip_slots: lock_mutex(&self.view.strip_slots).clone(),
            strip_muted: lock_mutex(&self.view.strip_muted).clone(),
            strip_routes: lock_mutex(&self.view.strip_routes).clone(),
            mix_mic_listeners: self.view.mix_mic_listeners.load(Ordering::Relaxed),
            null_cycles: self.view.null_cycles.load(Ordering::Relaxed),
            short_cycles: self.view.short_cycles.load(Ordering::Relaxed),
            nonfinite: self.view.nonfinite.load(Ordering::Relaxed),
            quantum_changes: self.view.quantum_changes.load(Ordering::Relaxed),
            peer_rates: lock_mutex(&self.view.peer_rates).clone(),
            double_capture: lock_mutex(&self.view.double_capture).clone(),
            record: lock_mutex(&self.view.record).clone(),
        }
    }

    pub fn published(&self) -> bool {
        self.view.published.load(Ordering::Relaxed)
    }

    pub fn failure(&self) -> Option<String> {
        lock_mutex(&self.view.failure).clone()
    }

    pub fn submit_scene(&self, scene: &Scene) {
        self.commands
            .submit(EngineCommand::ReplaceScene(Box::new(scene.clone())));
    }

    pub fn shutdown(&mut self) {
        let _ = self.pw_tx.send(LoopMsg::Shutdown);
        self.commands.submit(EngineCommand::Shutdown);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }

    pub fn pop_master_scope(&self, left: &mut [f32], right: &mut [f32]) -> usize {
        let audio = lock_mutex(&self.view.audio).clone();
        match audio {
            Some(shared) => shared.pop_master_scope(left, right),
            None => 0,
        }
    }

    pub fn pop_strip_scope(&self, slot: usize, left: &mut [f32], right: &mut [f32]) -> usize {
        let audio = lock_mutex(&self.view.audio).clone();
        match audio {
            Some(shared) => shared.pop_strip_scope(slot, left, right),
            None => 0,
        }
    }

    pub fn discard_master_scope(&self) {
        if let Some(shared) = lock_mutex(&self.view.audio).clone() {
            shared.discard_master_scope();
        }
    }

    pub fn discard_strip_scopes(&self) {
        if let Some(shared) = lock_mutex(&self.view.audio).clone() {
            shared.discard_strip_scopes();
        }
    }
}

impl Drop for WindowEngine {
    fn drop(&mut self) {
        self.shutdown();
    }
}

const WINDOW_ENGINE_NAME: &str = concat!("pipe", "wire");

impl crate::AudioEngine for WindowEngine {
    fn name(&self) -> &'static str {
        WINDOW_ENGINE_NAME
    }

    fn command_sender(&self) -> crate::rt::CommandSender {
        self.commands.clone()
    }
}

pub fn open_window_engine(scene: Scene) -> Result<WindowEngine, EngineError> {
    let queue = CommandQueue::new();
    let commands = queue.sender();
    let view = Arc::new(WindowView::new());
    let (ready_tx, _ready_rx) = std::sync::mpsc::channel::<Boot>();
    let (pw_tx, pw_rx) = pw::channel::channel::<LoopMsg>();
    let options = HeadlessOptions {
        scene,
        duration: None,
        publish_mix_mic: true,
        tone: false,
        fallback_missing_devices: true,
        scene_path: None,
        preset_dir: None,
        auto_attach_default: false,
    };
    let view_thread = Arc::clone(&view);
    let thread = std::thread::Builder::new()
        .name("omamix-pw".into())
        .spawn(move || {
            let _ = std::panic::catch_unwind(AssertUnwindSafe(|| {
                pw_thread(
                    options,
                    None,
                    pw_rx,
                    ready_tx,
                    queue,
                    Some(view_thread),
                    None,
                );
            }));
        })
        .map_err(|err| EngineError::PipeWire(err.to_string()))?;
    Ok(WindowEngine {
        commands,
        pw_tx,
        thread: Some(thread),
        view,
    })
}

const SCENE_SAVE_DEBOUNCE: Duration = Duration::from_millis(400);

/// Open a client only when `publish_mix_mic` is set. Blocks until shutdown.
pub fn run_headless(options: HeadlessOptions) -> Result<HeadlessReport, EngineError> {
    if !options.publish_mix_mic {
        println!("omamix: headless, Mix Mic not requested");
        return Ok(HeadlessReport {
            node_id: 0,
            client_id: 0,
        });
    }

    let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Boot>();
    let (pw_tx, pw_rx) = pw::channel::channel::<LoopMsg>();
    let queue = CommandQueue::new();
    let control = ControlState::new(options.scene.clone(), queue.sender());
    control.set_preset_source(options.preset_dir.clone().map(|dir| PresetSource {
        dir,
        auto_attach_default: options.auto_attach_default,
    }));
    arm_signals();

    let duration = options.duration;
    let tone = options.tone;
    let scene_path = options.scene_path.clone();
    let control_thread = Arc::clone(&control);
    let thread = std::thread::Builder::new()
        .name("omamix-pw".into())
        .spawn(move || {
            let _ = std::panic::catch_unwind(AssertUnwindSafe(|| {
                pw_thread(
                    options,
                    None,
                    pw_rx,
                    ready_tx,
                    queue,
                    None,
                    Some(control_thread),
                );
            }));
        })
        .map_err(|err| EngineError::PipeWire(err.to_string()))?;

    let ready = match wait_until_ready(&thread, &ready_rx, &pw_tx) {
        Ok(ready) => ready,
        Err(err) => {
            let _ = pw_tx.send(LoopMsg::Shutdown);
            let _ = thread.join();
            return Err(err);
        }
    };
    println!(
        "omamix: Mix Mic node id {} client id {} priority.session=1 priority.driver=1",
        ready.node_id, ready.client_id
    );
    if tone {
        println!("omamix: Mix Mic tone is 440 Hz at amplitude 0.2");
    }
    let control_socket = open_control_socket(&control);

    let deadline = duration.map(|span| Instant::now() + span);
    let (look_tx, look_rx) = std::sync::mpsc::channel::<StdinCmd>();
    let _reader = std::thread::Builder::new()
        .name("omamix-lookahead".into())
        .spawn(move || read_lookahead_lines(look_tx));
    loop {
        if STOP.swap(false, Ordering::SeqCst) {
            break;
        }
        if deadline.is_some_and(|at| Instant::now() >= at) {
            break;
        }
        if thread.is_finished() {
            break;
        }
        match look_rx.recv_timeout(Duration::from_millis(50)) {
            Ok(StdinCmd::Lookahead(ms)) => {
                let _ = pw_tx.send(LoopMsg::SetMasterLimit(LimitUpdate::LookaheadMs(ms)));
            }
            Ok(StdinCmd::BypassLimiter(on)) => {
                let _ = pw_tx.send(LoopMsg::BypassLimiter(on));
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                std::thread::sleep(Duration::from_millis(50));
            }
        }
        if let Some(path) = &scene_path
            && let Some(scene) = control.take_autosave(SCENE_SAVE_DEBOUNCE)
            && let Err(err) = omamix_core::save_scene_file(path, &scene)
        {
            eprintln!("omamix: save failed: {err}");
            control.mark_scene_dirty();
        }
    }

    drop(control_socket);
    let _ = pw_tx.send(LoopMsg::Shutdown);
    let _ = thread.join();

    Ok(HeadlessReport {
        node_id: ready.node_id,
        client_id: ready.client_id,
    })
}

/// Parse one lookahead token from a `lookahead <ms>` line.
///
/// Unparsable text, NaN, and infinities are ignored. A finite value is
/// clamped to [`LIMIT_LOOKAHEAD_MIN_MS`] and [`LIMIT_LOOKAHEAD_MAX_MS`].
fn clamp_lookahead_token(text: &str) -> Option<f32> {
    let ms = text.parse::<f32>().ok()?;
    if !ms.is_finite() {
        return None;
    }
    Some(ms.clamp(LIMIT_LOOKAHEAD_MIN_MS, LIMIT_LOOKAHEAD_MAX_MS))
}

/// One control line from stdin.
enum StdinCmd {
    Lookahead(f32),
    BypassLimiter(bool),
}

/// Parse `lookahead <ms>` or `bypass limiter` / `bypass limiter off`.
///
/// Other lines are ignored. Lookahead tokens that are not finite numbers
/// are ignored. A finite lookahead is clamped to [`LIMIT_LOOKAHEAD_MIN_MS`]
/// and [`LIMIT_LOOKAHEAD_MAX_MS`].
fn parse_stdin_line(line: &str) -> Option<StdinCmd> {
    let mut parts = line.split_whitespace();
    match parts.next() {
        Some("lookahead") => {
            let text = parts.next()?;
            if parts.next().is_some() {
                return None;
            }
            Some(StdinCmd::Lookahead(clamp_lookahead_token(text)?))
        }
        Some("bypass") => {
            if parts.next() != Some("limiter") {
                return None;
            }
            let on = match parts.next() {
                None | Some("on") => true,
                Some("off") => false,
                Some(_) => return None,
            };
            if parts.next().is_some() {
                return None;
            }
            Some(StdinCmd::BypassLimiter(on))
        }
        _ => None,
    }
}

/// Chain-bypass the limiter block. Other blocks stay as they are.
fn bypass_limiter_block(chain: &mut MasterChain, bypass: bool) -> bool {
    let Some(index) = chain
        .blocks()
        .iter()
        .position(|block| block.kind() == EffectKind::Limiter)
    else {
        return false;
    };
    chain.set_bypass(index, bypass)
}

/// Read lookahead and limiter-bypass lines and forward them.
///
/// Other lines are ignored. This does not touch the audio callback. The
/// caller waits on the channel. A closed stdin ends this task, and the
/// caller sleeps 50 ms when the sender is gone so it does not spin.
fn read_lookahead_lines(tx: std::sync::mpsc::Sender<StdinCmd>) {
    let stdin = std::io::stdin();
    let mut line = String::new();
    loop {
        line.clear();
        match stdin.read_line(&mut line) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        let Some(cmd) = parse_stdin_line(&line) else {
            continue;
        };
        if tx.send(cmd).is_err() {
            break;
        }
    }
}

fn wait_until_ready(
    thread: &std::thread::JoinHandle<()>,
    ready_rx: &std::sync::mpsc::Receiver<Boot>,
    pw_tx: &pw::channel::Sender<LoopMsg>,
) -> Result<Ready, EngineError> {
    let started = Instant::now();
    loop {
        if thread.is_finished() {
            return Err(EngineError::PipeWire(
                "PipeWire thread stopped before Mix Mic was ready".into(),
            ));
        }
        match ready_rx.recv_timeout(Duration::from_millis(50)) {
            Ok(Boot::Ready(ready)) => return Ok(ready),
            Ok(Boot::Failed(message)) => {
                let _ = pw_tx.send(LoopMsg::Shutdown);
                return Err(EngineError::PipeWire(message));
            }
            Ok(Boot::Usage(message)) => {
                let _ = pw_tx.send(LoopMsg::Shutdown);
                return Err(EngineError::Usage(message));
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                if STOP.load(Ordering::SeqCst) {
                    return Err(EngineError::PipeWire(
                        "stopped before Mix Mic was ready".into(),
                    ));
                }
                if started.elapsed() >= Duration::from_secs(5) {
                    return Err(EngineError::PipeWire(
                        "Mix Mic was not ready within 5s".into(),
                    ));
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                return Err(EngineError::PipeWire(
                    "PipeWire thread stopped before Mix Mic was ready".into(),
                ));
            }
        }
    }
}

unsafe extern "C" fn on_stop(_sig: libc::c_int) {
    STOP.store(true, Ordering::SeqCst);
}

fn arm_signals() {
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = on_stop as *const () as usize;
        let _ = libc::sigaction(libc::SIGINT, &action, std::ptr::null_mut());
        let _ = libc::sigaction(libc::SIGTERM, &action, std::ptr::null_mut());
    }
}

pub fn run_list() -> Result<String, EngineError> {
    let (list_tx, list_rx) = std::sync::mpsc::channel();
    let (ready_tx, _ready_rx) = std::sync::mpsc::channel::<Boot>();
    let (pw_tx, pw_rx) = pw::channel::channel::<LoopMsg>();
    let queue = CommandQueue::new();
    arm_signals();
    let options = HeadlessOptions {
        scene: Scene::empty("list"),
        duration: None,
        publish_mix_mic: false,
        tone: false,
        fallback_missing_devices: false,
        scene_path: None,
        preset_dir: None,
        auto_attach_default: false,
    };
    let thread = std::thread::Builder::new()
        .name("omamix-pw".into())
        .spawn(move || {
            let _ = std::panic::catch_unwind(AssertUnwindSafe(|| {
                pw_thread(options, Some(list_tx), pw_rx, ready_tx, queue, None, None);
            }));
        })
        .map_err(|err| EngineError::PipeWire(err.to_string()))?;
    let started = Instant::now();
    loop {
        if STOP.swap(false, Ordering::SeqCst) {
            let _ = pw_tx.send(LoopMsg::Shutdown);
            let _ = thread.join();
            return Err(EngineError::PipeWire(
                "stopped before the device list was ready".into(),
            ));
        }
        match list_rx.recv_timeout(Duration::from_millis(50)) {
            Ok(nodes) => {
                let _ = pw_tx.send(LoopMsg::Shutdown);
                let _ = thread.join();
                return Ok(route::format_listed_nodes(&nodes));
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                if thread.is_finished() {
                    let _ = thread.join();
                    return Err(EngineError::PipeWire(
                        "PipeWire thread stopped before the device list was ready".into(),
                    ));
                }
                if started.elapsed() >= Duration::from_secs(5) {
                    let _ = pw_tx.send(LoopMsg::Shutdown);
                    let _ = thread.join();
                    return Err(EngineError::PipeWire(
                        "device list was not ready within 5s".into(),
                    ));
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                let _ = thread.join();
                return Err(EngineError::PipeWire(
                    "PipeWire thread stopped before the device list was ready".into(),
                ));
            }
        }
    }
}

fn open_control_socket(control: &Arc<ControlState>) -> Option<crate::control::ControlServer> {
    let path = match crate::default_socket_path() {
        Ok(path) => path,
        Err(err) => {
            eprintln!("omamix: control socket: {err}");
            return None;
        }
    };
    match crate::control::ControlServer::bind(&path, Arc::clone(control)) {
        Ok(server) => {
            eprintln!("omamix: control socket {} mode 0600", path.display());
            Some(server)
        }
        Err(err) => {
            eprintln!("omamix: control socket: {err}");
            None
        }
    }
}

fn pw_thread(
    options: HeadlessOptions,
    list_tx: Option<std::sync::mpsc::Sender<Vec<route::ListedNode>>>,
    pw_rx: pw::channel::Receiver<LoopMsg>,
    ready_tx: std::sync::mpsc::Sender<Boot>,
    queue: CommandQueue,
    view: Option<Arc<WindowView>>,
    control: Option<Arc<ControlState>>,
) {
    omamix_core::nr::warm_model();
    let report = view.clone();
    let fail = move |message: &str| {
        if let Some(view) = &report {
            view.note_failure(message);
        }
    };
    let mainloop = match pw::main_loop::MainLoopRc::new(None) {
        Ok(loop_) => loop_,
        Err(err) => {
            eprintln!("omamix: main loop: {err}");
            fail("PipeWire main loop did not start");
            return;
        }
    };
    let context = match pw::context::ContextBox::new(mainloop.loop_(), None) {
        Ok(context) => context,
        Err(err) => {
            eprintln!("omamix: context: {err}");
            fail("PipeWire context did not start");
            return;
        }
    };

    let instance = format!(
        "{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    );
    let mut client_props = PropertiesBox::new();
    client_props.insert("application.name", "omamix");
    client_props.insert("application.process.binary", "omamix");
    client_props.insert("application.process.id", std::process::id().to_string());
    client_props.insert(INSTANCE_KEY, instance.as_str());

    let core = match context.connect(Some(client_props)) {
        Ok(core) => core,
        Err(err) => {
            eprintln!("omamix: connect: {err}");
            fail("PipeWire client did not connect");
            return;
        }
    };
    let registry = match core.get_registry() {
        Ok(registry) => registry,
        Err(err) => {
            eprintln!("omamix: registry: {err}");
            fail("PipeWire registry did not open");
            return;
        }
    };

    let filter: Rc<RefCell<Option<MixFilter>>> = Rc::new(RefCell::new(None));
    let monitor_keep: Rc<RefCell<CueKeep>> = Rc::new(RefCell::new(CueKeep::new()));

    let strips_checked = !scene_needs_device_check(&options.scene);
    let shared_loop = Rc::new(LoopShared {
        pending: Mutex::new(Vec::new()),
        view,
        control,
        recorder: RefCell::new(crate::recorder::Recorder::pending()),
        inner: RefCell::new(LoopInner {
            instance,
            scene: options.scene,
            tone: options.tone,
            fallback_missing_devices: options.fallback_missing_devices,
            queue,
            ready_tx: Some(ready_tx),
            ready_sent: false,
            own: None,
            mix_mic_node: None,
            filter_node: None,
            source_seen: false,
            sink_seen: false,
            default_source: None,
            default_sink: None,
            listen_target: None,
            configured_source: None,
            configured_seen: false,
            settle_round: 0,
            settle_pending: None,
            saw_settle_done: false,
            strips_checked,
            started: Instant::now(),
            list_tx,
            published: false,
            engine_linked: false,
            engine_saw_edges: false,
            engine_link_keys: Vec::new(),
            engine_up: [false, false],
            engine_tries: 0,
            engine_wait: 0,
            retired_slots: Vec::new(),
            quit: false,
            nodes: HashMap::new(),
            ports: HashMap::new(),
            edges: HashMap::new(),
            link_ports: HashMap::new(),
            taps: HashMap::new(),
            refused: HashMap::new(),
            unlinked_clients: HashSet::new(),
            clients: HashMap::new(),
            bind_queue: Vec::new(),
            bindings: Vec::new(),
            links: HashMap::new(),
            next_link_key: 1,
            adapter: None,
            desktop: None,
            desktop_node: None,
            mix_minus: None,
            mix_minus_node: None,
            minus_link_keys: Vec::new(),
            minus_saw_edges: false,
            metadata: None,
            metadata_listener: None,
            routes: desktop_route::DesktopRoutes::new(),
            route_status: Vec::new(),
            devices: HashMap::new(),
            leave: None,
            core: core.as_raw_ptr(),
            registry: registry.as_raw_ptr(),
            stats_logged: None,
        }),
    });

    let listener = {
        let on_global = Rc::clone(&shared_loop);
        let on_remove = Rc::clone(&shared_loop);
        registry
            .add_listener_local()
            .global(move |global| {
                let owned = global.to_owned();
                if let Ok(mut pending) = on_global.pending.lock() {
                    pending.push(Pending::Global(owned));
                }
            })
            .global_remove(move |id| {
                if let Ok(mut pending) = on_remove.pending.lock() {
                    pending.push(Pending::Remove(id));
                }
            })
            .register()
    };
    let _core_listener = {
        let on_done = Rc::clone(&shared_loop);
        core.add_listener_local()
            .done(move |id, seq| {
                if let Ok(mut pending) = on_done.pending.lock() {
                    pending.push(Pending::CoreDone { id, seq });
                }
            })
            .register()
    };
    match core.sync(0) {
        Ok(seq) => {
            let mut inner = shared_loop.inner.borrow_mut();
            inner.settle_round = 1;
            inner.settle_pending = Some(seq);
        }
        Err(_) => {
            shared_loop.inner.borrow_mut().settle_round = 3;
        }
    }

    let monitor_on = Arc::new(AtomicBool::new(
        shared_loop.inner.borrow().scene.master.monitor_mix,
    ));

    let _attached = pw_rx.attach(mainloop.loop_(), {
        let mainloop = mainloop.clone();
        let filter = Rc::clone(&filter);
        let monitor_on = Arc::clone(&monitor_on);
        let shared_loop = Rc::clone(&shared_loop);
        move |msg| {
            if apply_loop_msg(&msg, &shared_loop, &filter, &monitor_on) {
                mainloop.quit();
            }
        }
    });

    let timer = mainloop.loop_().add_timer({
        let shared_loop = Rc::clone(&shared_loop);
        let filter = Rc::clone(&filter);
        let monitor_keep = Rc::clone(&monitor_keep);
        let mainloop = mainloop.clone();
        let monitor_on = Arc::clone(&monitor_on);
        move |_| {
            if tick(&shared_loop, &filter, &monitor_keep, &monitor_on) {
                mainloop.quit();
            }
        }
    });
    let _ = timer.update_timer(
        Some(Duration::from_millis(1)),
        Some(Duration::from_millis(50)),
    );

    mainloop.run();
    shared_loop.recorder.borrow_mut().shutdown();
    log_callback_stats(&shared_loop, &filter, true);

    drop(timer);
    drop(_attached);
    drop(listener);
    drop(_core_listener);
    drop(monitor_keep);
    drop(shared_loop);
    drop(filter);
    drop(registry);
    drop(core);
    drop(context);
    drop(mainloop);
}

fn remember_strip_param(inner: &mut LoopInner, slot: u16, update: StripParamUpdate) {
    let Some(index) = strip_index_for_param(inner, slot) else {
        return;
    };
    let Some(strip) = inner.scene.strips.get_mut(index) else {
        return;
    };
    let _ = omamix_core::params::apply_strip_update(strip, update);
}

fn strip_index_for_param(inner: &LoopInner, slot: u16) -> Option<usize> {
    if let Some(index) = dsp_strip_index(inner, slot) {
        return Some(index);
    }
    let index = usize::from(slot);
    (index < inner.scene.strips.len()).then_some(index)
}

fn dsp_strip_index(inner: &LoopInner, slot: u16) -> Option<usize> {
    let slot = usize::from(slot);
    let peer = inner
        .taps
        .iter()
        .find_map(|(peer, tap)| (tap.slot == Some(slot)).then_some(*peer))?;
    let strip = strip_for_peer(inner, peer)?;
    inner
        .scene
        .strips
        .iter()
        .position(|item| item.id == strip.id)
}

fn extra_tap_slots(inner: &LoopInner, slot: u16) -> Vec<u16> {
    let Some(index) = strip_index_for_param(inner, slot) else {
        return Vec::new();
    };
    let Some(id) = inner.scene.strips.get(index).map(|strip| strip.id.0) else {
        return Vec::new();
    };
    let peers: Vec<(u32, usize)> = inner
        .taps
        .iter()
        .filter_map(|(peer, tap)| tap.slot.map(|tap_slot| (*peer, tap_slot)))
        .filter(|(_, tap_slot)| *tap_slot != usize::from(slot))
        .collect();
    let mut taps = Vec::new();
    for (peer, tap_slot) in peers {
        let Some(strip) = strip_for_peer(inner, peer) else {
            continue;
        };
        if strip.id.0 != id {
            continue;
        }
        if let Ok(narrow) = u16::try_from(tap_slot) {
            taps.push(narrow);
        }
    }
    taps
}

fn apply_loop_msg(
    msg: &LoopMsg,
    shared: &LoopShared,
    filter: &RefCell<Option<MixFilter>>,
    monitor_on: &AtomicBool,
) -> bool {
    match msg {
        LoopMsg::Shutdown => {
            let mut inner = shared.inner.borrow_mut();
            if inner.leave.is_none() {
                inner.leave = Some(Leave::Restore {
                    since: Instant::now(),
                });
            }
            false
        }
        LoopMsg::SetMasterFaderDb(db) => {
            if let Some(filter) = filter.borrow().as_ref() {
                filter.shared().params.set_master_db(*db);
            }
            false
        }
        LoopMsg::SetMonitorMix(on) => {
            monitor_on.store(*on, Ordering::Relaxed);
            shared.inner.borrow_mut().scene.master.monitor_mix = *on;
            false
        }
        LoopMsg::SetRecord(on) => {
            let mut recorder = shared.recorder.borrow_mut();
            if *on {
                let rate = filter
                    .borrow()
                    .as_ref()
                    .map(|engine| Arc::clone(&engine.shared().observed_rate));
                let Some(rate) = rate else {
                    recorder.refuse("audio is not running");
                    return false;
                };
                let Some(dir) = omamix_core::record::record_dir() else {
                    recorder.refuse("no recording folder; set HOME");
                    return false;
                };
                recorder.start(rate, &dir);
            } else {
                recorder.stop();
            }
            false
        }
        LoopMsg::SetStripParam { slot, update } => {
            let extra = {
                let mut inner = shared.inner.borrow_mut();
                remember_strip_param(&mut inner, *slot, *update);
                extra_tap_slots(&inner, *slot)
            };
            if let Some(filter) = filter.borrow().as_ref() {
                let bank = filter.shared();
                let _ = bank.strips.apply(*slot, *update);
                for tap in extra {
                    let _ = bank.strips.apply(tap, *update);
                }
                refresh_listen_split(&bank);
            }
            false
        }
        LoopMsg::SetStripEq { slot, update } => {
            if let Some(filter) = filter.borrow_mut().as_mut() {
                filter.apply_strip_eq(*slot, *update);
            }
            false
        }
        LoopMsg::SetMasterEq(update) => {
            if let Some(filter) = filter.borrow_mut().as_mut() {
                filter.apply_master_eq(*update);
            }
            false
        }
        LoopMsg::SetStripComp { slot, update } => {
            if let Some(filter) = filter.borrow_mut().as_mut() {
                filter.apply_strip_comp(*slot, *update);
            }
            false
        }
        LoopMsg::SetMasterComp(update) => {
            if let Some(filter) = filter.borrow_mut().as_mut() {
                filter.apply_master_comp(*update);
            }
            false
        }
        LoopMsg::SetMasterLimit(update) => {
            if let Some(filter) = filter.borrow_mut().as_mut() {
                filter.apply_master_limit(*update);
            }
            false
        }
        LoopMsg::SetMasterChain(chain) => {
            if let Some(filter) = filter.borrow_mut().as_mut() {
                filter.apply_chain(chain);
            }
            false
        }
        LoopMsg::BypassLimiter(on) => {
            let chain = {
                let mut inner = shared.inner.borrow_mut();
                if !bypass_limiter_block(&mut inner.scene.master.chain, *on) {
                    return false;
                }
                inner.scene.master.chain
            };
            if let Some(filter) = filter.borrow_mut().as_mut() {
                filter.apply_chain(&chain);
            }
            false
        }
    }
}

fn connect_monitor<'a>(
    core: &'a pw::core::Core,
    node_name: &str,
    shared: Arc<ProcessShared>,
) -> Result<
    (
        pw::stream::StreamBox<'a>,
        pw::stream::StreamListener<MonitorData>,
    ),
    pw::Error,
> {
    let mut props = PropertiesBox::new();
    for (key, value) in contract::monitor_mix_properties(node_name) {
        props.insert(key, value);
    }
    props.insert(
        "adapter.auto-port-config",
        "{ mode = dsp monitor = false control = false position = preserve }",
    );
    let stream = pw::stream::StreamBox::new(core, node_name, props)?;
    let data = MonitorData { shared };
    let listener = stream
        .add_local_listener_with_user_data(data)
        .param_changed(|_stream, data, id, pod| {
            if id != pw::spa::param::ParamType::Format.as_raw() {
                return;
            }
            let Some(pod) = pod else {
                return;
            };
            let mut info = pw::spa::param::audio::AudioInfoRaw::new();
            if info.parse(pod).is_ok()
                && info.format().as_raw() == pw::spa::param::audio::AudioFormat::F32LE.as_raw()
                && info.channels() == 2
                && (8_000..384_000).contains(&info.rate())
            {
                data.shared.listen.set_stream_rate(info.rate());
            } else {
                data.shared.listen.mark_format_fault();
            }
        })
        .process(|stream, data| {
            let _ = std::panic::catch_unwind(AssertUnwindSafe(|| fill_monitor(stream, data)));
        })
        .register()?;
    let bytes = crate::backend::stereo_f32_format(48_000);
    let pod = Pod::from_bytes(&bytes).expect("stereo f32 format pod");
    let mut params = [pod];
    stream.connect(
        pw::spa::utils::Direction::Output,
        None,
        pw::stream::StreamFlags::MAP_BUFFERS | pw::stream::StreamFlags::RT_PROCESS,
        &mut params,
    )?;
    Ok((stream, listener))
}

struct MonitorData {
    shared: Arc<ProcessShared>,
}

fn fill_monitor(stream: &pw::stream::Stream, data: &MonitorData) {
    let Some(mut buffer) = stream.dequeue_buffer() else {
        return;
    };
    let requested = buffer.requested();
    let datas = buffer.datas_mut();
    if datas.is_empty() {
        return;
    }
    fill_ring(
        datas,
        requested,
        &data.shared.listen,
        data.shared.params.listen_trim_linear(),
    );
}

fn fill_ring(datas: &mut [pw::spa::buffer::Data], requested: u64, ring: &DeliveryRing, trim: f32) {
    if datas.len() >= 2 {
        let (p0, n0) = mapped_frames(&mut datas[0], 4);
        let (p1, n1) = mapped_frames(&mut datas[1], 4);
        let cap = n0.min(n1);
        let frames = listen_frame_request(requested, cap.saturating_mul(8)).min(cap);
        let written = if frames == 0 || p0.is_null() || p1.is_null() {
            0
        } else {
            let left = unsafe { std::slice::from_raw_parts_mut(p0, frames) };
            let right = unsafe { std::slice::from_raw_parts_mut(p1, frames) };
            left.fill(0.0);
            right.fill(0.0);
            ring.pop_planar(left, right, frames, trim).frames
        };
        set_audio_chunk(&mut datas[0], written, 4);
        set_audio_chunk(&mut datas[1], written, 4);
    } else {
        let (ptr, cap_bytes) = mapped_bytes(&mut datas[0]);
        let frames = listen_frame_request(requested, cap_bytes).min(cap_bytes / 8);
        let written = if frames == 0 || ptr.is_null() {
            0
        } else {
            let dst = unsafe { std::slice::from_raw_parts_mut(ptr, frames * 2) };
            dst.fill(0.0);
            ring.pop_interleaved(dst, frames, trim).frames
        };
        set_audio_chunk(&mut datas[0], written, 8);
    }
}

fn mapped_frames(data: &mut pw::spa::buffer::Data, stride: usize) -> (*mut f32, usize) {
    match data.data() {
        Some(bytes) if bytes.len() >= stride => {
            (bytes.as_mut_ptr() as *mut f32, bytes.len() / stride)
        }
        _ => (std::ptr::null_mut(), 0),
    }
}

fn mapped_bytes(data: &mut pw::spa::buffer::Data) -> (*mut f32, usize) {
    match data.data() {
        Some(bytes) if !bytes.is_empty() => (bytes.as_mut_ptr() as *mut f32, bytes.len()),
        _ => (std::ptr::null_mut(), 0),
    }
}

fn set_audio_chunk(data: &mut pw::spa::buffer::Data, frames: usize, stride: i32) {
    *data.chunk_mut().offset_mut() = 0;
    *data.chunk_mut().stride_mut() = stride;
    *data.chunk_mut().size_mut() = (frames.saturating_mul(stride as usize)) as u32;
}

fn spawn_monitor(
    core: &pw::core::Core,
    node_name: &str,
    shared: Arc<ProcessShared>,
) -> Option<CueStream> {
    match connect_monitor(core, node_name, shared) {
        Ok((stream, listener)) => {
            let stream: pw::stream::StreamBox<'static> = unsafe { std::mem::transmute(stream) };
            Some(CueStream {
                _listener: listener,
                _stream: stream,
            })
        }
        Err(err) => {
            eprintln!("omamix: monitor stream: {err}");
            None
        }
    }
}

struct LoopShared {
    pending: Mutex<Vec<Pending>>,
    view: Option<Arc<WindowView>>,
    control: Option<Arc<ControlState>>,
    inner: RefCell<LoopInner>,
    recorder: RefCell<crate::recorder::Recorder>,
}

enum Pending {
    Global(GlobalObject<PropertiesBox>),
    Remove(u32),
    Info {
        id: u32,
        props: Vec<(String, String)>,
    },
    LinkState {
        key: u64,
        active: bool,
        error: bool,
    },
    Metadata {
        key: String,
        value: Option<String>,
    },
    TargetMeta {
        subject: u32,
        key: String,
        spa_type: String,
        value: Option<String>,
    },
    CoreDone {
        id: u32,
        seq: pw::spa::utils::result::AsyncSeq,
    },
    Props {
        id: u32,
        bytes: Vec<u8>,
    },
}

#[derive(Clone, Copy)]
enum Leave {
    Restore {
        since: Instant,
    },
    Sync {
        seq: pw::spa::utils::result::AsyncSeq,
        since: Instant,
    },
}

struct LoopInner {
    instance: String,
    scene: Scene,
    tone: bool,
    fallback_missing_devices: bool,
    queue: CommandQueue,
    ready_tx: Option<std::sync::mpsc::Sender<Boot>>,
    ready_sent: bool,
    own: Option<OwnClient>,
    mix_mic_node: Option<u32>,
    filter_node: Option<u32>,
    source_seen: bool,
    sink_seen: bool,
    default_source: Option<String>,
    default_sink: Option<String>,
    listen_target: Option<String>,
    configured_source: Option<String>,
    configured_seen: bool,
    settle_round: u8,
    settle_pending: Option<pw::spa::utils::result::AsyncSeq>,
    saw_settle_done: bool,
    strips_checked: bool,
    started: Instant,
    list_tx: Option<std::sync::mpsc::Sender<Vec<route::ListedNode>>>,
    published: bool,
    engine_linked: bool,
    engine_saw_edges: bool,
    engine_link_keys: Vec<u64>,
    engine_up: [bool; 2],
    engine_tries: u8,
    engine_wait: u8,
    retired_slots: Vec<usize>,
    quit: bool,
    nodes: HashMap<u32, NodeRec>,
    ports: HashMap<u32, PortRec>,
    edges: HashMap<u32, LinkEdge>,
    link_ports: HashMap<u32, (u32, u32)>,
    taps: HashMap<u32, Tap>,
    refused: HashMap<u32, bool>,
    unlinked_clients: HashSet<u32>,
    clients: HashMap<u32, ClientRec>,
    bind_queue: Vec<GlobalObject<PropertiesBox>>,
    bindings: Vec<Binding>,
    links: HashMap<u64, LiveLink>,
    next_link_key: u64,
    adapter: Option<pw::node::Node>,
    desktop: Option<pw::node::Node>,
    desktop_node: Option<u32>,
    mix_minus: Option<pw::node::Node>,
    mix_minus_node: Option<u32>,
    minus_link_keys: Vec<u64>,
    minus_saw_edges: bool,
    metadata: Option<pw::metadata::Metadata>,
    metadata_listener: Option<pw::metadata::MetadataListener>,
    routes: desktop_route::DesktopRoutes,
    route_status: Vec<(u64, RouteState)>,
    devices: HashMap<u32, DeviceRec>,
    leave: Option<Leave>,
    core: *mut pw::sys::pw_core,
    registry: *mut pw::sys::pw_registry,
    stats_logged: Option<Instant>,
}

#[derive(Default)]
struct ClientRec {
    binary: String,
    application_name: String,
}

struct NodeRec {
    identity: NodeIdentity,
    bound: bool,
    level: Option<SourceLevel>,
    logged_muted: Option<bool>,
    props_polls: u8,
}

struct DeviceRec {
    keys: Vec<String>,
    form_factor: String,
    bus: String,
    bluez_profile: String,
}

#[derive(Default)]
struct SourceLevel {
    mute: bool,
    soft_mute: bool,
    volumes: Vec<f32>,
    saw_volumes: bool,
    soft_volumes: Vec<f32>,
    saw_soft_volumes: bool,
}

struct PropsPatch {
    mute: Option<bool>,
    soft_mute: Option<bool>,
    volumes: Option<Vec<f32>>,
    soft_volumes: Option<Vec<f32>>,
}

impl SourceLevel {
    fn apply(&mut self, patch: &PropsPatch) {
        if let Some(mute) = patch.mute {
            self.mute = mute;
        }
        if let Some(mute) = patch.soft_mute {
            self.soft_mute = mute;
        }
        if let Some(volumes) = &patch.volumes {
            self.volumes.clone_from(volumes);
            self.saw_volumes = true;
        }
        if let Some(volumes) = &patch.soft_volumes {
            self.soft_volumes.clone_from(volumes);
            self.saw_soft_volumes = true;
        }
    }

    fn is_muted(&self) -> bool {
        let volumes = self.saw_volumes.then_some(self.volumes.as_slice());
        let soft = self
            .saw_soft_volumes
            .then_some(self.soft_volumes.as_slice());
        omamix_core::db::source_feed_muted(self.mute, volumes, self.soft_mute, soft)
    }
}

impl PropsPatch {
    fn is_empty(&self) -> bool {
        self.mute.is_none()
            && self.soft_mute.is_none()
            && self.volumes.is_none()
            && self.soft_volumes.is_none()
    }
}

struct PortRec {
    node_id: u32,
    /// `port.id` on the node. Link factories use this, not the global id.
    port_id: Option<u32>,
    direction: String,
    name: String,
    channel: String,
}

struct Tap {
    phase: LinkPhase,
    slot: Option<usize>,
    linked: bool,
    saw_edges: bool,
    link_keys: Vec<u64>,
    tries: u8,
    wait: u8,
    revivals: u8,
    relinks: u8,
    stop_logged: bool,
}

struct LiveLink {
    _listener: pw::link::LinkListener,
    _link: pw::link::Link,
}

struct Binding {
    id: u32,
    _listener: ProxyListener,
    _proxy: ProxyKeep,
}

#[allow(dead_code)]
enum ProxyKeep {
    Node(pw::node::Node),
    Client(pw::client::Client),
    Port(pw::port::Port),
    Link(pw::link::Link),
    Metadata(pw::metadata::Metadata),
    Device(pw::device::Device),
}

#[allow(dead_code)]
enum ProxyListener {
    Node(pw::node::NodeListener),
    Client(pw::client::ClientListener),
    Port(pw::port::PortListener),
    Link(pw::link::LinkListener),
    Metadata(pw::metadata::MetadataListener),
    Device(pw::device::DeviceListener),
}

struct CueStream {
    _listener: pw::stream::StreamListener<MonitorData>,
    _stream: pw::stream::StreamBox<'static>,
}

struct CueKeep {
    monitor: Option<CueStream>,
    lock: MonitorSinkLock,
    sink_id: Option<u32>,
    sink_name: Option<String>,
    linked: HashSet<u32>,
    link_keys: Vec<u64>,
}

impl CueKeep {
    fn new() -> Self {
        Self {
            monitor: None,
            lock: MonitorSinkLock::new(),
            sink_id: None,
            sink_name: None,
            linked: HashSet::new(),
            link_keys: Vec::new(),
        }
    }
}

fn tick(
    shared: &Rc<LoopShared>,
    filter: &Rc<RefCell<Option<MixFilter>>>,
    monitor_keep: &Rc<RefCell<CueKeep>>,
    monitor_on: &Arc<AtomicBool>,
) -> bool {
    shared.recorder.borrow_mut().poll();
    let quit = drain_commands(shared, filter, monitor_on);
    sync_eq_rate(filter);
    sync_comp_rate(filter);
    sync_limit_rate(filter);
    sync_limit_quantum(filter);
    refresh_live_cap(filter);
    for _ in 0..8 {
        let batch = match shared.pending.lock() {
            Ok(mut pending) => std::mem::take(&mut *pending),
            Err(_) => break,
        };
        if batch.is_empty() {
            break;
        }
        for event in batch {
            apply_event(shared, event);
        }
        bind_outstanding(shared);
    }
    retire_ports(shared, filter);
    if shared.inner.borrow().quit {
        return true;
    }
    if shared.inner.borrow().leave.is_some() {
        let quit = advance_leave(shared);
        publish_view(shared, filter);
        return quit || shared.inner.borrow().quit;
    }
    advance_settle(shared);
    if list_if_ready(shared) {
        return true;
    }
    if reject_devices_if_ready(shared) {
        return true;
    }
    if shared.inner.borrow().quit {
        return true;
    }
    ensure_published(shared, filter);
    sync_cues(shared, filter, monitor_keep);
    if shared.inner.borrow().quit {
        return true;
    }
    link_engine(shared);
    sync_mix_minus(shared, filter);
    reconcile(shared, filter);
    {
        let mut inner = shared.inner.borrow_mut();
        poll_source_props(&mut inner);
        sync_source_mute_logs(&mut inner);
    }
    log_strip_meters(shared, filter);
    log_listen_exclude(shared);
    log_callback_stats(shared, filter, false);
    publish_ready(shared);
    service_routes(shared, &mut PwRoute { shared }, Instant::now(), false);
    publish_view(shared, filter);
    quit || shared.inner.borrow().quit
}

struct DeliveryFacts {
    null_cycles: u64,
    short_cycles: u64,
    nonfinite: u64,
    quantum_changes: u64,
    peer_rates: Vec<(u64, u32)>,
    double_capture: Vec<String>,
}

fn delivery_facts(shared: &LoopShared, filter: &RefCell<Option<MixFilter>>) -> DeliveryFacts {
    let inner = shared.inner.borrow();
    let borrowed = filter.borrow();
    let Some(engine) = borrowed.as_ref() else {
        return DeliveryFacts {
            null_cycles: 0,
            short_cycles: 0,
            nonfinite: 0,
            quantum_changes: 0,
            peer_rates: Vec::new(),
            double_capture: Vec::new(),
        };
    };
    let audio = engine.shared();
    DeliveryFacts {
        null_cycles: audio.null_cycles_total(),
        short_cycles: audio.short_cycles_total(),
        nonfinite: audio.nonfinite_total(),
        quantum_changes: audio.quantum_changes(),
        peer_rates: peer_rates_of(&inner),
        double_capture: double_capture_of(&inner),
    }
}

fn peer_rates_of(inner: &LoopInner) -> Vec<(u64, u32)> {
    let mut rates = HashMap::new();
    for (peer, tap) in &inner.taps {
        if tap.slot.is_none() {
            continue;
        }
        let Some(strip) = strip_for_peer(inner, *peer) else {
            continue;
        };
        let rate = inner
            .nodes
            .get(peer)
            .map(|node| node.identity.node_rate)
            .unwrap_or(0);
        if rate != 0 {
            rates.insert(strip.id.0, rate);
        }
    }
    let mut out: Vec<(u64, u32)> = rates.into_iter().collect();
    out.sort_by_key(|(id, _)| *id);
    out
}

fn double_capture_of(inner: &LoopInner) -> Vec<String> {
    let nodes: Vec<omamix_core::capture_warn::WarnNode> = inner
        .nodes
        .iter()
        .map(|(id, node)| {
            let mut binary = node.identity.binary.clone();
            let mut application_name = node.identity.application_name.clone();
            if let Some(client_id) = node.identity.client_id
                && let Some(client) = inner.clients.get(&client_id)
            {
                if binary.is_empty() {
                    binary.clone_from(&client.binary);
                }
                if application_name.is_empty() {
                    application_name.clone_from(&client.application_name);
                }
            }
            omamix_core::capture_warn::WarnNode {
                id: *id,
                node_name: node.identity.node_name.clone(),
                media_class: node.identity.media_class.clone(),
                binary,
                application_name,
                client_id: node.identity.client_id,
                capture_sink: node.identity.capture_sink,
                target_object: node.identity.target_object.clone(),
                owned: node.identity.omamix_owned,
            }
        })
        .collect();
    let ports: Vec<omamix_core::capture_warn::WarnPort> = inner
        .ports
        .values()
        .map(|port| omamix_core::capture_warn::WarnPort {
            node_id: port.node_id,
            port_id: port.port_id.unwrap_or(0),
            name: port.name.clone(),
            direction: port.direction.clone(),
        })
        .collect();
    let links: Vec<omamix_core::capture_warn::WarnLink> = inner
        .edges
        .iter()
        .map(|(id, edge)| {
            let (output_port, input_port) = inner.link_ports.get(id).copied().unwrap_or((0, 0));
            omamix_core::capture_warn::WarnLink {
                output_node: edge.output_node,
                output_port,
                input_node: edge.input_node,
                input_port,
            }
        })
        .collect();
    let setting = inner.scene.master.monitor_sink.clone();
    let listen_name = if setting.trim() == graph::MONITOR_SINK_DEFAULT {
        inner.listen_target.clone().unwrap_or_default()
    } else {
        setting
    };
    let listen_sink = if listen_name.is_empty() {
        None
    } else {
        find_playback_sink(inner, &listen_name)
    };
    let carry = listen_sink.into_iter().collect::<Vec<_>>();
    omamix_core::capture_warn::double_captures(&omamix_core::capture_warn::WarnGraph {
        nodes: &nodes,
        ports: &ports,
        links: &links,
        mix_mic: inner.mix_mic_node,
        listen_sink,
        listen_name: &listen_name,
        carry_sinks: &carry,
    })
}

fn publish_view(shared: &LoopShared, filter: &RefCell<Option<MixFilter>>) {
    let record = {
        let mut recorder = shared.recorder.borrow_mut();
        recorder.poll();
        recorder.status()
    };
    if shared.view.is_none() && shared.control.is_none() {
        return;
    }
    let inner = shared.inner.borrow();
    let catalog = listed_nodes(&inner);
    let sinks = route::listed_sinks(&catalog_nodes(&inner), inner.own.as_ref());
    let default_source = resolved_default_name(&inner);
    let ready = inner.settle_round >= 3;
    let published = inner.published;
    let strip_muted = muted_strips(&inner);
    let (
        master_peak,
        master_rms,
        master_clip,
        strips,
        strip_clips,
        strip_gr,
        master_gr,
        master_limit_gr,
        xruns,
        listen_underruns,
        listen_overruns,
        listen_fill,
        listen_rate_fault,
        sample_rate,
        quantum,
        strip_slots,
    ) = if let Some(engine) = filter.borrow().as_ref() {
        let audio = engine.shared();
        let mut best: HashMap<u64, (f32, f32)> = HashMap::new();
        let mut clips: HashMap<u64, u64> = HashMap::new();
        let mut reductions: HashMap<u64, f32> = HashMap::new();
        let mut slots: HashMap<u64, u16> = HashMap::new();
        for (peer, tap) in &inner.taps {
            let Some(slot) = tap.slot else {
                continue;
            };
            let Some(strip) = strip_for_peer(&inner, *peer) else {
                continue;
            };
            let (peak, rms) = audio.strip_meters.load(slot);
            let entry = best
                .entry(strip.id.0)
                .or_insert((f32::NEG_INFINITY, f32::NEG_INFINITY));
            if peak > entry.0 {
                entry.0 = peak;
            }
            if rms > entry.1 {
                entry.1 = rms;
            }
            let clip = clips.entry(strip.id.0).or_insert(0);
            *clip = clip.saturating_add(audio.strip_meters.clip_count(slot));
            let reduction = engine.strip_reduction(slot);
            let gr = reductions.entry(strip.id.0).or_insert(0.0);
            if reduction < *gr {
                *gr = reduction;
            }
            if let Ok(slot) = u16::try_from(slot) {
                slots.entry(strip.id.0).or_insert(slot);
            }
        }
        let mut strips = Vec::new();
        for (id, (peak, rms)) in best {
            strips.push((id, peak, rms));
        }
        let mut strip_clips = Vec::new();
        for (id, count) in clips {
            strip_clips.push((id, count));
        }
        let mut strip_gr = Vec::new();
        for (id, gr) in reductions {
            strip_gr.push((id, gr));
        }
        let mut strip_slots = Vec::new();
        for (id, slot) in slots {
            strip_slots.push((id, slot));
        }
        let (master_peak, master_rms) = audio.meter.load();
        let master_clip = audio.master_clip.load();
        (
            master_peak,
            master_rms,
            master_clip,
            strips,
            strip_clips,
            strip_gr,
            engine.master_comp_reduction(),
            engine.master_limit_reduction(),
            engine.callback_over(),
            audio.listen.underruns(),
            audio.listen.overruns(),
            audio.listen.fill(),
            audio.listen.rate_fault(),
            audio.observed_rate.load(Ordering::Relaxed),
            {
                let clock = audio.last_quantum();
                if clock != 0 {
                    clock
                } else {
                    engine.graph_quantum()
                }
            },
            strip_slots,
        )
    } else {
        (
            f32::NEG_INFINITY,
            f32::NEG_INFINITY,
            0,
            Vec::new(),
            Vec::new(),
            Vec::new(),
            0.0,
            0.0,
            0,
            0,
            0,
            0,
            false,
            0,
            0,
            Vec::new(),
        )
    };
    let strip_routes = inner.route_status.clone();
    let mix_mic_listeners = mix_mic_listeners(&inner);
    let scene = inner.scene.clone();
    drop(inner);
    let facts = delivery_facts(shared, filter);
    let publish_mix_minus = scene.master.publish_mix_minus;
    let mix_minus_exclude: Vec<(u64, bool)> = scene
        .strips
        .iter()
        .map(|strip| (strip.id.0, strip.mix_minus_exclude))
        .collect();
    let listen_exclude: Vec<(u64, bool)> = scene
        .strips
        .iter()
        .map(|strip| (strip.id.0, strip.listen_exclude))
        .collect();
    if let Some(control) = &shared.control {
        control.publish(
            scene,
            Levels {
                catalog: catalog.clone(),
                sinks: sinks.clone(),
                default_source: default_source.clone(),
                catalog_ready: ready,
                published,
                failure: None,
                master_peak,
                master_rms,
                master_clip,
                strips: strips.clone(),
                strip_clips: strip_clips.clone(),
                strip_gr: strip_gr.clone(),
                master_gr,
                master_limit_gr,
                xruns,
                listen_underruns,
                listen_overruns,
                listen_fill,
                listen_rate_fault,
                sample_rate,
                quantum,
                strip_slots: strip_slots.clone(),
                strip_muted: strip_muted.clone(),
                momentary_lufs: f32::NEG_INFINITY,
                short_term_lufs: f32::NEG_INFINITY,
                sample_peak: f32::NEG_INFINITY,
                integrated_lufs: None,
                master_scope_l: Vec::new(),
                master_scope_r: Vec::new(),
                strip_scopes: Vec::new(),
                strip_routes: strip_routes.clone(),
                scene_epoch: 0,
                preset_epoch: 0,
                mix_mic_listeners,
                publish_mix_minus,
                mix_minus_exclude,
                mix_minus_known: true,
                listen_exclude,
                listen_exclude_known: true,
                null_cycles: facts.null_cycles,
                short_cycles: facts.short_cycles,
                nonfinite: facts.nonfinite,
                quantum_changes: facts.quantum_changes,
                peer_rates: facts.peer_rates.clone(),
                double_capture: facts.double_capture.clone(),
                record: record.clone(),
            },
        );
        control.discard_if_idle();
    }
    let Some(view) = &shared.view else {
        return;
    };
    view.publish(WindowSnapshot {
        catalog,
        sinks,
        default_source,
        catalog_ready: ready,
        published,
        failure: None,
        master_peak,
        master_rms,
        master_clip,
        strips,
        strip_clips,
        strip_gr,
        master_gr,
        master_limit_gr,
        xruns,
        listen_underruns,
        listen_overruns,
        listen_fill,
        listen_rate_fault,
        sample_rate,
        quantum,
        strip_slots,
        strip_muted,
        strip_routes,
        mix_mic_listeners,
        null_cycles: facts.null_cycles,
        short_cycles: facts.short_cycles,
        nonfinite: facts.nonfinite,
        quantum_changes: facts.quantum_changes,
        peer_rates: facts.peer_rates,
        double_capture: facts.double_capture,
        record,
    });
}

/// Rebuild EQ coefficients when the callback's rate is not the published one.
///
/// The audio callback only stores the rate. This runs on the loop thread.
fn sync_eq_rate(filter: &RefCell<Option<MixFilter>>) {
    let mut borrowed = filter.borrow_mut();
    let Some(filter) = borrowed.as_mut() else {
        return;
    };
    let rate = filter.shared().observed_rate.load(Ordering::Relaxed);
    if rate != 0 {
        filter.set_eq_rate(rate);
    }
}

/// Rebuild compressor coefficients when the callback's rate is not the published one.
///
/// The audio callback only stores the rate. This runs on the loop thread.
fn sync_comp_rate(filter: &RefCell<Option<MixFilter>>) {
    let mut borrowed = filter.borrow_mut();
    let Some(filter) = borrowed.as_mut() else {
        return;
    };
    let rate = filter.shared().observed_rate.load(Ordering::Relaxed);
    if rate != 0 {
        filter.set_comp_rate(rate);
    }
}

/// Rebuild limiter coefficients when the callback's rate is not the published one.
///
/// The audio callback only stores the rate. This runs on the loop thread.
/// Until it runs, the callback still limits: it recomputes the delay at the
/// rate it is processing. `set_limit_rate` also publishes `ProcessLatency`.
fn sync_limit_rate(filter: &RefCell<Option<MixFilter>>) {
    let mut borrowed = filter.borrow_mut();
    let Some(filter) = borrowed.as_mut() else {
        return;
    };
    let rate = filter.shared().observed_rate.load(Ordering::Relaxed);
    if rate != 0 {
        filter.set_limit_rate(rate);
    }
}

/// Apply the callback quantum to the master 0 ms cap.
///
/// The audio callback stores the frame count and the rate. This runs on the
/// loop thread from the 50 ms engine timer and publishes ProcessLatency and
/// port Latency for the delay that callback is applying.
fn sync_limit_quantum(filter: &RefCell<Option<MixFilter>>) {
    let mut borrowed = filter.borrow_mut();
    let Some(filter) = borrowed.as_mut() else {
        return;
    };
    filter.sync_limit_quantum();
}

fn refresh_live_cap(filter: &RefCell<Option<MixFilter>>) {
    let (rate, quantum, enabled, lookahead) = {
        let borrowed = filter.borrow();
        let Some(engine) = borrowed.as_ref() else {
            return;
        };
        let rate = engine.shared().observed_rate.load(Ordering::Relaxed);
        let quantum = engine.graph_quantum();
        if rate == 0 || quantum == 0 {
            return;
        }
        let settings = engine.master_limit_settings();
        if engine.cap_matches(rate, quantum, settings.enabled(), settings.lookahead_ms()) {
            drop(borrowed);
            if let Some(engine) = filter.borrow_mut().as_mut() {
                engine.note_cap_stable();
            }
            return;
        }
        (rate, quantum, settings.enabled(), settings.lookahead_ms())
    };
    let report = omamix_core::live_cap::calibrate_live_cap(rate, quantum, enabled, lookahead);
    let mut borrowed = filter.borrow_mut();
    let Some(engine) = borrowed.as_mut() else {
        return;
    };
    let rate_now = engine.shared().observed_rate.load(Ordering::Relaxed);
    let quantum_now = engine.graph_quantum();
    if rate_now != rate || quantum_now != quantum {
        return;
    }
    engine.store_live_cap(rate, quantum, enabled, lookahead, report.cap);
    let budget_us = report.budget.as_micros();
    eprintln!(
        "omamix: live cap {} at {rate} Hz quantum {quantum} budget_us {budget_us} master_us {} all_live_us {}",
        report.cap,
        join_us(&report.master_tries),
        join_us(&report.all_live_tries)
    );
}

fn join_us(tries: &[Duration]) -> String {
    let mut out = String::new();
    for (index, sample) in tries.iter().enumerate() {
        if index > 0 {
            out.push(',');
        }
        out.push_str(&sample.as_micros().to_string());
    }
    out
}

fn strip_meters_requested() -> bool {
    static FLAG: OnceLock<bool> = OnceLock::new();
    *FLAG.get_or_init(|| std::env::var_os("OMAMIX_LOG_METERS").is_some())
}

fn format_meter(db: f32) -> String {
    if db.is_finite() {
        format!("{db:.1}")
    } else {
        "silent".to_string()
    }
}

fn log_strip_meters(shared: &LoopShared, filter: &RefCell<Option<MixFilter>>) {
    if !strip_meters_requested() {
        return;
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or(0);
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let next = NEXT.load(Ordering::Relaxed);
    if now < next {
        return;
    }
    NEXT.store(now.saturating_add(400), Ordering::Relaxed);
    let borrowed = filter.borrow();
    let Some(engine) = borrowed.as_ref() else {
        return;
    };
    let inner = shared.inner.borrow();
    let audio = engine.shared();
    for (peer, tap) in &inner.taps {
        let Some(slot) = tap.slot else {
            continue;
        };
        let Some(strip) = strip_for_peer(&inner, *peer) else {
            continue;
        };
        let (peak, rms) = audio.strip_meters.load(slot);
        let node = inner
            .nodes
            .get(peer)
            .map(|node| node.identity.node_name.as_str())
            .unwrap_or("");
        eprintln!(
            "omamix: strip meter id {} node {node} peak {} rms {}",
            strip.id.0,
            format_meter(peak),
            format_meter(rms)
        );
    }
}

fn log_listen_exclude(shared: &LoopShared) {
    let inner = shared.inner.borrow();
    let mut mask = 0u64;
    for (index, strip) in inner.scene.strips.iter().enumerate() {
        if index < 64 && strip.listen_exclude {
            mask |= 1_u64 << index;
        }
    }
    static LAST: AtomicU64 = AtomicU64::new(0);
    if LAST.swap(mask, Ordering::Relaxed) == mask {
        return;
    }
    if mask == 0 {
        eprintln!("omamix: listen exclude none");
        return;
    }
    for strip in &inner.scene.strips {
        if strip.listen_exclude {
            eprintln!("omamix: listen exclude id {} yes", strip.id.0);
        }
    }
}

fn log_callback_stats(shared: &LoopShared, filter: &RefCell<Option<MixFilter>>, force: bool) {
    let due = {
        let inner = shared.inner.borrow();
        force
            || inner
                .stats_logged
                .is_none_or(|at| at.elapsed() >= Duration::from_secs(2))
    };
    if !due {
        return;
    }
    let summary = filter
        .borrow()
        .as_ref()
        .map(|engine| engine.shared().callback_summary());
    let Some((p50, p99, max, n, over)) = summary else {
        return;
    };
    if n == 0 && !force {
        return;
    }
    shared.inner.borrow_mut().stats_logged = Some(Instant::now());
    eprintln!("omamix: callback us p50 {p50} p99 {p99} max {max} n {n} over {over}");
}

fn drain_commands(
    shared: &LoopShared,
    filter: &RefCell<Option<MixFilter>>,
    monitor_on: &AtomicBool,
) -> bool {
    let mut commands = Vec::new();
    {
        let inner = shared.inner.borrow();
        while let Some(command) = inner.queue.try_recv() {
            commands.push(command);
        }
    }
    let mut quit = false;
    for command in commands {
        match command {
            EngineCommand::ReplaceScene(scene) => {
                let master = scene.master.clone();
                shared.inner.borrow_mut().scene = *scene;
                reapply_strip_controls(shared, filter);
                if let Some(filter) = filter.borrow_mut().as_mut() {
                    apply_saved_master(filter, &master);
                }
            }
            other => {
                if let Some(msg) = engine_command_msg(other)
                    && apply_loop_msg(&msg, shared, filter, monitor_on)
                {
                    quit = true;
                }
            }
        }
    }
    quit
}

fn reapply_strip_controls(shared: &LoopShared, filter: &RefCell<Option<MixFilter>>) {
    let (master_db, listen_trim, pairs) = {
        let inner = shared.inner.borrow();
        let mut pairs = Vec::new();
        for (peer, tap) in &inner.taps {
            let Some(slot) = tap.slot else {
                continue;
            };
            let Some(strip) = strip_for_peer(&inner, *peer) else {
                continue;
            };
            pairs.push((strip, slot));
        }
        (
            inner.scene.master.fader_db(),
            inner.scene.master.listen_trim_db(),
            pairs,
        )
    };
    let mut borrowed = filter.borrow_mut();
    let Some(engine) = borrowed.as_mut() else {
        return;
    };
    engine.shared().params.set_master_db(master_db);
    engine.shared().params.set_listen_trim_db(listen_trim);
    for (strip, slot) in pairs {
        apply_live_strip(engine, &strip, slot);
    }
    drop(borrowed);
    publish_ducking(shared, filter);
}

fn publish_ducking(shared: &LoopShared, filter: &RefCell<Option<MixFilter>>) {
    let block = {
        let inner = shared.inner.borrow();
        let mut slots = Vec::new();
        for (peer, tap) in &inner.taps {
            let Some(slot) = tap.slot else {
                continue;
            };
            let Some(strip) = strip_for_peer(&inner, *peer) else {
                continue;
            };
            slots.push((strip.id.0, slot as u32));
        }
        inner.scene.duck_block(&slots)
    };
    if let Some(engine) = filter.borrow().as_ref() {
        engine.publish_duck(block);
    }
}

fn apply_live_strip(engine: &mut MixFilter, strip: &Strip, slot: usize) {
    let Ok(slot) = u16::try_from(slot) else {
        return;
    };
    let bank = engine.shared();
    let _ = bank
        .strips
        .apply(slot, StripParamUpdate::FaderDb(strip.fader_db));
    let _ = bank
        .strips
        .apply(slot, StripParamUpdate::TrimDb(strip.input_gain_db));
    let _ = bank.strips.apply(slot, StripParamUpdate::Mute(strip.mute));
    let _ = bank.strips.apply(slot, StripParamUpdate::Solo(strip.solo));
    let _ = bank.strips.apply(slot, StripParamUpdate::Pan(strip.pan));
    let _ = bank
        .strips
        .apply(slot, StripParamUpdate::Enabled(strip.enabled));
    let _ = bank.strips.apply(
        slot,
        StripParamUpdate::MixMinusExclude(strip.mix_minus_exclude),
    );
    let _ = bank
        .strips
        .apply(slot, StripParamUpdate::ListenExclude(strip.listen_exclude));
    refresh_listen_split(&bank);
    engine.sync_strip_eq(slot, strip.eq_enabled, strip.eq);
    engine.sync_strip_comp(slot, strip.comp);
    engine.set_strip_nr(slot, strip.nr_enabled, strip.nr_mix);
}

fn apply_event(shared: &Rc<LoopShared>, event: Pending) {
    match event {
        Pending::Global(global) => note_global(shared, global),
        Pending::Remove(id) => note_remove(shared, id),
        Pending::Info { id, props } => note_info(shared, id, &props),
        Pending::LinkState { key, active, error } => note_link_state(shared, key, active, error),
        Pending::Metadata { key, value } => note_metadata(shared, &key, value.as_deref()),
        Pending::TargetMeta {
            subject,
            key,
            spa_type,
            value,
        } => note_target(shared, subject, &key, &spa_type, value.as_deref()),
        Pending::CoreDone { id, seq } => note_core_done(shared, id, seq),
        Pending::Props { id, bytes } => note_props(shared, id, &bytes),
    }
}

fn note_global(shared: &Rc<LoopShared>, global: GlobalObject<PropertiesBox>) {
    let props = global
        .props
        .as_ref()
        .map(|bag| dict_pairs(bag.dict()))
        .unwrap_or_default();
    let mut inner = shared.inner.borrow_mut();
    match global.type_ {
        pw::types::ObjectType::Node => {
            if !interesting_node(&props) {
                return;
            }
            let identity =
                NodeIdentity::from_props(props.iter().map(|(k, v)| (k.as_str(), v.as_str())));
            inner.nodes.insert(
                global.id,
                NodeRec {
                    identity,
                    bound: false,
                    level: None,
                    logged_muted: None,
                    props_polls: 0,
                },
            );
            if let Some(event) = link::registry_budget_event(link::RegistryKind::Node) {
                note_budget_event(&mut inner, event);
            }
            note_owned_ids(&mut inner);
        }
        pw::types::ObjectType::Port => {
            let port = port_from_props(global.id, &props);
            let node_id = port.node_id;
            inner.ports.insert(global.id, port);
            revive_peer(&mut inner, node_id);
        }
        pw::types::ObjectType::Link => {
            if let Some(edge) = edge_from_props(&props) {
                inner.edges.insert(global.id, edge);
                inner
                    .link_ports
                    .insert(global.id, link_ports_from_props(&props));
                if let Some(event) = link::registry_budget_event(link::RegistryKind::Link) {
                    note_budget_event(&mut inner, event);
                }
            }
        }
        pw::types::ObjectType::Client => {
            remember_client(&mut inner, global.id, &props);
            if inner.own.is_none() && marks_our_client(&props, &inner.instance) {
                inner.own = Some(OwnClient {
                    client_id: global.id,
                    pid: std::process::id(),
                });
                note_owned_ids(&mut inner);
            }
        }
        pw::types::ObjectType::Metadata if prop(&props, "metadata.name") == Some("default") => {}
        pw::types::ObjectType::Device => {
            inner
                .devices
                .insert(global.id, device_rec(global.id, &props));
        }
        _ => {}
    }
    let should_bind = match global.type_ {
        pw::types::ObjectType::Node => inner.nodes.contains_key(&global.id),
        pw::types::ObjectType::Client => true,
        pw::types::ObjectType::Metadata => prop(&props, "metadata.name") == Some("default"),
        pw::types::ObjectType::Port => inner.ports.get(&global.id).is_some_and(|port| {
            port.port_id.is_none() || (port.node_id == 0 && port.direction.is_empty())
        }),
        pw::types::ObjectType::Link => !inner.edges.contains_key(&global.id),
        pw::types::ObjectType::Device => inner.devices.contains_key(&global.id),
        _ => false,
    };
    if should_bind {
        inner.bind_queue.push(global);
    }
}

fn note_remove(shared: &LoopShared, id: u32) {
    let mut inner = shared.inner.borrow_mut();
    let removed_port_nodes: Vec<u32> = inner
        .ports
        .iter()
        .filter(|(gid, port)| **gid == id || port.node_id == id)
        .map(|(_, port)| port.node_id)
        .collect();
    let removed_edges: Vec<LinkEdge> = inner
        .edges
        .iter()
        .filter(|(gid, edge)| **gid == id || edge.output_node == id || edge.input_node == id)
        .map(|(_, edge)| *edge)
        .collect();
    let had_node = inner.nodes.remove(&id).is_some();
    inner
        .ports
        .retain(|gid, port| *gid != id && port.node_id != id);
    inner
        .edges
        .retain(|gid, edge| *gid != id && edge.output_node != id && edge.input_node != id);
    let live_edges: HashSet<u32> = inner.edges.keys().copied().collect();
    inner.link_ports.retain(|gid, _| live_edges.contains(gid));
    if had_node && let Some(event) = link::registry_budget_event(link::RegistryKind::Node) {
        note_budget_event(&mut inner, event);
    }
    if !removed_edges.is_empty()
        && let Some(event) = link::registry_budget_event(link::RegistryKind::Link)
    {
        note_budget_event(&mut inner, event);
    }
    let filter = inner.filter_node;
    if let Some(filter) = filter {
        let peers: Vec<u32> = removed_edges
            .iter()
            .filter(|edge| edge.input_node == filter)
            .map(|edge| edge.output_node)
            .collect();
        for peer in peers {
            silent_unlink_peer(&mut inner, peer);
        }
    }
    for node_id in removed_port_nodes {
        revive_peer(&mut inner, node_id);
    }
    if inner.mix_mic_node == Some(id) {
        inner.mix_mic_node = None;
    }
    if inner.filter_node == Some(id) {
        inner.filter_node = None;
    }
    if inner.desktop_node == Some(id) {
        inner.desktop_node = None;
    }
    if inner.mix_minus_node == Some(id) {
        inner.mix_minus_node = None;
    }
    if inner.clients.remove(&id).is_some() {
        route::forget_client(&mut inner.unlinked_clients, id);
    }
    inner.devices.remove(&id);
    if let Some(tap) = inner.taps.remove(&id) {
        if let Some(slot) = tap.slot {
            inner.retired_slots.push(slot);
        }
        for key in tap.link_keys {
            inner.links.remove(&key);
        }
    }
    inner.bindings.retain(|binding| binding.id != id);
    inner.bind_queue.retain(|global| global.id != id);
}

fn note_info(shared: &LoopShared, id: u32, props: &[(String, String)]) {
    let mut inner = shared.inner.borrow_mut();
    let mut peer_port = None;
    if let Some(node) = inner.nodes.get_mut(&id) {
        let bound = NodeIdentity::from_props(props.iter().map(|(k, v)| (k.as_str(), v.as_str())));
        node.identity.merge_bind(&bound);
        node.bound = true;
    }
    if let Some(slot) = inner.devices.get_mut(&id) {
        merge_device(slot, device_rec(id, props));
    }
    note_owned_ids(&mut inner);
    if inner.clients.contains_key(&id) {
        remember_client(&mut inner, id, props);
        let instance = inner.instance.clone();
        if inner.own.is_none() && marks_our_client(props, &instance) {
            inner.own = Some(OwnClient {
                client_id: id,
                pid: std::process::id(),
            });
            note_owned_ids(&mut inner);
        }
    }
    if let Some(port) = inner.ports.get_mut(&id) {
        let parsed = port_from_props(id, props);
        let mut changed = false;
        if port.node_id == 0 {
            port.node_id = parsed.node_id;
            if parsed.node_id != 0 {
                changed = true;
            }
        }
        if port.port_id.is_none() {
            port.port_id = parsed.port_id;
            if parsed.port_id.is_some() {
                changed = true;
            }
        }
        if port.direction.is_empty() {
            port.direction = parsed.direction;
            if !port.direction.is_empty() {
                changed = true;
            }
        }
        if port.name.is_empty() {
            port.name = parsed.name;
        }
        if port.channel.is_empty() {
            port.channel = parsed.channel;
            if !port.channel.is_empty() {
                changed = true;
            }
        }
        if changed {
            peer_port = Some(port.node_id);
        }
    }
    if let Some(node_id) = peer_port {
        revive_peer(&mut inner, node_id);
    }
    if let Some(edge) = edge_from_props(props)
        && let std::collections::hash_map::Entry::Vacant(slot) = inner.edges.entry(id)
    {
        slot.insert(edge);
        inner
            .link_ports
            .entry(id)
            .or_insert_with(|| link_ports_from_props(props));
        if let Some(event) = link::registry_budget_event(link::RegistryKind::Link) {
            note_budget_event(&mut inner, event);
        }
    }
}

fn fail_tap(tap: &mut Tap, peer: u32) {
    if link::fail_budget(
        &mut tap.phase,
        &mut tap.linked,
        &mut tap.saw_edges,
        &mut tap.tries,
        &mut tap.wait,
    ) && link::claim_stop_log(&mut tap.stop_logged)
    {
        eprintln!("omamix: tap for node {peer} stopped retrying");
    }
}

fn fail_engine(inner: &mut LoopInner) {
    let keys = std::mem::take(&mut inner.engine_link_keys);
    for key in keys {
        inner.links.remove(&key);
    }
    inner.engine_up = [false, false];
    inner.engine_linked = false;
    inner.engine_saw_edges = false;
    let before = inner.engine_tries;
    if before < link::RETRY_LIMIT {
        link::arm_retry(&mut inner.engine_tries, &mut inner.engine_wait);
    }
    if before < link::RETRY_LIMIT && inner.engine_tries >= link::RETRY_LIMIT {
        eprintln!("omamix: Mix Mic engine link stopped retrying");
    } else if before < link::RETRY_LIMIT {
        eprintln!("omamix: Mix Mic engine link failed; linking it again later");
    }
}

fn note_link_state(shared: &LoopShared, key: u64, active: bool, error: bool) {
    let mut inner = shared.inner.borrow_mut();
    if !inner.links.contains_key(&key) {
        return;
    }
    if let Some(index) = inner.engine_link_keys.iter().position(|item| *item == key) {
        let mut sides = link::EngineSides {
            up: inner.engine_up,
            proxies: if inner.engine_link_keys.len() >= 2 {
                2
            } else {
                inner.engine_link_keys.len() as u8
            },
        };
        let drop_proxies = link::note_engine_link(&mut sides, index, active, error);
        if drop_proxies {
            fail_engine(&mut inner);
            return;
        }
        inner.engine_up = sides.up;
        inner.engine_linked = sides.ready();
        if inner.engine_linked {
            inner.engine_tries = 0;
            inner.engine_wait = 0;
        }
        return;
    }
    let peer = inner
        .taps
        .iter()
        .find_map(|(peer, tap)| tap.link_keys.contains(&key).then_some(*peer));
    let Some(peer) = peer else {
        return;
    };
    let keys = {
        let Some(tap) = inner.taps.get_mut(&peer) else {
            return;
        };
        if error {
            fail_tap(tap, peer);
            std::mem::take(&mut tap.link_keys)
        } else if active && tap.phase == LinkPhase::Linking {
            tap.phase = link::advance_link(LinkPhase::Linking, true);
            link::note_tap_success(
                &mut tap.tries,
                &mut tap.wait,
                &mut tap.revivals,
                &mut tap.relinks,
            );
            Vec::new()
        } else {
            Vec::new()
        }
    };
    for key in keys {
        inner.links.remove(&key);
    }
}

fn bind_outstanding(shared: &Rc<LoopShared>) {
    let batch = std::mem::take(&mut shared.inner.borrow_mut().bind_queue);
    for global in batch {
        bind_one(shared, &global);
    }
}

fn bind_one(shared: &Rc<LoopShared>, global: &GlobalObject<PropertiesBox>) {
    {
        let inner = shared.inner.borrow();
        if inner.nodes.get(&global.id).is_some_and(|node| node.bound)
            && matches!(global.type_, pw::types::ObjectType::Node)
        {
            return;
        }
    }
    let registry_ptr = shared.inner.borrow().registry;
    let registry = unsafe { &*registry_ptr.cast::<pw::registry::Registry>() };
    let id = global.id;
    let shared_loop = Rc::clone(shared);
    let push_info = move |props: Vec<(String, String)>| {
        if let Ok(mut pending) = shared_loop.pending.lock() {
            pending.push(Pending::Info { id, props });
        }
    };
    let binding = match global.type_ {
        pw::types::ObjectType::Node => {
            let Ok(node) = registry.bind::<pw::node::Node, _>(global) else {
                return;
            };
            let push_props = {
                let shared_loop = Rc::clone(shared);
                move |bytes: Vec<u8>| {
                    if let Ok(mut pending) = shared_loop.pending.lock() {
                        pending.push(Pending::Props { id, bytes });
                    }
                }
            };
            let listener = node
                .add_listener_local()
                .info(move |info| {
                    if let Some(props) = info.props() {
                        push_info(dict_pairs(props));
                    }
                })
                .param(move |_seq, param_id, _index, _next, param| {
                    if param_id != pw::spa::param::ParamType::Props {
                        return;
                    }
                    let Some(pod) = param else {
                        return;
                    };
                    push_props(pod.as_bytes().to_vec());
                })
                .register();
            let props_id = [pw::spa::param::ParamType::Props];
            node.subscribe_params(&props_id);
            node.enum_params(0, Some(pw::spa::param::ParamType::Props), 0, u32::MAX);
            Binding {
                id,
                _listener: ProxyListener::Node(listener),
                _proxy: ProxyKeep::Node(node),
            }
        }
        pw::types::ObjectType::Client => {
            let Ok(client) = registry.bind::<pw::client::Client, _>(global) else {
                return;
            };
            let listener = client
                .add_listener_local()
                .info(move |info| {
                    if let Some(props) = info.props() {
                        push_info(dict_pairs(props));
                    }
                })
                .register();
            Binding {
                id,
                _listener: ProxyListener::Client(listener),
                _proxy: ProxyKeep::Client(client),
            }
        }
        pw::types::ObjectType::Port => {
            let Ok(port) = registry.bind::<pw::port::Port, _>(global) else {
                return;
            };
            let listener = port
                .add_listener_local()
                .info(move |info| {
                    let mut props = info.props().map(dict_pairs).unwrap_or_default();
                    props.push(("port.id".into(), info.id().to_string()));
                    let direction = match info.direction() {
                        pw::spa::utils::Direction::Input => "in",
                        pw::spa::utils::Direction::Output => "out",
                        _ => "",
                    };
                    if !direction.is_empty() {
                        props.push(("port.direction".into(), direction.into()));
                    }
                    push_info(props);
                })
                .register();
            Binding {
                id,
                _listener: ProxyListener::Port(listener),
                _proxy: ProxyKeep::Port(port),
            }
        }
        pw::types::ObjectType::Metadata => {
            let Ok(metadata) = registry.bind::<pw::metadata::Metadata, _>(global) else {
                return;
            };
            let shared_loop = Rc::clone(shared);
            let listener = metadata
                .add_listener_local()
                .property(move |subject, key, spa_type, value| {
                    let Some(key) = key else {
                        return 0;
                    };
                    if let Ok(mut pending) = shared_loop.pending.lock() {
                        pending.push(Pending::Metadata {
                            key: key.to_string(),
                            value: value.map(str::to_string),
                        });
                        pending.push(Pending::TargetMeta {
                            subject,
                            key: key.to_string(),
                            spa_type: spa_type.unwrap_or("").to_string(),
                            value: value.map(str::to_string),
                        });
                    }
                    0
                })
                .register();
            let mut inner = shared.inner.borrow_mut();
            inner.metadata = Some(metadata);
            inner.metadata_listener = Some(listener);
            return;
        }
        pw::types::ObjectType::Link => {
            let Ok(link) = registry.bind::<pw::link::Link, _>(global) else {
                return;
            };
            let listener = link
                .add_listener_local()
                .info(move |info| {
                    let props = vec![
                        ("link.output.node".into(), info.output_node_id().to_string()),
                        ("link.input.node".into(), info.input_node_id().to_string()),
                        ("link.output.port".into(), info.output_port_id().to_string()),
                        ("link.input.port".into(), info.input_port_id().to_string()),
                    ];
                    push_info(props);
                })
                .register();
            Binding {
                id,
                _listener: ProxyListener::Link(listener),
                _proxy: ProxyKeep::Link(link),
            }
        }
        pw::types::ObjectType::Device => {
            let Ok(device) = registry.bind::<pw::device::Device, _>(global) else {
                return;
            };
            let listener = device
                .add_listener_local()
                .info(move |info| {
                    if let Some(props) = info.props() {
                        push_info(dict_pairs(props));
                    }
                })
                .register();
            Binding {
                id,
                _listener: ProxyListener::Device(listener),
                _proxy: ProxyKeep::Device(device),
            }
        }
        _ => return,
    };
    shared.inner.borrow_mut().bindings.push(binding);
    if matches!(global.type_, pw::types::ObjectType::Node)
        && let Some(node) = shared.inner.borrow_mut().nodes.get_mut(&id)
    {
        node.bound = true;
    }
}

fn reconcile(shared: &Rc<LoopShared>, filter: &Rc<RefCell<Option<MixFilter>>>) {
    let peers = {
        let inner = shared.inner.borrow();
        if inner.own.is_none() || inner.mix_mic_node.is_none() || inner.filter_node.is_none() {
            return;
        }
        wanted_peers(&inner)
    };
    let stale: Vec<u32> = {
        let inner = shared.inner.borrow();
        inner
            .taps
            .keys()
            .copied()
            .filter(|peer| !peers.contains(peer))
            .collect()
    };
    if !stale.is_empty() {
        let mut inner = shared.inner.borrow_mut();
        for peer in stale {
            let mix = inner.mix_mic_node.unwrap_or(0);
            let node_refs = node_refs(&inner);
            let edges: Vec<LinkEdge> = inner.edges.values().copied().collect();
            let graph = LoopGraph {
                mix_mic_node: mix,
                nodes: &node_refs,
                links: &edges,
            };
            let looped = mix != 0 && route::upstream_includes_mix_mic(peer, &graph);
            let client_id = inner
                .nodes
                .get(&peer)
                .and_then(|node| node.identity.client_id);
            let own_id = inner.own.map(|own| own.client_id);
            let had_tap = inner.taps.contains_key(&peer);
            let shared_client = had_tap
                && mix != 0
                && client_id.is_some_and(|id| {
                    Some(id) != own_id && route::client_captures_mix_mic(id, &graph)
                });
            if shared_client && let Some(id) = client_id {
                if route::claim_client_once(&mut inner.unlinked_clients, id) {
                    eprintln!(
                        "omamix: unlinking client {id}: a stream of that client captures Mix Mic"
                    );
                }
            } else if looped && inner.refused.insert(peer, true).is_none() {
                let name = inner
                    .nodes
                    .get(&peer)
                    .map(|node| node.identity.node_name.clone())
                    .unwrap_or_default();
                eprintln!("omamix: unlinking node {peer} ({name}): upstream includes Mix Mic");
            }
            drop_tap(&mut inner, peer);
        }
    }
    for peer in peers {
        ensure_tap(shared, filter, peer);
    }
}

fn note_props(shared: &LoopShared, id: u32, bytes: &[u8]) {
    let Some(patch) = parse_props_patch(bytes) else {
        return;
    };
    if patch.is_empty() {
        return;
    }
    let mut inner = shared.inner.borrow_mut();
    {
        let Some(node) = inner.nodes.get_mut(&id) else {
            return;
        };
        node.level
            .get_or_insert_with(SourceLevel::default)
            .apply(&patch);
    }
    sync_source_mute_logs(&mut inner);
}

fn parse_props_patch(bytes: &[u8]) -> Option<PropsPatch> {
    use pw::spa::pod::Value;
    use pw::spa::pod::deserialize::PodDeserializer;

    let (_, value) = PodDeserializer::deserialize_any_from(bytes).ok()?;
    let Value::Object(object) = value else {
        return None;
    };
    if object.id != pw::spa::sys::SPA_PARAM_Props
        && object.type_ != pw::spa::sys::SPA_TYPE_OBJECT_Props
    {
        return None;
    }
    let mut patch = PropsPatch {
        mute: None,
        soft_mute: None,
        volumes: None,
        soft_volumes: None,
    };
    for prop in object.properties {
        match prop.key {
            pw::spa::sys::SPA_PROP_mute => {
                if let Value::Bool(mute) = prop.value {
                    patch.mute = Some(mute);
                }
            }
            pw::spa::sys::SPA_PROP_softMute => {
                if let Value::Bool(mute) = prop.value {
                    patch.soft_mute = Some(mute);
                }
            }
            pw::spa::sys::SPA_PROP_channelVolumes => {
                if let Some(volumes) = float_list(&prop.value) {
                    patch.volumes = Some(volumes);
                }
            }
            pw::spa::sys::SPA_PROP_softVolumes => {
                if let Some(volumes) = float_list(&prop.value) {
                    patch.soft_volumes = Some(volumes);
                }
            }
            _ => {}
        }
    }
    Some(patch)
}

fn float_list(value: &pw::spa::pod::Value) -> Option<Vec<f32>> {
    use pw::spa::pod::{Value, ValueArray};
    match value {
        Value::ValueArray(ValueArray::Float(samples)) => Some(samples.clone()),
        Value::ValueArray(ValueArray::Double(samples)) => {
            Some(samples.iter().map(|sample| *sample as f32).collect())
        }
        Value::Float(sample) => Some(vec![*sample]),
        Value::Double(sample) => Some(vec![*sample as f32]),
        _ => None,
    }
}

fn sync_source_mute_logs(inner: &mut LoopInner) {
    let peers = wanted_peers(inner);
    for id in peers {
        let Some(node) = inner.nodes.get_mut(&id) else {
            continue;
        };
        let Some(level) = node.level.as_ref() else {
            continue;
        };
        let now = level.is_muted();
        let was = node.logged_muted;
        if let Some(line) = omamix_core::db::source_mute_log(id, was, now) {
            eprintln!("{line}");
        }
        if was != Some(now) {
            node.logged_muted = Some(now);
        }
    }
}

fn poll_source_props(inner: &mut LoopInner) {
    let peers = wanted_peers(inner);
    let due: Vec<u32> = peers
        .iter()
        .copied()
        .filter(|id| {
            inner
                .nodes
                .get(id)
                .is_some_and(|node| node.level.is_none() && node.props_polls < 4)
        })
        .collect();
    for id in &due {
        if let Some(node) = inner.nodes.get_mut(id) {
            node.props_polls = node.props_polls.saturating_add(1);
        }
    }
    let props_id = [pw::spa::param::ParamType::Props];
    for id in due {
        let Some(binding) = inner.bindings.iter().find(|binding| binding.id == id) else {
            continue;
        };
        let ProxyKeep::Node(node) = &binding._proxy else {
            continue;
        };
        node.subscribe_params(&props_id);
        node.enum_params(0, Some(pw::spa::param::ParamType::Props), 0, u32::MAX);
    }
}

fn muted_strips(inner: &LoopInner) -> Vec<(u64, bool)> {
    let mut acc: HashMap<u64, (u32, u32, u32)> = HashMap::new();
    for peer in wanted_peers(inner) {
        let Some(strip) = strip_for_peer(inner, peer) else {
            continue;
        };
        let entry = acc.entry(strip.id.0).or_insert((0, 0, 0));
        entry.0 += 1;
        if let Some(level) = inner.nodes.get(&peer).and_then(|node| node.level.as_ref()) {
            entry.1 += 1;
            if level.is_muted() {
                entry.2 += 1;
            }
        }
    }
    let mut out = Vec::new();
    for (id, (peers, known, muted)) in acc {
        out.push((id, peers > 0 && known == peers && muted == peers));
    }
    out
}

fn wanted_peers(inner: &LoopInner) -> Vec<u32> {
    let Some(mix) = inner.mix_mic_node else {
        return Vec::new();
    };
    let Some(own) = inner.own else {
        return Vec::new();
    };
    let node_refs: Vec<NodeRef> = inner
        .nodes
        .iter()
        .map(|(id, node)| NodeRef {
            id: *id,
            client_id: node.identity.client_id,
        })
        .collect();
    let edges: Vec<LinkEdge> = inner.edges.values().copied().collect();
    let graph = LoopGraph {
        mix_mic_node: mix,
        nodes: &node_refs,
        links: &edges,
    };
    let mut peers = Vec::new();
    let default_name = resolved_default_name(inner);
    for strip in &inner.scene.strips {
        match &strip.source {
            SourceKind::CaptureDevice { node_name } => {
                push_named_device(&mut peers, inner, &graph, mix, node_name);
            }
            SourceKind::DefaultSource => {
                if let Some(name) = default_name.as_deref() {
                    push_named_device(&mut peers, inner, &graph, mix, name);
                }
            }
            SourceKind::Application(_) => {
                for id in inner.nodes.keys().copied().collect::<Vec<_>>() {
                    if id == mix {
                        continue;
                    }
                    if inner.nodes.get(&id).is_some_and(|node| {
                        node.identity.node_name == desktop_route::DESKTOP_NODE_NAME
                            || node.identity.node_name == MIX_MINUS_NODE_NAME
                    }) {
                        continue;
                    }
                    let stream = playback_of(inner, id);
                    if route::strip_should_attach(strip, &stream, Some(&own), Some(&graph)) {
                        peers.push(id);
                    }
                }
            }
            SourceKind::OtherDesktopAudio => {}
        }
    }
    if inner
        .scene
        .strips
        .iter()
        .any(|strip| matches!(strip.source, SourceKind::OtherDesktopAudio))
    {
        let streams: Vec<PlaybackStream> = inner
            .nodes
            .keys()
            .map(|id| playback_of(inner, *id))
            .collect();
        for stream in inner
            .scene
            .other_desktop_streams(&streams, Some(&own), Some(&graph))
        {
            if let Some(id) = stream.node_id {
                if inner.nodes.get(&id).is_some_and(|node| {
                    node.identity.node_name == desktop_route::DESKTOP_NODE_NAME
                        || node.identity.node_name == MIX_MINUS_NODE_NAME
                }) {
                    continue;
                }
                peers.push(id);
            }
        }
    }
    peers.sort_unstable();
    peers.dedup();
    peers
}

fn push_named_device(
    peers: &mut Vec<u32>,
    inner: &LoopInner,
    graph: &LoopGraph<'_>,
    mix: u32,
    node_name: &str,
) {
    for (id, node) in &inner.nodes {
        if *id == mix
            || node.identity.node_name != node_name
            || node.identity.node_name == desktop_route::DESKTOP_NODE_NAME
        {
            continue;
        }
        if !route::is_capture_device_class(&node.identity.media_class) {
            continue;
        }
        if node.identity.omamix_owned
            || node.identity.node_name == MIX_MIC_NODE_NAME
            || node.identity.node_name == MIX_MINUS_NODE_NAME
        {
            continue;
        }
        if inner.filter_node == Some(*id) {
            continue;
        }
        if route::upstream_includes_mix_mic(*id, graph) {
            continue;
        }
        peers.push(*id);
    }
}

fn ensure_tap(shared: &Rc<LoopShared>, filter: &Rc<RefCell<Option<MixFilter>>>, peer: u32) {
    let open = filter
        .borrow()
        .as_ref()
        .is_some_and(|engine| engine.cap_settled());
    if !open {
        return;
    }
    relink_if_edges_gone(shared, peer);
    let refuse = {
        let inner = shared.inner.borrow();
        let mix = inner.mix_mic_node.unwrap_or(0);
        let refs = node_refs(&inner);
        let edges: Vec<LinkEdge> = inner.edges.values().copied().collect();
        let graph = LoopGraph {
            mix_mic_node: mix,
            nodes: &refs,
            links: &edges,
        };
        let name = inner
            .nodes
            .get(&peer)
            .map(|node| node.identity.node_name.clone())
            .unwrap_or_default();
        if mix != 0 && route::upstream_includes_mix_mic(peer, &graph) {
            Some(name)
        } else {
            None
        }
    };
    if let Some(name) = refuse {
        let mut inner = shared.inner.borrow_mut();
        if inner.refused.insert(peer, true).is_none() {
            eprintln!("omamix: not tapping node {peer} ({name}): upstream includes Mix Mic");
        }
        drop_tap(&mut inner, peer);
        return;
    }

    let (phase, slotted, peer_ports, our_ports) = {
        let mut inner = shared.inner.borrow_mut();
        if let Some(tap) = inner.taps.get_mut(&peer)
            && !link::allow_attempt(
                &mut tap.phase,
                &mut tap.linked,
                &mut tap.saw_edges,
                tap.tries,
                &mut tap.wait,
            )
        {
            return;
        }
        let slotted = inner.taps.get(&peer).is_some_and(|tap| tap.slot.is_some());
        let phase = inner
            .taps
            .get(&peer)
            .map(|tap| tap.phase)
            .unwrap_or(link::start_link(false));
        let endpoints = port_endpoints(&inner);
        let peer_ports = link::stereo_output_ports(&endpoints, peer);
        let our_ports = our_input_ports(&inner, peer);
        (phase, slotted, peer_ports, our_ports)
    };

    if !slotted && peer_ports.is_some() {
        let result = filter
            .borrow_mut()
            .as_mut()
            .ok_or(())
            .and_then(|engine| engine.add_tap_ports(peer));
        let mut inner = shared.inner.borrow_mut();
        let tap = inner.taps.entry(peer).or_insert(Tap {
            phase: link::start_link(false),
            slot: None,
            linked: false,
            saw_edges: false,
            link_keys: Vec::new(),
            tries: 0,
            wait: 0,
            revivals: 0,
            relinks: 0,
            stop_logged: false,
        });
        match result {
            Ok(slot) => tap.slot = Some(slot),
            Err(()) => {
                fail_tap(tap, peer);
                return;
            }
        }
        let saved = strip_for_peer(&inner, peer);
        let slot = inner.taps.get(&peer).and_then(|tap| tap.slot);
        drop(inner);
        if let Some(slot) = slot
            && let Some(strip) = saved
            && let Some(engine) = filter.borrow_mut().as_mut()
        {
            apply_saved_strip(engine, &strip, slot);
        }
        publish_ducking(shared, filter);
    }

    let ports_ready = peer_ports.is_some() && our_ports.is_some();
    let mut phase = phase;
    if phase == LinkPhase::WaitingForPorts {
        phase = link::advance_link(phase, ports_ready);
    } else if phase == LinkPhase::Linking && !ports_ready {
        phase = link::advance_link(phase, false);
    }
    {
        let mut inner = shared.inner.borrow_mut();
        let tap = inner.taps.entry(peer).or_insert(Tap {
            phase,
            slot: None,
            linked: false,
            saw_edges: false,
            link_keys: Vec::new(),
            tries: 0,
            wait: 0,
            revivals: 0,
            relinks: 0,
            stop_logged: false,
        });
        tap.phase = phase;
        if tap.linked || tap.phase != LinkPhase::Linking {
            return;
        }
        if peer_ports.is_none() || our_ports.is_none() {
            return;
        }
    }
    let (Some((out_fl, out_fr)), Some((in_fl, in_fr))) = (peer_ports, our_ports) else {
        return;
    };
    let filter_node = shared.inner.borrow().filter_node;
    let Some(filter_node) = filter_node else {
        return;
    };
    let pairs = [(out_fl, in_fl), (out_fr, in_fr)];
    let mut created = Vec::new();
    for (output_port, input_port) in pairs {
        match create_link(shared, peer, filter_node, output_port, input_port) {
            Ok(key) => created.push(key),
            Err(()) => {
                let mut inner = shared.inner.borrow_mut();
                if let Some(tap) = inner.taps.get_mut(&peer) {
                    fail_tap(tap, peer);
                    let keys = std::mem::take(&mut tap.link_keys);
                    for key in keys.into_iter().chain(created.drain(..)) {
                        inner.links.remove(&key);
                    }
                }
                return;
            }
        }
    }
    let mut inner = shared.inner.borrow_mut();
    if let Some(tap) = inner.taps.get_mut(&peer) {
        tap.linked = true;
        tap.link_keys.extend(created);
    }
}

fn create_link(
    shared: &Rc<LoopShared>,
    peer: u32,
    mix: u32,
    output_port: u32,
    input_port: u32,
) -> Result<u64, ()> {
    let core_ptr = shared.inner.borrow().core;
    let core = unsafe { &*core_ptr.cast::<pw::core::Core>() };
    let mut props = PropertiesBox::new();
    props.insert("link.output.node", peer.to_string());
    props.insert("link.output.port", output_port.to_string());
    props.insert("link.input.node", mix.to_string());
    props.insert("link.input.port", input_port.to_string());
    for (key, value) in link::link_properties() {
        props.insert(key, value);
    }
    let link = core
        .create_object::<pw::link::Link>("link-factory", &props)
        .map_err(|_| ())?;
    let key = {
        let mut inner = shared.inner.borrow_mut();
        let key = inner.next_link_key;
        inner.next_link_key = inner.next_link_key.wrapping_add(1);
        key
    };
    let shared_loop = Rc::clone(shared);
    let listener = link
        .add_listener_local()
        .info(move |info| {
            let error = matches!(info.state(), pw::link::LinkState::Error(_));
            let active = matches!(
                info.state(),
                pw::link::LinkState::Active | pw::link::LinkState::Paused
            );
            if let Ok(mut pending) = shared_loop.pending.lock() {
                pending.push(Pending::LinkState { key, active, error });
            }
        })
        .register();
    shared.inner.borrow_mut().links.insert(
        key,
        LiveLink {
            _listener: listener,
            _link: link,
        },
    );
    let _ = peer;
    Ok(key)
}

fn publish_ready(shared: &LoopShared) {
    let mut inner = shared.inner.borrow_mut();
    if inner.ready_sent || !inner.engine_linked {
        return;
    }
    let (Some(node_id), Some(own)) = (inner.mix_mic_node, inner.own) else {
        return;
    };
    if node_id == 0 {
        return;
    }
    inner.ready_sent = true;
    if let Some(tx) = inner.ready_tx.take() {
        let _ = tx.send(Boot::Ready(Ready {
            node_id,
            client_id: own.client_id,
        }));
    }
}

fn port_endpoints(inner: &LoopInner) -> Vec<PortEndpoint> {
    inner
        .ports
        .values()
        .filter_map(|port| {
            let id = port.port_id?;
            Some(PortEndpoint {
                id,
                node_id: port.node_id,
                direction: port.direction.clone(),
                channel: channel_label(&port.channel, &port.name),
            })
        })
        .collect()
}

fn our_input_ports(inner: &LoopInner, peer: u32) -> Option<(u32, u32)> {
    let mix = inner.filter_node?;
    let fl_name = format!("in-{peer}-FL");
    let fr_name = format!("in-{peer}-FR");
    let find = |name: &str| {
        inner.ports.values().find_map(|port| {
            if port.node_id == mix && port.name == name {
                port.port_id
            } else {
                None
            }
        })
    };
    Some((find(&fl_name)?, find(&fr_name)?))
}

fn port_from_props(global_id: u32, props: &[(String, String)]) -> PortRec {
    let _ = global_id;
    PortRec {
        node_id: prop(props, "node.id")
            .and_then(|v| v.parse().ok())
            .unwrap_or(0),
        port_id: prop(props, "port.id").and_then(|v| v.parse().ok()),
        direction: prop(props, "port.direction").unwrap_or("").to_string(),
        name: prop(props, "port.name").unwrap_or("").to_string(),
        channel: prop(props, "audio.channel").unwrap_or("").to_string(),
    }
}

fn link_ports_from_props(props: &[(String, String)]) -> (u32, u32) {
    let output = prop(props, "link.output.port")
        .and_then(|value| value.parse().ok())
        .unwrap_or(0);
    let input = prop(props, "link.input.port")
        .and_then(|value| value.parse().ok())
        .unwrap_or(0);
    (output, input)
}

fn edge_from_props(props: &[(String, String)]) -> Option<LinkEdge> {
    Some(LinkEdge {
        output_node: prop(props, "link.output.node")?.parse().ok()?,
        input_node: prop(props, "link.input.node")?.parse().ok()?,
    })
}

/// Mix Mic and the mix engine are ours only when the node carries
/// `omamix.owned` and its `client.id` is the client this process opened.
/// A foreign node that reuses the name is ignored.
fn note_owned_ids(inner: &mut LoopInner) {
    let Some(own_id) = inner.own.map(|own| own.client_id) else {
        return;
    };
    inner.mix_mic_node =
        select_owned_id(&inner.nodes, inner.mix_mic_node, own_id, MIX_MIC_NODE_NAME);
    inner.filter_node = select_owned_id(
        &inner.nodes,
        inner.filter_node,
        own_id,
        contract::FILTER_NODE_NAME,
    );
    inner.desktop_node = select_owned_id(
        &inner.nodes,
        inner.desktop_node,
        own_id,
        desktop_route::DESKTOP_NODE_NAME,
    );
    inner.mix_minus_node = select_owned_id(
        &inner.nodes,
        inner.mix_minus_node,
        own_id,
        MIX_MINUS_NODE_NAME,
    );
}

/// Keep an id from `pw_filter_get_node_id` until the registry describes that
/// node. A foreign node that reuses the name does not replace it. An unbound
/// node that still carries our name waits for bind before it can be dropped.
fn select_owned_id(
    nodes: &HashMap<u32, NodeRec>,
    recorded: Option<u32>,
    own_id: u32,
    name: &str,
) -> Option<u32> {
    if let Some(id) = nodes
        .iter()
        .find_map(|(id, node)| owned_name(node, own_id, name).then_some(*id))
    {
        return Some(id);
    }
    let id = recorded?;
    let Some(node) = nodes.get(&id) else {
        return Some(id);
    };
    if !node.bound
        && node.identity.node_name == name
        && node.identity.client_id.unwrap_or(own_id) == own_id
    {
        return Some(id);
    }
    None
}

fn owned_name(node: &NodeRec, own_id: u32, name: &str) -> bool {
    node.identity.omamix_owned
        && node.identity.client_id == Some(own_id)
        && node.identity.node_name == name
}

fn interesting_node(props: &[(String, String)]) -> bool {
    match prop(props, "media.class") {
        Some(class) if class.starts_with("Video") || class.starts_with("Midi") => false,
        Some(class) if class.contains("Audio") || class.contains("Stream") => true,
        None => true,
        Some(_) => false,
    }
}

fn marks_our_client(props: &[(String, String)], instance: &str) -> bool {
    if prop(props, INSTANCE_KEY) == Some(instance) {
        return true;
    }
    let pid = std::process::id().to_string();
    prop(props, "application.name") == Some("omamix")
        && prop(props, "application.process.id") == Some(pid.as_str())
}

fn prop<'a>(props: &'a [(String, String)], key: &str) -> Option<&'a str> {
    props
        .iter()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.as_str())
}

fn dict_pairs(dict: &pw::spa::utils::dict::DictRef) -> Vec<(String, String)> {
    dict.iter()
        .map(|(key, value)| (key.to_string(), value.to_string()))
        .collect()
}

fn channel_label(channel: &str, name: &str) -> String {
    if !channel.is_empty() {
        return channel.to_string();
    }
    for label in ["FL", "FR", "MONO", "FC", "AUX"] {
        if name == label
            || name.ends_with(&format!("_{label}"))
            || name.ends_with(&format!("-{label}"))
        {
            return label.to_string();
        }
    }
    String::new()
}

fn node_refs(inner: &LoopInner) -> Vec<NodeRef> {
    inner
        .nodes
        .iter()
        .map(|(id, node)| NodeRef {
            id: *id,
            client_id: node.identity.client_id,
        })
        .collect()
}

fn playback_of(inner: &LoopInner, id: u32) -> PlaybackStream {
    let Some(node) = inner.nodes.get(&id) else {
        let mut missing = PlaybackStream::app("", "");
        missing.media_class.clear();
        missing.binary.clear();
        return missing;
    };
    let mut stream = node.identity.playback_stream(id);
    if stream.binary.is_empty() {
        let client_binary = stream
            .client_id
            .and_then(|client_id| inner.clients.get(&client_id))
            .map(|client| client.binary.as_str())
            .unwrap_or("");
        stream.binary = route::resolve_binary(&stream.binary, client_binary);
    }
    stream
}

fn remember_client(inner: &mut LoopInner, id: u32, props: &[(String, String)]) {
    let rec = inner.clients.entry(id).or_default();
    if let Some(binary) = prop(props, "application.process.binary")
        && !binary.is_empty()
        && rec.binary.is_empty()
    {
        rec.binary = binary.to_string();
    }
    if let Some(name) = prop(props, "application.name")
        && !name.is_empty()
        && rec.application_name.is_empty()
    {
        rec.application_name = name.to_string();
    }
}

fn drop_tap(inner: &mut LoopInner, peer: u32) {
    let Some(tap) = inner.taps.remove(&peer) else {
        return;
    };
    if let Some(slot) = tap.slot {
        inner.retired_slots.push(slot);
    }
    for key in tap.link_keys {
        inner.links.remove(&key);
    }
}

fn retire_ports(shared: &LoopShared, filter: &RefCell<Option<MixFilter>>) {
    let slots = std::mem::take(&mut shared.inner.borrow_mut().retired_slots);
    if slots.is_empty() {
        return;
    }
    {
        let mut filter = filter.borrow_mut();
        let Some(engine) = filter.as_mut() else {
            return;
        };
        for slot in slots {
            engine.remove_tap_ports(slot);
        }
    }
    note_budget_event(&mut shared.inner.borrow_mut(), link::BudgetEvent::SlotFreed);
    publish_ducking(shared, filter);
}

fn note_budget_event(inner: &mut LoopInner, event: link::BudgetEvent) {
    for tap in inner.taps.values_mut() {
        let _ = link::apply_budget_event(
            event,
            tap.phase,
            &mut tap.tries,
            &mut tap.wait,
            &mut tap.saw_edges,
            &mut tap.revivals,
        );
    }
}

fn revive_peer(inner: &mut LoopInner, node_id: u32) {
    let Some(event) = link::port_budget_event(node_id, inner.filter_node, inner.mix_mic_node)
    else {
        return;
    };
    if let Some(tap) = inner.taps.get_mut(&node_id) {
        let _ = link::apply_budget_event(
            event,
            tap.phase,
            &mut tap.tries,
            &mut tap.wait,
            &mut tap.saw_edges,
            &mut tap.revivals,
        );
    }
}

fn silent_unlink_peer(inner: &mut LoopInner, peer: u32) {
    let keys = {
        let Some(tap) = inner.taps.get_mut(&peer) else {
            return;
        };
        if !link::note_silent_unlink(
            &mut tap.phase,
            &mut tap.linked,
            &mut tap.saw_edges,
            &mut tap.tries,
            &mut tap.wait,
            &mut tap.relinks,
        ) {
            return;
        }
        if tap.tries >= link::RETRY_LIMIT && link::claim_stop_log(&mut tap.stop_logged) {
            eprintln!("omamix: tap for node {peer} stopped retrying");
        }
        std::mem::take(&mut tap.link_keys)
    };
    for key in keys {
        inner.links.remove(&key);
    }
}

fn note_metadata(shared: &LoopShared, key: &str, value: Option<&str>) {
    let name = value.and_then(metadata::metadata_node_name);
    let mut inner = shared.inner.borrow_mut();
    if key == metadata::AUDIO_SOURCE_KEY {
        let seen = inner.source_seen;
        let previous = inner.default_source.clone();
        let observation = metadata::observe_default_source(previous.as_deref(), name.as_deref());
        if seen {
            match observation {
                DefaultDeviceObservation::Changed { now } => {
                    eprintln!("omamix: default source is now {now}");
                }
                DefaultDeviceObservation::MixMicIsDefault
                    if previous.as_deref() != Some(MIX_MIC_NODE_NAME) =>
                {
                    eprintln!("omamix: default source is now {MIX_MIC_NODE_NAME}");
                }
                _ => {}
            }
        }
        inner.source_seen = true;
        inner.default_source = name;
    } else if key == metadata::CONFIGURED_AUDIO_SOURCE_KEY {
        inner.configured_seen = true;
        inner.configured_source = name;
    } else if key == "default.audio.sink" {
        if inner.sink_seen
            && let DefaultDeviceObservation::Changed { now } =
                metadata::observe_default_sink(inner.default_sink.as_deref(), name.as_deref())
        {
            eprintln!("omamix: default sink is now {now}");
        }
        inner.sink_seen = true;
        inner.default_sink = name;
    }
}

fn scene_needs_device_check(scene: &Scene) -> bool {
    scene.strips.iter().any(|strip| {
        matches!(
            strip.source,
            SourceKind::CaptureDevice { .. } | SourceKind::DefaultSource
        )
    })
}

fn advance_settle(shared: &LoopShared) {
    let timed_out = {
        let inner = shared.inner.borrow();
        inner.settle_round < 3 && inner.started.elapsed() >= Duration::from_secs(2)
    };
    if timed_out {
        shared.inner.borrow_mut().settle_round = 3;
        return;
    }
    let round = {
        let mut inner = shared.inner.borrow_mut();
        if !inner.saw_settle_done {
            return;
        }
        inner.saw_settle_done = false;
        inner.settle_round
    };
    if round == 1 {
        match issue_sync(shared) {
            Some(seq) => {
                let mut inner = shared.inner.borrow_mut();
                inner.settle_round = 2;
                inner.settle_pending = Some(seq);
            }
            None => shared.inner.borrow_mut().settle_round = 3,
        }
    } else if round == 2 {
        shared.inner.borrow_mut().settle_round = 3;
    }
}

fn issue_sync(shared: &LoopShared) -> Option<pw::spa::utils::result::AsyncSeq> {
    let core_ptr = shared.inner.borrow().core;
    if core_ptr.is_null() {
        return None;
    }
    let core = unsafe { &*core_ptr.cast::<pw::core::Core>() };
    core.sync(0).ok()
}

fn note_core_done(shared: &LoopShared, id: u32, seq: pw::spa::utils::result::AsyncSeq) {
    if id != pw::core::PW_ID_CORE {
        return;
    }
    let mut inner = shared.inner.borrow_mut();
    if inner.settle_pending == Some(seq) {
        inner.saw_settle_done = true;
        inner.settle_pending = None;
    }
    if matches!(inner.leave, Some(Leave::Sync { seq: pending, .. }) if pending == seq) {
        inner.quit = true;
    }
}

fn list_if_ready(shared: &LoopShared) -> bool {
    let mut inner = shared.inner.borrow_mut();
    if inner.list_tx.is_none() || inner.settle_round < 3 {
        return false;
    }
    let listed = listed_nodes(&inner);
    if let Some(tx) = inner.list_tx.take() {
        let _ = tx.send(listed);
    }
    true
}

fn reject_devices_if_ready(shared: &LoopShared) -> bool {
    let ready = {
        let inner = shared.inner.borrow();
        inner.list_tx.is_none() && !inner.strips_checked && inner.settle_round >= 3
    };
    if !ready {
        return false;
    }
    let result = {
        let mut inner = shared.inner.borrow_mut();
        resolve_requested_devices(&mut inner)
    };
    match result {
        Ok(()) => {
            shared.inner.borrow_mut().strips_checked = true;
            false
        }
        Err(message) => {
            fail_usage(shared, &message);
            true
        }
    }
}

fn resolve_requested_devices(inner: &mut LoopInner) -> Result<(), String> {
    if inner.fallback_missing_devices {
        let catalog = catalog_nodes(inner);
        let missing = route::retarget_absent_devices(&mut inner.scene.strips, &catalog);
        for name in missing {
            eprintln!(
                "omamix: warning: device strip '{name}' is not on this machine, using the default source"
            );
        }
    }
    let mut wanted: Vec<String> = inner
        .scene
        .strips
        .iter()
        .filter_map(|strip| match &strip.source {
            SourceKind::CaptureDevice { node_name } => Some(node_name.clone()),
            _ => None,
        })
        .collect();
    let wants_default = inner
        .scene
        .strips
        .iter()
        .any(|strip| matches!(strip.source, SourceKind::DefaultSource));
    if wants_default {
        let snapshot = metadata::DefaultSourceSnapshot {
            audio_source: if inner.source_seen {
                inner.default_source.clone()
            } else {
                None
            },
            configured_audio_source: if inner.configured_seen {
                inner.configured_source.clone()
            } else {
                None
            },
        };
        let name = metadata::resolve_default_source(&snapshot)
            .map_err(|_| "no default audio source".to_string())?;
        if name == MIX_MIC_NODE_NAME {
            eprintln!("omamix: the default source is Mix Mic, so it is not attached to a strip");
        } else {
            if !inner.source_seen {
                inner.source_seen = true;
            }
            wanted.push(name);
        }
    }
    let catalog = catalog_nodes(inner);
    let missing = route::absent_device_names(&wanted, &catalog);
    if missing.is_empty() {
        Ok(())
    } else if missing.len() == 1 {
        Err(format!("device strip '{}' was not found", missing[0]))
    } else {
        let names = missing
            .iter()
            .map(|name| format!("'{name}'"))
            .collect::<Vec<_>>()
            .join(", ");
        Err(format!("device strips {names} were not found"))
    }
}

fn strip_for_peer(inner: &LoopInner, peer: u32) -> Option<Strip> {
    let name = inner
        .nodes
        .get(&peer)
        .map(|node| node.identity.node_name.as_str())
        .unwrap_or("");
    if let Some(strip) = inner.scene.strips.iter().find(|strip| {
        matches!(&strip.source, SourceKind::CaptureDevice { node_name } if node_name == name)
    }) {
        return Some(strip.clone());
    }
    let stream = playback_of(inner, peer);
    if let Some(strip) = inner.scene.strips.iter().find(|strip| {
        matches!(&strip.source, SourceKind::Application(key) if key.matches_stream(&stream))
    }) {
        return Some(strip.clone());
    }
    if resolved_default_name(inner).is_some_and(|default_name| default_name == name)
        && let Some(strip) = inner
            .scene
            .strips
            .iter()
            .find(|strip| matches!(strip.source, SourceKind::DefaultSource))
    {
        return Some(strip.clone());
    }
    if inner
        .scene
        .is_in_other_desktop(&stream, inner.own.as_ref(), None)
    {
        inner
            .scene
            .strips
            .iter()
            .find(|strip| matches!(strip.source, SourceKind::OtherDesktopAudio))
            .cloned()
    } else {
        None
    }
}

fn apply_saved_strip(engine: &mut MixFilter, strip: &Strip, slot: usize) {
    let Ok(slot) = u16::try_from(slot) else {
        return;
    };
    let bank = engine.shared();
    if strip.fader_db != 0.0 {
        let _ = bank
            .strips
            .apply(slot, StripParamUpdate::FaderDb(strip.fader_db));
    }
    if strip.input_gain_db != 0.0 {
        let _ = bank
            .strips
            .apply(slot, StripParamUpdate::TrimDb(strip.input_gain_db));
    }
    if strip.mute {
        let _ = bank.strips.apply(slot, StripParamUpdate::Mute(true));
    }
    if strip.solo {
        let _ = bank.strips.apply(slot, StripParamUpdate::Solo(true));
    }
    if strip.pan != 0.0 {
        let _ = bank.strips.apply(slot, StripParamUpdate::Pan(strip.pan));
    }
    if !strip.enabled {
        let _ = bank.strips.apply(slot, StripParamUpdate::Enabled(false));
    }
    if strip.mix_minus_exclude {
        let _ = bank
            .strips
            .apply(slot, StripParamUpdate::MixMinusExclude(true));
    }
    if strip.listen_exclude {
        let _ = bank
            .strips
            .apply(slot, StripParamUpdate::ListenExclude(true));
    }
    refresh_listen_split(&bank);
    engine.sync_strip_eq(slot, strip.eq_enabled, strip.eq);
    engine.sync_strip_comp(slot, strip.comp);
    engine.set_strip_nr(slot, strip.nr_enabled, strip.nr_mix);
}

fn apply_saved_master(engine: &mut MixFilter, master: &MasterBus) {
    engine
        .shared()
        .params
        .set_listen_trim_db(master.listen_trim_db());
    if master.fader_db() != 0.0 {
        engine.shared().params.set_master_db(master.fader_db());
    }
    engine.sync_master_eq(master.eq_enabled, master.eq);
    engine.sync_master_comp(master.comp);
    let mut limit = master.limit;
    if limit.enabled() != master.limiter_enabled {
        limit.set_enabled(master.limiter_enabled);
    }
    if limit.ceiling_db() != master.limiter_ceiling_dbtp {
        limit.set_ceiling_db(master.limiter_ceiling_dbtp);
    }
    if !limit_is_factory(limit) {
        engine.apply_saved_master_limit(limit);
    }
    engine.publish_chain(&master.chain);
}

fn limit_is_factory(settings: LimitSettings) -> bool {
    settings.enabled()
        && settings.ceiling_db() == LIMIT_CEILING_DEFAULT_DB
        && settings.lookahead_ms() == LIMIT_LOOKAHEAD_DEFAULT_MS
}

fn mix_mic_listeners(inner: &LoopInner) -> u32 {
    let Some(mix) = inner.mix_mic_node else {
        return 0;
    };
    let mut heard = HashSet::new();
    for edge in inner.edges.values() {
        if edge.output_node != mix {
            continue;
        }
        if let Some(node) = inner.nodes.get(&edge.input_node)
            && (node.identity.omamix_owned
                || node.identity.node_name == desktop_route::DESKTOP_NODE_NAME)
        {
            continue;
        }
        heard.insert(edge.input_node);
    }
    u32::try_from(heard.len()).unwrap_or(u32::MAX)
}

fn device_rec(global_id: u32, props: &[(String, String)]) -> DeviceRec {
    let identity = NodeIdentity::from_props(
        props
            .iter()
            .map(|(key, value)| (key.as_str(), value.as_str())),
    );
    let mut keys = Vec::new();
    if !identity.device_id.is_empty() {
        keys.push(identity.device_id);
    }
    let gid = global_id.to_string();
    if !keys.iter().any(|key| key == &gid) {
        keys.push(gid);
    }
    DeviceRec {
        keys,
        form_factor: identity.form_factor,
        bus: identity.bus,
        bluez_profile: identity.bluez_profile,
    }
}

fn merge_device(slot: &mut DeviceRec, incoming: DeviceRec) {
    if slot.form_factor.is_empty() {
        slot.form_factor = incoming.form_factor;
    }
    if slot.bus.is_empty() {
        slot.bus = incoming.bus;
    }
    if slot.bluez_profile.is_empty() {
        slot.bluez_profile = incoming.bluez_profile;
    }
    for key in incoming.keys {
        if !slot.keys.iter().any(|have| have == &key) {
            slot.keys.push(key);
        }
    }
}

fn resolved_role(inner: &LoopInner, identity: &NodeIdentity) -> (String, String, String, String) {
    let mut form_factor = identity.form_factor.clone();
    let mut bus = identity.bus.clone();
    let mut bluez_profile = identity.bluez_profile.clone();
    if !identity.device_id.is_empty()
        && let Some(found) = inner
            .devices
            .values()
            .find(|device| device.keys.iter().any(|key| key == &identity.device_id))
    {
        if form_factor.is_empty() {
            form_factor.clone_from(&found.form_factor);
        }
        if bus.is_empty() {
            bus.clone_from(&found.bus);
        }
        if bluez_profile.is_empty() {
            bluez_profile.clone_from(&found.bluez_profile);
        }
    }
    (form_factor, identity.device_id.clone(), bus, bluez_profile)
}

fn catalog_nodes(inner: &LoopInner) -> Vec<route::CatalogNode> {
    inner
        .nodes
        .values()
        .map(|node| {
            let mut application_name = node.identity.application_name.clone();
            let mut binary = node.identity.binary.clone();
            if let Some(client) = node
                .identity
                .client_id
                .and_then(|id| inner.clients.get(&id))
            {
                if application_name.is_empty() {
                    application_name.clone_from(&client.application_name);
                }
                if binary.is_empty() {
                    binary = route::resolve_binary("", &client.binary);
                }
            }
            let (form_factor, device_id, bus, bluez_profile) = resolved_role(inner, &node.identity);
            route::CatalogNode {
                node_name: node.identity.node_name.clone(),
                description: node.identity.description.clone(),
                media_class: node.identity.media_class.clone(),
                application_name,
                binary,
                client_id: node.identity.client_id,
                pid: node.identity.pid,
                omamix_owned: node.identity.omamix_owned,
                form_factor,
                device_id,
                bus,
                bluez_profile,
            }
        })
        .collect()
}

fn listed_nodes(inner: &LoopInner) -> Vec<route::ListedNode> {
    route::listable_nodes(&catalog_nodes(inner), inner.own.as_ref())
}

fn fail_usage(shared: &LoopShared, message: &str) {
    let mut inner = shared.inner.borrow_mut();
    inner.quit = true;
    if let Some(tx) = inner.ready_tx.take() {
        let _ = tx.send(Boot::Usage(message.to_string()));
    }
}

fn resolved_default_name(inner: &LoopInner) -> Option<String> {
    let snapshot = metadata::DefaultSourceSnapshot {
        audio_source: if inner.source_seen {
            inner.default_source.clone()
        } else {
            None
        },
        configured_audio_source: if inner.configured_seen {
            inner.configured_source.clone()
        } else {
            None
        },
    };
    metadata::resolve_default_source(&snapshot).ok()
}

fn fail_closed(shared: &LoopShared, message: &str) {
    {
        let mut inner = shared.inner.borrow_mut();
        inner.quit = true;
        if let Some(tx) = inner.ready_tx.take() {
            let _ = tx.send(Boot::Failed(message.to_string()));
        }
    }
    if let Some(view) = &shared.view {
        view.note_failure(message);
    }
}

fn ensure_published(shared: &Rc<LoopShared>, filter: &Rc<RefCell<Option<MixFilter>>>) {
    let ready = {
        let inner = shared.inner.borrow();
        inner.list_tx.is_none()
            && inner.source_seen
            && inner.strips_checked
            && !inner.published
            && !inner.quit
    };
    if !ready || filter.borrow().is_some() {
        return;
    }
    let core_ptr = shared.inner.borrow().core;
    let core = unsafe { &*core_ptr.cast::<pw::core::Core>() };
    let tone = shared.inner.borrow().tone;
    let mut filter_props = PropertiesBox::new();
    for (key, value) in contract::filter_properties() {
        filter_props.insert(key, value);
    }
    let mut engine = match MixFilter::create(core, filter_props, tone) {
        Ok(engine) => engine,
        Err(err) => {
            eprintln!("omamix: filter: {err}");
            fail_closed(shared, "mix engine was not created");
            return;
        }
    };
    let master = shared.inner.borrow().scene.master.clone();
    if let Some(view) = &shared.view {
        view.set_audio(engine.shared());
    }
    if let Some(control) = &shared.control {
        control.attach_feed(Arc::new(ServiceFeed {
            audio: engine.shared(),
        }));
    }
    apply_saved_master(&mut engine, &master);
    let _ = engine.events_version();
    let record_reader = engine.take_record_reader();
    let filter_id = engine.node_id();
    *filter.borrow_mut() = Some(engine);
    if let Some(reader) = record_reader {
        shared.recorder.borrow_mut().install(reader);
    }
    if let Some(id) = filter_id {
        shared.inner.borrow_mut().filter_node = Some(id);
    }

    let mut adapter_props = crate::backend::mix_mic_properties();
    adapter_props.insert("factory.name", "support.null-audio-sink");
    match core.create_object::<pw::node::Node>("adapter", &adapter_props) {
        Ok(node) => {
            let mut inner = shared.inner.borrow_mut();
            inner.adapter = Some(node);
            inner.published = true;
        }
        Err(err) => {
            eprintln!("omamix: mix mic: {err}");
            fail_closed(shared, "Mix Mic was not created");
        }
    }
}

fn monitor_stream_wanted(monitor_mix: bool, sink: &str) -> bool {
    monitor_mix && !graph::monitor_sink_is_empty(sink)
}

fn sync_cues(
    shared: &Rc<LoopShared>,
    filter: &Rc<RefCell<Option<MixFilter>>>,
    cues: &Rc<RefCell<CueKeep>>,
) {
    if !shared.inner.borrow().published || filter.borrow().is_none() {
        return;
    }
    let audio = filter.borrow().as_ref().map(|engine| engine.shared());
    let Some(audio) = audio else {
        return;
    };
    let (monitor_mix, sink_setting, default_sink) = {
        let inner = shared.inner.borrow();
        (
            inner.scene.master.monitor_mix,
            inner.scene.master.monitor_sink.clone(),
            inner.default_sink.clone(),
        )
    };
    let core_ptr = shared.inner.borrow().core;
    let monitor_on = monitor_stream_wanted(monitor_mix, &sink_setting);
    {
        let mut keep = cues.borrow_mut();
        let changed = keep.monitor.is_some() != monitor_on;
        if changed {
            let mut inner = shared.inner.borrow_mut();
            drop_cue_links(&mut keep, &mut inner);
        }
        if monitor_on && keep.monitor.is_none() {
            let core = unsafe { &*core_ptr.cast::<pw::core::Core>() };
            keep.monitor = spawn_monitor(core, MONITOR_NODE_NAME, Arc::clone(&audio));
        } else if !monitor_on {
            keep.monitor = None;
        }
    }
    let live = cues.borrow().monitor.is_some();
    audio.monitor_live.store(live, Ordering::Release);
    refresh_listen_split(&audio);
    reconcile_cue_links(shared, cues, &sink_setting, default_sink.as_deref());
}

fn refresh_listen_split(shared: &std::sync::Arc<crate::filter::ProcessShared>) {
    let split =
        shared.monitor_live.load(Ordering::Acquire) && shared.strips.listen_exclude_mask() != 0;
    shared.listen_split.store(split, Ordering::Release);
}

fn drop_cue_links(keep: &mut CueKeep, inner: &mut LoopInner) {
    let keys = std::mem::take(&mut keep.link_keys);
    for key in keys {
        inner.links.remove(&key);
    }
    keep.linked.clear();
    keep.sink_id = None;
    keep.sink_name = None;
}

fn find_playback_sink(inner: &LoopInner, name: &str) -> Option<u32> {
    if graph::cue_node_is_ours(name) {
        return None;
    }
    inner.nodes.iter().find_map(|(id, node)| {
        let class = node.identity.media_class.as_str();
        (route::is_playback_sink_class(class)
            && node.identity.node_name == name
            && !node.identity.omamix_owned)
            .then_some(*id)
    })
}

fn cue_output_ids(shared: &LoopShared, cues: &Rc<RefCell<CueKeep>>) -> Vec<u32> {
    let names = {
        let keep = cues.borrow();
        let mut names = Vec::new();
        if keep.monitor.is_some() {
            names.push(MONITOR_NODE_NAME.to_string());
        }
        names
    };
    let inner = shared.inner.borrow();
    names
        .into_iter()
        .filter_map(|name| {
            inner
                .nodes
                .iter()
                .find_map(|(id, node)| (node.identity.node_name == name).then_some(*id))
        })
        .collect()
}

fn reconcile_cue_links(
    shared: &Rc<LoopShared>,
    cues: &Rc<RefCell<CueKeep>>,
    setting: &str,
    default_sink: Option<&str>,
) {
    let target = {
        let mut keep = cues.borrow_mut();
        keep.lock.target(setting, default_sink)
    };
    let want_name = match target {
        MonitorLink::None => None,
        MonitorLink::Node(name) => Some(name),
    };
    let armed = {
        let inner = shared.inner.borrow();
        monitor_stream_wanted(inner.scene.master.monitor_mix, setting)
    };
    shared.inner.borrow_mut().listen_target = if armed { want_name.clone() } else { None };
    let sink_id = {
        let inner = shared.inner.borrow();
        want_name
            .as_deref()
            .and_then(|name| find_playback_sink(&inner, name))
    };
    let outputs = cue_output_ids(shared, cues);
    {
        let mut keep = cues.borrow_mut();
        let same = keep.sink_id == sink_id && keep.sink_name == want_name;
        if !same {
            let mut inner = shared.inner.borrow_mut();
            drop_cue_links(&mut keep, &mut inner);
            keep.sink_id = sink_id;
            keep.sink_name = want_name;
        }
    }
    let Some(sink_id) = sink_id else {
        return;
    };
    let pending: Vec<u32> = {
        let keep = cues.borrow();
        outputs
            .into_iter()
            .filter(|id| !keep.linked.contains(id))
            .collect()
    };
    if pending.is_empty() {
        return;
    }
    let endpoints = {
        let inner = shared.inner.borrow();
        port_endpoints(&inner)
    };
    let Some((in_fl, in_fr)) = link::stereo_input_ports(&endpoints, sink_id) else {
        return;
    };
    for node in pending {
        let Some((out_fl, out_fr)) = link::stereo_output_ports(&endpoints, node) else {
            continue;
        };
        let mut created = Vec::new();
        let mut ok = true;
        for (output_port, input_port) in [(out_fl, in_fl), (out_fr, in_fr)] {
            match create_link(shared, node, sink_id, output_port, input_port) {
                Ok(key) => created.push(key),
                Err(()) => {
                    ok = false;
                    break;
                }
            }
        }
        if ok {
            let mut keep = cues.borrow_mut();
            keep.link_keys.extend(created);
            keep.linked.insert(node);
        } else {
            let mut inner = shared.inner.borrow_mut();
            for key in created {
                inner.links.remove(&key);
            }
        }
    }
}

fn link_engine(shared: &Rc<LoopShared>) {
    let (filter_node, mix) = {
        let inner = shared.inner.borrow();
        (inner.filter_node, inner.mix_mic_node)
    };
    let (Some(filter_node), Some(mix)) = (filter_node, mix) else {
        return;
    };
    let due = {
        let mut inner = shared.inner.borrow_mut();
        if !inner.engine_link_keys.is_empty() {
            if inner.engine_linked {
                let count = inner
                    .edges
                    .values()
                    .filter(|edge| edge.output_node == filter_node && edge.input_node == mix)
                    .count();
                if count > 0 {
                    inner.engine_saw_edges = true;
                    return;
                }
                if !inner.engine_saw_edges {
                    return;
                }
                eprintln!("omamix: Mix Mic engine link went away; linking it again");
                let keys = std::mem::take(&mut inner.engine_link_keys);
                for key in keys {
                    inner.links.remove(&key);
                }
                inner.engine_linked = false;
                inner.engine_saw_edges = false;
                inner.engine_up = [false, false];
            } else {
                return;
            }
        }
        link::retry_due(inner.engine_tries, &mut inner.engine_wait)
    };
    if !due {
        return;
    }
    let endpoints = {
        let inner = shared.inner.borrow();
        port_endpoints(&inner)
    };
    let Some((out_fl, out_fr)) = link::stereo_output_ports(&endpoints, filter_node) else {
        return;
    };
    let Some((in_fl, in_fr)) = link::stereo_input_ports(&endpoints, mix) else {
        return;
    };
    let mut created = Vec::new();
    for (output_port, input_port) in [(out_fl, in_fl), (out_fr, in_fr)] {
        match create_link(shared, filter_node, mix, output_port, input_port) {
            Ok(key) => created.push(key),
            Err(()) => {
                let mut inner = shared.inner.borrow_mut();
                for key in created {
                    inner.links.remove(&key);
                }
                fail_engine(&mut inner);
                return;
            }
        }
    }
    let mut inner = shared.inner.borrow_mut();
    let mut sides = link::EngineSides {
        up: inner.engine_up,
        proxies: 0,
    };
    link::engine_proxies_created(&mut sides);
    inner.engine_up = sides.up;
    inner.engine_link_keys.extend(created);
    inner.engine_linked = false;
}

fn relink_if_edges_gone(shared: &LoopShared, peer: u32) {
    let mut inner = shared.inner.borrow_mut();
    let filter_node = inner.filter_node;
    let count = inner
        .edges
        .values()
        .filter(|edge| edge.output_node == peer && Some(edge.input_node) == filter_node)
        .count();
    let keys = {
        let Some(tap) = inner.taps.get_mut(&peer) else {
            return;
        };
        if !link::observe_edges(
            &mut tap.linked,
            &mut tap.saw_edges,
            &mut tap.phase,
            &mut tap.tries,
            &mut tap.wait,
            &mut tap.relinks,
            count,
        ) {
            return;
        }
        if tap.tries >= link::RETRY_LIMIT && link::claim_stop_log(&mut tap.stop_logged) {
            eprintln!("omamix: tap for node {peer} stopped retrying");
        } else if tap.tries < link::RETRY_LIMIT {
            eprintln!("omamix: tap link for node {peer} went away; linking it again");
        }
        std::mem::take(&mut tap.link_keys)
    };
    for key in keys {
        inner.links.remove(&key);
    }
}

struct PwRoute<'a> {
    shared: &'a LoopShared,
}

impl desktop_route::RouteIo for PwRoute<'_> {
    fn sink_id(&self) -> Option<u32> {
        self.shared.inner.borrow().desktop_node
    }

    fn ensure_sink(&mut self) {
        ensure_desktop(self.shared);
    }

    fn drop_sink(&mut self) {
        drop_desktop(self.shared);
    }

    fn write_target(
        &mut self,
        subject: u32,
        value: Option<&str>,
        spa_type: &str,
        prior: Option<&str>,
    ) {
        if metadata::allow_stream_target_write(
            subject,
            desktop_route::TARGET_OBJECT_KEY,
            value,
            prior,
        )
        .is_err()
        {
            return;
        }
        let inner = self.shared.inner.borrow();
        let Some(metadata) = inner.metadata.as_ref() else {
            return;
        };
        assign_stream_target(metadata, subject, value, spa_type);
    }
}

fn note_target(shared: &LoopShared, subject: u32, key: &str, spa_type: &str, value: Option<&str>) {
    if key != desktop_route::TARGET_OBJECT_KEY {
        return;
    }
    shared
        .inner
        .borrow_mut()
        .routes
        .note_prior(subject, value, spa_type);
}

fn service_routes(
    shared: &LoopShared,
    io: &mut impl desktop_route::RouteIo,
    now: Instant,
    shutdown: bool,
) {
    let mut routes = std::mem::take(&mut shared.inner.borrow_mut().routes);
    let (streams, edges) = {
        let inner = shared.inner.borrow();
        let mut ids = std::collections::BTreeSet::new();
        for id in routes.subjects() {
            ids.insert(id);
        }
        for id in inner.taps.keys() {
            ids.insert(*id);
        }
        for edge in inner.edges.values() {
            if Some(edge.input_node) == inner.desktop_node {
                ids.insert(edge.output_node);
            }
        }
        let desktop = inner.desktop_node;
        let streams = ids
            .into_iter()
            .filter(|id| *id != 0)
            .map(|node| {
                let strip = strip_for_peer(&inner, node);
                desktop_route::StreamIn {
                    node,
                    strip_id: strip.as_ref().map(|item| item.id.0),
                    flag: strip
                        .as_ref()
                        .map(|item| item.route_to_omamix)
                        .unwrap_or(false),
                    live_tap: inner.taps.contains_key(&node),
                    loop_refused: inner.refused.contains_key(&node),
                }
            })
            .collect::<Vec<_>>();
        let edges = inner
            .edges
            .values()
            .filter_map(|edge| {
                if Some(edge.input_node) == desktop {
                    Some(edge.output_node)
                } else {
                    None
                }
            })
            .collect::<Vec<_>>();
        (streams, edges)
    };
    routes.drive(
        io,
        &desktop_route::DriveIn {
            now,
            streams: &streams,
            edges_from: &edges,
            shutdown,
        },
    );
    let status = routes.statuses();
    let mut inner = shared.inner.borrow_mut();
    inner.routes = routes;
    inner.route_status = status;
}

fn ensure_desktop(shared: &LoopShared) {
    let core_ptr = {
        let inner = shared.inner.borrow();
        if inner.desktop.is_some() || inner.quit {
            return;
        }
        inner.core
    };
    if core_ptr.is_null() {
        return;
    }
    let core = unsafe { &*core_ptr.cast::<pw::core::Core>() };
    let mut props = PropertiesBox::new();
    for (key, value) in contract::desktop_sink_properties() {
        props.insert(key, value);
    }
    props.insert("factory.name", "support.null-audio-sink");
    if let Ok(node) = core.create_object::<pw::node::Node>("adapter", &props) {
        shared.inner.borrow_mut().desktop = Some(node);
    }
}

fn drop_desktop(shared: &LoopShared) {
    let mut inner = shared.inner.borrow_mut();
    inner.desktop = None;
    inner.desktop_node = None;
}

fn sync_mix_minus(shared: &Rc<LoopShared>, filter: &Rc<RefCell<Option<MixFilter>>>) {
    let want = {
        let inner = shared.inner.borrow();
        inner.scene.master.publish_mix_minus && inner.published && !inner.quit
    };
    {
        let mut borrowed = filter.borrow_mut();
        if let Some(engine) = borrowed.as_mut() {
            engine.set_publish_mix_minus(want);
        }
    }
    if want {
        ensure_mix_minus(shared);
        link_mix_minus(shared);
    } else {
        drop_mix_minus(shared);
    }
}

fn ensure_mix_minus(shared: &LoopShared) {
    let core_ptr = {
        let inner = shared.inner.borrow();
        if inner.mix_minus.is_some() || inner.quit {
            return;
        }
        inner.core
    };
    if core_ptr.is_null() {
        return;
    }
    let core = unsafe { &*core_ptr.cast::<pw::core::Core>() };
    let mut props = PropertiesBox::new();
    for (key, value) in contract::mix_minus_properties() {
        props.insert(key, value);
    }
    props.insert("factory.name", "support.null-audio-sink");
    if let Ok(node) = core.create_object::<pw::node::Node>("adapter", &props) {
        shared.inner.borrow_mut().mix_minus = Some(node);
    }
}

fn drop_mix_minus(shared: &LoopShared) {
    let mut inner = shared.inner.borrow_mut();
    let keys = std::mem::take(&mut inner.minus_link_keys);
    for key in keys {
        inner.links.remove(&key);
    }
    inner.mix_minus = None;
    inner.mix_minus_node = None;
    inner.minus_saw_edges = false;
}

fn link_mix_minus(shared: &Rc<LoopShared>) {
    let (filter_node, minus) = {
        let inner = shared.inner.borrow();
        (inner.filter_node, inner.mix_minus_node)
    };
    let (Some(filter_node), Some(minus)) = (filter_node, minus) else {
        return;
    };
    {
        let mut inner = shared.inner.borrow_mut();
        if !inner.minus_link_keys.is_empty() {
            let count = inner
                .edges
                .values()
                .filter(|edge| edge.output_node == filter_node && edge.input_node == minus)
                .count();
            if count > 0 {
                inner.minus_saw_edges = true;
                return;
            }
            if !inner.minus_saw_edges {
                return;
            }
            let keys = std::mem::take(&mut inner.minus_link_keys);
            for key in keys {
                inner.links.remove(&key);
            }
            inner.minus_saw_edges = false;
        }
    }
    let (out_fl, out_fr, in_fl, in_fr) = {
        let inner = shared.inner.borrow();
        let Some((out_fl, out_fr)) =
            named_output_ports(&inner, filter_node, "minus_FL", "minus_FR")
        else {
            return;
        };
        let endpoints = port_endpoints(&inner);
        let Some((in_fl, in_fr)) = link::stereo_input_ports(&endpoints, minus) else {
            return;
        };
        (out_fl, out_fr, in_fl, in_fr)
    };
    let mut created = Vec::new();
    for (output_port, input_port) in [(out_fl, in_fl), (out_fr, in_fr)] {
        match create_link(shared, filter_node, minus, output_port, input_port) {
            Ok(key) => created.push(key),
            Err(()) => {
                let mut inner = shared.inner.borrow_mut();
                for key in created {
                    inner.links.remove(&key);
                }
                return;
            }
        }
    }
    let mut inner = shared.inner.borrow_mut();
    inner.minus_link_keys.extend(created);
    inner.minus_saw_edges = false;
}

fn named_output_ports(inner: &LoopInner, node: u32, left: &str, right: &str) -> Option<(u32, u32)> {
    let find = |name: &str| {
        inner.ports.values().find_map(|port| {
            if port.node_id == node && port.name == name && port.direction == "out" {
                port.port_id
            } else {
                None
            }
        })
    };
    Some((find(left)?, find(right)?))
}

fn advance_leave(shared: &LoopShared) -> bool {
    let phase = shared.inner.borrow().leave;
    match phase {
        Some(Leave::Restore { since }) => {
            service_routes(shared, &mut PwRoute { shared }, Instant::now(), true);
            let (busy, edges, elapsed) = {
                let inner = shared.inner.borrow();
                let edges = inner.edges.values().any(|edge| {
                    Some(edge.input_node) == inner.desktop_node && edge.output_node != 0
                });
                (inner.routes.busy(), edges, since.elapsed())
            };
            if (busy || edges) && elapsed < desktop_route::CONFIRM_WAIT {
                return false;
            }
            drop_mix_minus(shared);
            drop_desktop(shared);
            match issue_sync(shared) {
                Some(seq) => {
                    shared.inner.borrow_mut().leave = Some(Leave::Sync {
                        seq,
                        since: Instant::now(),
                    });
                    false
                }
                None => {
                    shared.inner.borrow_mut().quit = true;
                    true
                }
            }
        }
        Some(Leave::Sync { since, .. }) => {
            if since.elapsed() >= desktop_route::CONFIRM_WAIT {
                shared.inner.borrow_mut().quit = true;
                true
            } else {
                shared.inner.borrow().quit
            }
        }
        None => false,
    }
}

#[repr(C)]
struct TargetSlot {
    _version: u32,
    _listen: usize,
    assign: Option<
        unsafe extern "C" fn(
            *mut std::ffi::c_void,
            u32,
            *const std::os::raw::c_char,
            *const std::os::raw::c_char,
            *const std::os::raw::c_char,
        ) -> i32,
    >,
    _clear: usize,
}

#[repr(C)]
struct SpaIface {
    _kind: *const std::os::raw::c_char,
    _version: u32,
    funcs: *const TargetSlot,
    data: *mut std::ffi::c_void,
}

fn assign_stream_target(
    metadata: &pw::metadata::Metadata,
    subject: u32,
    value: Option<&str>,
    spa_type: &str,
) {
    if std::mem::size_of::<pw::proxy::Proxy>() != std::mem::size_of::<*mut u8>()
        || std::mem::align_of::<pw::proxy::Proxy>() != std::mem::align_of::<*mut u8>()
        || std::mem::size_of::<pw::metadata::Metadata>() != std::mem::size_of::<pw::proxy::Proxy>()
    {
        return;
    }
    let proxy = pw::proxy::ProxyT::upcast_ref(metadata);
    let raw = unsafe {
        std::ptr::read((proxy as *const pw::proxy::Proxy).cast::<*mut pw::sys::pw_proxy>())
    };
    unsafe { call_target_slot(raw, subject, value, spa_type) };
}

unsafe fn call_target_slot(
    proxy: *mut pw::sys::pw_proxy,
    subject: u32,
    value: Option<&str>,
    spa_type: &str,
) {
    if proxy.is_null() {
        return;
    }
    let iface = proxy.cast::<SpaIface>();
    let funcs = unsafe { (*iface).funcs };
    if funcs.is_null() {
        return;
    }
    let Some(assign) = (unsafe { (*funcs).assign }) else {
        return;
    };
    let Some(key) = std::ffi::CString::new(desktop_route::TARGET_OBJECT_KEY).ok() else {
        return;
    };
    let ty = if value.is_none() || spa_type.is_empty() {
        None
    } else {
        std::ffi::CString::new(spa_type).ok()
    };
    let val = value.and_then(|text| std::ffi::CString::new(text).ok());
    if value.is_some() && val.is_none() {
        return;
    }
    let ty_ptr = ty
        .as_ref()
        .map(|text| text.as_ptr())
        .unwrap_or(std::ptr::null());
    let val_ptr = val
        .as_ref()
        .map(|text| text.as_ptr())
        .unwrap_or(std::ptr::null());
    unsafe { assign((*iface).data, subject, key.as_ptr(), ty_ptr, val_ptr) };
}

#[cfg(test)]
mod owned_id_tests {
    use super::*;

    fn node(name: &str, client: Option<u32>, owned: bool, bound: bool) -> NodeRec {
        NodeRec {
            identity: NodeIdentity {
                node_name: name.to_string(),
                client_id: client,
                omamix_owned: owned,
                ..NodeIdentity::default()
            },
            bound,
            level: None,
            logged_muted: None,
            props_polls: 0,
        }
    }

    #[test]
    fn foreign_name_does_not_replace_our_filter_id() {
        let mut nodes = HashMap::new();
        nodes.insert(9, node(contract::FILTER_NODE_NAME, Some(77), false, true));
        nodes.insert(4, node(contract::FILTER_NODE_NAME, Some(3), true, true));
        assert_eq!(
            select_owned_id(&nodes, Some(4), 3, contract::FILTER_NODE_NAME),
            Some(4)
        );
        let mut foreign_recorded = HashMap::new();
        foreign_recorded.insert(9, node(MIX_MIC_NODE_NAME, Some(77), true, true));
        assert_eq!(
            select_owned_id(&foreign_recorded, Some(9), 3, MIX_MIC_NODE_NAME),
            None
        );
    }

    #[test]
    fn unbound_filter_id_waits_for_client_and_owned() {
        let mut nodes = HashMap::new();
        nodes.insert(4, node(contract::FILTER_NODE_NAME, None, false, false));
        assert_eq!(
            select_owned_id(&nodes, Some(4), 3, contract::FILTER_NODE_NAME),
            Some(4)
        );
        nodes.get_mut(&4).unwrap().bound = true;
        assert_eq!(
            select_owned_id(&nodes, Some(4), 3, contract::FILTER_NODE_NAME),
            None
        );
    }
}

#[cfg(test)]
mod lookahead_token_tests {
    use super::{StdinCmd, bypass_limiter_block, clamp_lookahead_token, parse_stdin_line};
    use omamix_core::effect::{EffectKind, MasterChain};

    #[test]
    fn stdin_lookahead_rejects_non_finite_and_clamps_the_range() {
        assert_eq!(clamp_lookahead_token("5"), Some(5.0));
        assert_eq!(clamp_lookahead_token("0"), Some(0.0));
        assert_eq!(clamp_lookahead_token("20"), Some(20.0));
        assert_eq!(clamp_lookahead_token("-0.5"), Some(0.0));
        assert_eq!(clamp_lookahead_token("20.1"), Some(20.0));
        assert_eq!(clamp_lookahead_token("100"), Some(20.0));
        assert_eq!(clamp_lookahead_token("NaN"), None);
        assert_eq!(clamp_lookahead_token("nan"), None);
        assert_eq!(clamp_lookahead_token("inf"), None);
        assert_eq!(clamp_lookahead_token("Inf"), None);
        assert_eq!(clamp_lookahead_token("+inf"), None);
        assert_eq!(clamp_lookahead_token("-inf"), None);
        assert_eq!(clamp_lookahead_token("infinity"), None);
        assert_eq!(clamp_lookahead_token(""), None);
        assert_eq!(clamp_lookahead_token("nope"), None);
    }

    #[test]
    fn stdin_bypass_targets_the_limiter_block() {
        assert!(matches!(
            parse_stdin_line("bypass limiter"),
            Some(StdinCmd::BypassLimiter(true))
        ));
        assert!(matches!(
            parse_stdin_line("bypass limiter on"),
            Some(StdinCmd::BypassLimiter(true))
        ));
        assert!(matches!(
            parse_stdin_line("bypass limiter off"),
            Some(StdinCmd::BypassLimiter(false))
        ));
        assert!(parse_stdin_line("bypass").is_none());
        assert!(parse_stdin_line("bypass sink").is_none());
        assert!(parse_stdin_line("bypass limiter later").is_none());
        assert!(matches!(
            parse_stdin_line("lookahead 5"),
            Some(StdinCmd::Lookahead(ms)) if (ms - 5.0).abs() < 1.0e-6
        ));
        let mut chain = MasterChain::standard();
        assert!(bypass_limiter_block(&mut chain, true));
        assert!(
            chain
                .blocks()
                .iter()
                .any(|block| { block.kind() == EffectKind::Limiter && block.bypassed() })
        );
        assert!(
            chain
                .blocks()
                .iter()
                .any(|block| { block.kind() == EffectKind::Compressor && !block.bypassed() })
        );
        assert_eq!(chain.latency_samples(48_000, 256), 0);
        assert!(bypass_limiter_block(&mut chain, false));
        assert!(chain.blocks().iter().all(|block| !block.bypassed()));
        assert_eq!(chain.latency_samples(48_000, 256), 240);
    }
}

#[cfg(test)]
mod source_prop_tests {
    use super::*;

    fn props_pod(
        mute: Option<bool>,
        volumes: Option<&[f32]>,
        soft_mute: Option<bool>,
        soft_volumes: Option<&[f32]>,
    ) -> Vec<u8> {
        use pw::spa::pod::serialize::PodSerializer;
        use pw::spa::pod::{Object, Property, PropertyFlags, Value, ValueArray};

        let mut properties = Vec::new();
        if let Some(mute) = mute {
            properties.push(Property {
                key: pw::spa::sys::SPA_PROP_mute,
                flags: PropertyFlags::empty(),
                value: Value::Bool(mute),
            });
        }
        if let Some(volumes) = volumes {
            properties.push(Property {
                key: pw::spa::sys::SPA_PROP_channelVolumes,
                flags: PropertyFlags::empty(),
                value: Value::ValueArray(ValueArray::Float(volumes.to_vec())),
            });
        }
        if let Some(mute) = soft_mute {
            properties.push(Property {
                key: pw::spa::sys::SPA_PROP_softMute,
                flags: PropertyFlags::empty(),
                value: Value::Bool(mute),
            });
        }
        if let Some(volumes) = soft_volumes {
            properties.push(Property {
                key: pw::spa::sys::SPA_PROP_softVolumes,
                flags: PropertyFlags::empty(),
                value: Value::ValueArray(ValueArray::Float(volumes.to_vec())),
            });
        }
        let object = Value::Object(Object {
            type_: pw::spa::sys::SPA_TYPE_OBJECT_Props,
            id: pw::spa::sys::SPA_PARAM_Props,
            properties,
        });
        PodSerializer::serialize(std::io::Cursor::new(Vec::new()), &object)
            .expect("props pod")
            .0
            .into_inner()
    }

    fn level_from(bytes: &[u8]) -> SourceLevel {
        let patch = parse_props_patch(bytes).expect("props");
        let mut level = SourceLevel::default();
        level.apply(&patch);
        level
    }

    fn pod_bytes(bytes: &[u8]) -> Vec<u8> {
        let pod = pw::spa::pod::Pod::from_bytes(bytes).expect("pod view");
        pod.as_bytes().to_vec()
    }

    #[test]
    fn props_pod_reads_any_channel_count_without_writing() {
        let unity = pod_bytes(&props_pod(
            Some(false),
            Some(&[1.0, 1.0]),
            Some(false),
            Some(&[1.0, 1.0]),
        ));
        assert!(!level_from(&unity).is_muted());
        let zeros = props_pod(
            Some(false),
            Some(&[0.0, 0.0]),
            Some(false),
            Some(&[1.0, 1.0]),
        );
        assert!(level_from(&zeros).is_muted());
        let mono = props_pod(Some(false), Some(&[0.0]), None, None);
        assert!(level_from(&mono).is_muted());
        let wide = props_pod(Some(false), Some(&[0.0, 0.0, 0.4, 0.0]), None, None);
        assert!(!level_from(&wide).is_muted());
        let flagged = props_pod(Some(true), Some(&[1.0, 1.0, 1.0]), Some(false), None);
        assert!(level_from(&flagged).is_muted());
        let empty = props_pod(Some(false), Some(&[]), Some(false), Some(&[0.0, 0.0]));
        assert!(!level_from(&empty).is_muted());
        let soft_only = props_pod(None, None, Some(false), Some(&[0.0, 0.0, 0.0]));
        assert!(level_from(&soft_only).is_muted());
        let soft_flag = props_pod(Some(false), Some(&[1.0]), Some(true), Some(&[1.0]));
        assert!(level_from(&soft_flag).is_muted());
        mix_mic_as_default_source_stays_published_and_is_not_a_strip();
    }

    fn capture(name: &str, owned: bool) -> NodeRec {
        NodeRec {
            identity: NodeIdentity {
                node_name: name.to_string(),
                media_class: "Audio/Source/Virtual".into(),
                omamix_owned: owned,
                ..NodeIdentity::default()
            },
            bound: true,
            level: None,
            logged_muted: None,
            props_polls: 0,
        }
    }

    fn harness(scene: Scene) -> (LoopShared, std::sync::mpsc::Receiver<Boot>) {
        let (tx, rx) = std::sync::mpsc::channel();
        let shared = LoopShared {
            pending: Mutex::new(Vec::new()),
            view: None,
            control: None,
            recorder: RefCell::new(crate::recorder::Recorder::pending()),
            inner: RefCell::new(LoopInner {
                instance: "test".into(),
                scene,
                tone: false,
                fallback_missing_devices: false,
                queue: CommandQueue::new(),
                ready_tx: Some(tx),
                ready_sent: false,
                own: Some(OwnClient {
                    client_id: 3,
                    pid: 1,
                }),
                mix_mic_node: Some(9),
                filter_node: Some(8),
                source_seen: false,
                sink_seen: false,
                default_source: None,
                default_sink: None,
                listen_target: None,
                configured_source: None,
                configured_seen: false,
                settle_round: 3,
                settle_pending: None,
                saw_settle_done: false,
                strips_checked: false,
                started: Instant::now(),
                list_tx: None,
                published: true,
                engine_linked: false,
                engine_saw_edges: false,
                engine_link_keys: Vec::new(),
                engine_up: [false, false],
                engine_tries: 0,
                engine_wait: 0,
                retired_slots: Vec::new(),
                quit: false,
                nodes: HashMap::new(),
                ports: HashMap::new(),
                edges: HashMap::new(),
                link_ports: HashMap::new(),
                taps: HashMap::new(),
                refused: HashMap::new(),
                unlinked_clients: HashSet::new(),
                clients: HashMap::new(),
                bind_queue: Vec::new(),
                bindings: Vec::new(),
                links: HashMap::new(),
                next_link_key: 1,
                adapter: None,
                desktop: None,
                desktop_node: None,
                mix_minus: None,
                mix_minus_node: None,
                minus_link_keys: Vec::new(),
                minus_saw_edges: false,
                metadata: None,
                metadata_listener: None,
                routes: desktop_route::DesktopRoutes::new(),
                route_status: Vec::new(),
                devices: HashMap::new(),
                leave: None,
                core: std::ptr::null_mut(),
                registry: std::ptr::null_mut(),
                stats_logged: None,
            }),
        };
        (shared, rx)
    }

    fn source_value(name: &str) -> String {
        format!("{{\"name\":\"{name}\"}}")
    }

    fn mix_mic_as_default_source_stays_published_and_is_not_a_strip() {
        let mut scene = Scene::empty("headless");
        scene
            .strips
            .push(Strip::new(1, "default", SourceKind::DefaultSource));
        scene.strips.push(Strip::new(
            2,
            "other",
            SourceKind::CaptureDevice {
                node_name: "other-source".into(),
            },
        ));
        let (shared, rx) = harness(scene);
        {
            let mut inner = shared.inner.borrow_mut();
            inner.nodes.insert(4, capture("other-source", false));
            inner.nodes.insert(9, capture(MIX_MIC_NODE_NAME, true));
            inner
                .nodes
                .insert(8, capture(contract::FILTER_NODE_NAME, true));
        }

        note_metadata(
            &shared,
            metadata::AUDIO_SOURCE_KEY,
            Some(&source_value(MIX_MIC_NODE_NAME)),
        );
        {
            let inner = shared.inner.borrow();
            assert!(inner.source_seen);
            assert_eq!(inner.default_source.as_deref(), Some(MIX_MIC_NODE_NAME));
            assert!(!inner.quit);
            assert!(inner.published);
            assert!(inner.adapter.is_none());
            assert!(inner.ready_tx.is_some());
        }
        assert!(rx.try_recv().is_err());

        let resolved = resolve_requested_devices(&mut shared.inner.borrow_mut());
        assert!(resolved.is_ok());
        {
            let inner = shared.inner.borrow();
            assert!(!inner.quit);
            assert!(matches!(
                inner.scene.strips[0].source,
                SourceKind::DefaultSource
            ));
            let peers = wanted_peers(&inner);
            assert!(peers.contains(&4));
            assert!(!peers.contains(&9));
            assert!(!peers.contains(&8));
        }

        note_metadata(
            &shared,
            metadata::AUDIO_SOURCE_KEY,
            Some(&source_value("other-source")),
        );
        {
            let inner = shared.inner.borrow();
            assert_eq!(inner.default_source.as_deref(), Some("other-source"));
            assert!(!inner.quit);
            assert!(inner.published);
            let peers = wanted_peers(&inner);
            assert!(peers.contains(&4));
            assert!(!peers.contains(&9));
        }
        assert!(rx.try_recv().is_err());

        note_metadata(
            &shared,
            metadata::AUDIO_SOURCE_KEY,
            Some(&source_value(MIX_MIC_NODE_NAME)),
        );
        {
            let inner = shared.inner.borrow();
            assert_eq!(inner.default_source.as_deref(), Some(MIX_MIC_NODE_NAME));
            assert!(!inner.quit);
            assert!(inner.published);
            assert!(inner.ready_tx.is_some());
            let peers = wanted_peers(&inner);
            assert!(peers.contains(&4));
            assert!(!peers.contains(&9));
        }
        assert!(rx.try_recv().is_err());

        note_metadata(
            &shared,
            metadata::AUDIO_SOURCE_KEY,
            Some(&source_value(MIX_MIC_NODE_NAME)),
        );
        {
            let inner = shared.inner.borrow();
            assert!(!inner.quit);
            assert!(inner.published);
        }
        assert!(rx.try_recv().is_err());

        let mut explicit = Scene::empty("headless");
        explicit.strips.push(Strip::new(
            3,
            "mix",
            SourceKind::CaptureDevice {
                node_name: MIX_MIC_NODE_NAME.into(),
            },
        ));
        let (explicit_shared, _) = harness(explicit);
        {
            let mut inner = explicit_shared.inner.borrow_mut();
            inner.nodes.insert(9, capture(MIX_MIC_NODE_NAME, true));
            inner.source_seen = true;
            inner.default_source = Some("other-source".into());
        }
        let refused = resolve_requested_devices(&mut explicit_shared.inner.borrow_mut());
        assert!(refused.is_err());
        assert!(!explicit_shared.inner.borrow().quit);
    }

    struct FakeRoute {
        sink: Option<u32>,
        writes: Vec<(u32, Option<String>, String)>,
    }

    impl desktop_route::RouteIo for FakeRoute {
        fn sink_id(&self) -> Option<u32> {
            self.sink
        }

        fn ensure_sink(&mut self) {}

        fn drop_sink(&mut self) {}

        fn write_target(
            &mut self,
            subject: u32,
            value: Option<&str>,
            spa_type: &str,
            _prior: Option<&str>,
        ) {
            self.writes
                .push((subject, value.map(str::to_string), spa_type.to_string()));
        }
    }

    fn app_node(name: &str, app: &str, binary: &str) -> NodeRec {
        NodeRec {
            identity: NodeIdentity {
                node_name: name.to_string(),
                media_class: "Stream/Output/Audio".into(),
                application_name: app.to_string(),
                binary: binary.to_string(),
                client_id: Some(11),
                ..NodeIdentity::default()
            },
            bound: true,
            level: None,
            logged_muted: None,
            props_polls: 0,
        }
    }

    fn linked_tap() -> Tap {
        Tap {
            phase: LinkPhase::Linked,
            slot: Some(0),
            linked: true,
            saw_edges: true,
            link_keys: Vec::new(),
            tries: 0,
            wait: 0,
            revivals: 0,
            relinks: 0,
            stop_logged: false,
        }
    }

    #[test]
    fn replace_scene_routes_one_write_and_one_restore() {
        let mut scene = Scene::empty("t");
        scene.strips.push(Strip::new(
            1,
            "browser",
            SourceKind::Application(route::RouteKey::new("browser", "browser")),
        ));
        let (shared, _) = harness(scene);
        {
            let mut inner = shared.inner.borrow_mut();
            inner
                .nodes
                .insert(21, app_node("out", "browser", "browser"));
            inner.taps.insert(21, linked_tap());
        }
        note_target(
            &shared,
            21,
            desktop_route::TARGET_OBJECT_KEY,
            "Spa:Id",
            Some("-1"),
        );
        let mut flagged = shared.inner.borrow().scene.clone();
        flagged.strips[0].route_to_omamix = true;
        let filter = RefCell::new(None);
        let monitor = AtomicBool::new(false);
        shared
            .inner
            .borrow()
            .queue
            .sender()
            .submit(EngineCommand::ReplaceScene(Box::new(flagged)));
        assert!(!drain_commands(&shared, &filter, &monitor));
        let mut io = FakeRoute {
            sink: Some(40),
            writes: Vec::new(),
        };
        let now = Instant::now();
        service_routes(&shared, &mut io, now, false);
        assert_eq!(io.writes.len(), 1);
        assert_eq!(io.writes[0].0, 21);
        assert_eq!(
            io.writes[0].1.as_deref(),
            Some(desktop_route::DESKTOP_NODE_NAME)
        );
        assert_eq!(io.writes[0].2, desktop_route::SPA_STRING);
        service_routes(&shared, &mut io, now, false);
        assert_eq!(io.writes.len(), 1);
        let mut clear = shared.inner.borrow().scene.clone();
        clear.strips[0].route_to_omamix = false;
        shared
            .inner
            .borrow()
            .queue
            .sender()
            .submit(EngineCommand::ReplaceScene(Box::new(clear)));
        assert!(!drain_commands(&shared, &filter, &monitor));
        service_routes(&shared, &mut io, now, false);
        assert_eq!(io.writes.len(), 2);
        assert_eq!(io.writes[1].1.as_deref(), Some("-1"));
        assert_eq!(io.writes[1].2, "Spa:Id");
    }

    #[test]
    fn loop_guard_refusal_restores_and_reports_release() {
        let mut scene = Scene::empty("t");
        let mut strip = Strip::new(
            1,
            "browser",
            SourceKind::Application(route::RouteKey::new("browser", "browser")),
        );
        strip.route_to_omamix = true;
        scene.strips.push(strip);
        let (shared, _) = harness(scene);
        {
            let mut inner = shared.inner.borrow_mut();
            inner
                .nodes
                .insert(21, app_node("out", "browser", "browser"));
            inner.taps.insert(21, linked_tap());
        }
        let mut io = FakeRoute {
            sink: Some(40),
            writes: Vec::new(),
        };
        let now = Instant::now();
        service_routes(&shared, &mut io, now, false);
        assert_eq!(io.writes.len(), 1);
        {
            let mut inner = shared.inner.borrow_mut();
            inner.taps.remove(&21);
            inner.refused.insert(21, true);
        }
        service_routes(&shared, &mut io, now, false);
        assert_eq!(io.writes.len(), 2);
        assert!(io.writes[1].1.is_none());
        assert_eq!(
            shared.inner.borrow().route_status,
            vec![(1, RouteState::ReleasedLoopGuard)]
        );
    }

    #[test]
    fn wanted_peers_does_not_tap_the_desktop_node() {
        let mut scene = Scene::empty("t");
        scene.strips.push(Strip::new(
            1,
            "browser",
            SourceKind::Application(route::RouteKey::new("browser", "browser")),
        ));
        let (shared, _) = harness(scene);
        {
            let mut inner = shared.inner.borrow_mut();
            inner
                .nodes
                .insert(21, app_node("browser-out", "browser", "browser"));
            inner.nodes.insert(
                22,
                app_node(desktop_route::DESKTOP_NODE_NAME, "browser", "browser"),
            );
        }
        let peers = wanted_peers(&shared.inner.borrow());
        assert!(peers.contains(&21));
        assert!(!peers.contains(&22));
    }

    #[test]
    fn wanted_peers_does_not_tap_mix_minus() {
        let mut scene = Scene::empty("t");
        scene.strips.push(Strip::new(
            1,
            "browser",
            SourceKind::Application(route::RouteKey::new("browser", "browser")),
        ));
        let (shared, _) = harness(scene);
        {
            let mut inner = shared.inner.borrow_mut();
            inner
                .nodes
                .insert(21, app_node("browser-out", "browser", "browser"));
            inner
                .nodes
                .insert(23, app_node(MIX_MINUS_NODE_NAME, "browser", "browser"));
        }
        let peers = wanted_peers(&shared.inner.borrow());
        assert!(peers.contains(&21));
        assert!(!peers.contains(&23));
    }

    #[test]
    fn stream_target_slot_matches_the_binding() {
        assert_eq!(
            std::mem::size_of::<TargetSlot>(),
            std::mem::size_of::<pw::sys::pw_metadata_methods>()
        );
    }

    fn sine_block_peak(shared: &crate::filter::ProcessShared) -> f32 {
        let rate = 48_000u32;
        let frames = 480usize;
        let amp = omamix_core::db_to_linear(-20.0);
        let mut phase = 0.0f32;
        let step = 1_000.0 / rate as f32;
        let mut last = 0.0f32;
        for _ in 0..12 {
            let mut left = vec![0.0f32; frames];
            let mut right = vec![0.0f32; frames];
            for (sample_l, sample_r) in left.iter_mut().zip(right.iter_mut()) {
                let value = (phase * std::f32::consts::TAU).sin() * amp;
                *sample_l = value;
                *sample_r = value;
                phase += step;
                if phase >= 1.0 {
                    phase -= 1.0;
                }
            }
            let mut out_l = vec![0.0f32; frames];
            let mut out_r = vec![0.0f32; frames];
            let input = omamix_core::params::StripBlockInput {
                left: &left,
                right: &right,
            };
            crate::filter::mix_resolved_strips(
                shared,
                &[Some(input)],
                &mut out_l,
                &mut out_r,
                frames as u32,
                rate,
                1,
            );
            last = out_l
                .iter()
                .chain(out_r.iter())
                .fold(0.0f32, |peak, sample| peak.max(sample.abs()));
        }
        omamix_core::linear_to_db(last)
    }

    #[test]
    fn replace_scene_fader_change_scales_mix_output() {
        let mut scene = Scene::empty("mix");
        scene.strips.push(Strip::new(
            1,
            "mic",
            SourceKind::CaptureDevice {
                node_name: "mic-node".into(),
            },
        ));
        let (shared, _) = harness(scene);
        {
            let mut inner = shared.inner.borrow_mut();
            inner.nodes.insert(4, capture("mic-node", false));
            inner.taps.insert(4, linked_tap());
        }
        let filter = RefCell::new(Some(MixFilter::without_filter()));
        let monitor = AtomicBool::new(false);
        let mut quiet = shared.inner.borrow().scene.clone();
        quiet.strips[0].fader_db = -12.0;
        shared
            .inner
            .borrow()
            .queue
            .sender()
            .submit(EngineCommand::ReplaceScene(Box::new(quiet)));
        assert!(!drain_commands(&shared, &filter, &monitor));
        let audio = filter.borrow().as_ref().unwrap().shared();
        let quiet_peak = sine_block_peak(&audio);
        assert!((quiet_peak - -32.0).abs() < 0.2, "quiet peak {quiet_peak}");
        let mut unity = shared.inner.borrow().scene.clone();
        unity.strips[0].fader_db = 0.0;
        shared
            .inner
            .borrow()
            .queue
            .sender()
            .submit(EngineCommand::ReplaceScene(Box::new(unity)));
        assert!(!drain_commands(&shared, &filter, &monitor));
        let unity_peak = sine_block_peak(&audio);
        assert!((unity_peak - -20.0).abs() < 0.2, "unity peak {unity_peak}");
    }

    #[test]
    fn mix_mic_listeners_counts_only_outside_consumers() {
        let (shared, _) = harness(Scene::empty("mix"));
        assert_eq!(mix_mic_listeners(&shared.inner.borrow()), 0);
        {
            let mut inner = shared.inner.borrow_mut();
            inner.mix_mic_node = None;
            inner.edges.insert(
                1,
                LinkEdge {
                    output_node: 9,
                    input_node: 40,
                },
            );
        }
        assert_eq!(mix_mic_listeners(&shared.inner.borrow()), 0);
        {
            let mut inner = shared.inner.borrow_mut();
            inner.mix_mic_node = Some(9);
            inner.edges.clear();
            inner.nodes.insert(30, capture("owned-out", true));
            inner.edges.insert(
                1,
                LinkEdge {
                    output_node: 9,
                    input_node: 30,
                },
            );
            inner.edges.insert(
                2,
                LinkEdge {
                    output_node: 9,
                    input_node: 30,
                },
            );
            inner
                .nodes
                .insert(31, capture(desktop_route::DESKTOP_NODE_NAME, false));
            inner.edges.insert(
                3,
                LinkEdge {
                    output_node: 9,
                    input_node: 31,
                },
            );
            inner.edges.insert(
                4,
                LinkEdge {
                    output_node: 9,
                    input_node: 31,
                },
            );
        }
        assert_eq!(mix_mic_listeners(&shared.inner.borrow()), 0);
        {
            let mut inner = shared.inner.borrow_mut();
            inner.nodes.insert(40, capture("foreign-a", false));
            inner.edges.insert(
                5,
                LinkEdge {
                    output_node: 9,
                    input_node: 40,
                },
            );
            inner.edges.insert(
                6,
                LinkEdge {
                    output_node: 9,
                    input_node: 40,
                },
            );
        }
        assert_eq!(mix_mic_listeners(&shared.inner.borrow()), 1);
        {
            let mut inner = shared.inner.borrow_mut();
            inner.nodes.insert(41, capture("foreign-b", false));
            inner.edges.insert(
                7,
                LinkEdge {
                    output_node: 9,
                    input_node: 41,
                },
            );
        }
        assert_eq!(mix_mic_listeners(&shared.inner.borrow()), 2);
    }

    #[test]
    fn device_registry_fills_only_missing_role() {
        let (shared, _) = harness(Scene::empty("mix"));
        {
            let mut inner = shared.inner.borrow_mut();
            inner.devices.insert(
                7,
                DeviceRec {
                    keys: vec!["7".into()],
                    form_factor: "headset".into(),
                    bus: "usb".into(),
                    bluez_profile: "headset-head-unit".into(),
                },
            );
            let mut bare = capture("combo-source", false);
            bare.identity.device_id = "7".into();
            inner.nodes.insert(4, bare);
            let mut named = capture("named-source", false);
            named.identity.device_id = "7".into();
            named.identity.form_factor = "microphone".into();
            inner.nodes.insert(6, named);
            inner.nodes.insert(8, capture("plain-source", false));
            let mut speaker = capture("speaker-sink", false);
            speaker.identity.media_class = "Audio/Sink".into();
            speaker.identity.form_factor = "speaker".into();
            speaker.identity.device_id = "out-1".into();
            inner.nodes.insert(5, speaker);
        }
        let nodes = catalog_nodes(&shared.inner.borrow());
        let combo = nodes
            .iter()
            .find(|node| node.node_name == "combo-source")
            .unwrap();
        assert_eq!(combo.form_factor, "headset");
        assert_eq!(combo.bus, "usb");
        assert_eq!(combo.bluez_profile, "headset-head-unit");
        assert_eq!(combo.device_id, "7");
        let named = nodes
            .iter()
            .find(|node| node.node_name == "named-source")
            .unwrap();
        assert_eq!(named.form_factor, "microphone");
        assert_eq!(named.bus, "usb");
        let plain = nodes
            .iter()
            .find(|node| node.node_name == "plain-source")
            .unwrap();
        assert!(plain.form_factor.is_empty());
        assert!(plain.device_id.is_empty());
        assert!(plain.bus.is_empty());
        assert!(plain.bluez_profile.is_empty());
        let listed = route::listable_nodes(&nodes, None);
        let listed_combo = listed
            .iter()
            .find(|node| node.node_name == "combo-source")
            .unwrap();
        assert_eq!(listed_combo.device_id, "7");
        assert_eq!(listed_combo.form_factor, "headset");
        let sinks = route::listed_sinks(&nodes, None);
        let speaker = sinks
            .iter()
            .find(|sink| sink.node_name == "speaker-sink")
            .unwrap();
        assert_eq!(speaker.form_factor, "speaker");
        assert_eq!(speaker.device_id, "out-1");
    }

    fn playback(name: &str) -> NodeRec {
        NodeRec {
            identity: NodeIdentity {
                node_name: name.into(),
                media_class: "Audio/Sink".into(),
                ..NodeIdentity::default()
            },
            bound: true,
            level: None,
            logged_muted: None,
            props_polls: 0,
        }
    }

    fn input_stream(binary: &str, app: &str, capture_sink: bool, target: &str) -> NodeRec {
        NodeRec {
            identity: NodeIdentity {
                media_class: "Stream/Input/Audio".into(),
                binary: binary.into(),
                application_name: app.into(),
                client_id: Some(4),
                capture_sink,
                target_object: target.into(),
                ..NodeIdentity::default()
            },
            bound: true,
            level: None,
            logged_muted: None,
            props_polls: 0,
        }
    }

    #[test]
    fn default_listen_token_warns_on_the_locked_sink() {
        let mut scene = Scene::empty("mix");
        scene.master.monitor_mix = true;
        scene.master.monitor_sink = "default".into();
        let (shared, _) = harness(scene);
        let shared = Rc::new(shared);
        {
            let mut inner = shared.inner.borrow_mut();
            inner.default_sink = Some("room-out".into());
            inner.mix_mic_node = Some(3);
            inner.nodes.insert(7, playback("room-out"));
            inner.nodes.insert(3, capture("omamix.mix-mic", true));
            inner
                .nodes
                .insert(11, input_stream("recorder", "Recorder", true, "room-out"));
            inner
                .nodes
                .insert(12, input_stream("recorder", "Recorder", false, ""));
            inner.edges.insert(
                1,
                LinkEdge {
                    output_node: 3,
                    input_node: 12,
                },
            );
            inner.link_ports.insert(1, (1, 1));
        }
        let cues = Rc::new(RefCell::new(CueKeep::new()));
        reconcile_cue_links(&shared, &cues, "default", Some("room-out"));
        assert_eq!(
            shared.inner.borrow().listen_target.as_deref(),
            Some("room-out")
        );
        let hits = double_capture_of(&shared.inner.borrow());
        assert_eq!(hits, vec!["Recorder".to_string()]);

        {
            let mut inner = shared.inner.borrow_mut();
            inner.nodes.insert(7, playback("room-out"));
            inner
                .nodes
                .insert(21, input_stream("recorder", "Recorder", false, ""));
            inner.nodes.remove(&11);
            inner.ports.insert(
                40,
                PortRec {
                    node_id: 7,
                    port_id: Some(4),
                    direction: "out".into(),
                    name: "monitor_FL".into(),
                    channel: String::new(),
                },
            );
            inner.edges.insert(
                2,
                LinkEdge {
                    output_node: 7,
                    input_node: 21,
                },
            );
            inner.link_ports.insert(2, (4, 1));
        }
        let hits = double_capture_of(&shared.inner.borrow());
        assert_eq!(hits, vec!["Recorder".to_string()]);

        {
            let mut inner = shared.inner.borrow_mut();
            inner.scene.master.monitor_sink = "room-out".into();
            inner.listen_target = None;
        }
        let hits = double_capture_of(&shared.inner.borrow());
        assert_eq!(hits, vec!["Recorder".to_string()]);

        {
            let mut inner = shared.inner.borrow_mut();
            inner.scene.master.monitor_mix = false;
            inner.scene.master.monitor_sink = "default".into();
        }
        reconcile_cue_links(&shared, &cues, "default", Some("room-out"));
        assert!(shared.inner.borrow().listen_target.is_none());
        let hits = double_capture_of(&shared.inner.borrow());
        assert!(hits.is_empty(), "{hits:?}");

        {
            let mut inner = shared.inner.borrow_mut();
            inner.scene.master.monitor_mix = true;
            inner.nodes.insert(7, playback("default"));
            inner
                .nodes
                .insert(11, input_stream("recorder", "Recorder", true, "default"));
        }
        let hits = double_capture_of(&shared.inner.borrow());
        assert!(hits.is_empty(), "{hits:?}");
    }

    #[test]
    fn empty_listen_sink_does_not_spawn_the_monitor() {
        assert!(!monitor_stream_wanted(true, ""));
        assert!(!monitor_stream_wanted(true, "   "));
        assert!(monitor_stream_wanted(true, "speakers"));
        assert!(!monitor_stream_wanted(false, "speakers"));
        let mut scene = Scene::empty("mix");
        scene.master.monitor_mix = true;
        let (shared, _) = harness(scene);
        let shared = Rc::new(shared);
        let filter = Rc::new(RefCell::new(Some(MixFilter::without_filter())));
        let cues = Rc::new(RefCell::new(CueKeep::new()));
        sync_cues(&shared, &filter, &cues);
        assert!(cues.borrow().monitor.is_none());
        {
            let mut inner = shared.inner.borrow_mut();
            inner.scene.master.monitor_sink.clear();
            inner.scene.master.monitor_mix = true;
        }
        sync_cues(&shared, &filter, &cues);
        assert!(cues.borrow().monitor.is_none());
    }
}
