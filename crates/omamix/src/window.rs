use std::path::PathBuf;
use std::time::{Duration, Instant};

use eframe::egui;
use omamix_core::comp::CompUpdate;
use omamix_core::desktop_route::RouteState;
use omamix_core::graph::MasterBus;
use omamix_core::graph::Scene;
use omamix_core::limit::LimitUpdate;
use omamix_core::loudness::{LoudnessReader, LoudnessReading};
use omamix_core::loudness_preset::{LoudnessApplyError, LoudnessStart, with_built_ins};
use omamix_core::meter::ClipLatch;
use omamix_core::params::STRIP_SLOT_COUNT;
use omamix_core::record::{RecordState, RecordStatus};
use omamix_core::scope::SCOPE_FRAMES;
use omamix_core::spectrum::Spectrum;
use omamix_pw::{AudioEngine, EngineCommand, NullEngine};

use crate::picker::{self, EditResult, EffectCommand, Picker, PickerChoice, SCENE_SAVE_DEBOUNCE};
use crate::ui::{self, CompEdit, EqEdit, LimitEdit, StripMeters, Waveform};

pub struct WindowHost {
    picker: Picker,
    scene_path: Option<PathBuf>,
    attached: bool,
    audio: Audio,
    strips: Vec<(u64, StripMeters)>,
    strip_clips: Vec<(u64, ClipLatch)>,
    strip_gr: Vec<(u64, f32)>,
    strip_slots: Vec<(u64, u16)>,
    strip_muted: Vec<(u64, bool)>,
    strip_routes: Vec<(u64, RouteState)>,
    master: StripMeters,
    master_clip: ClipLatch,
    master_gr: f32,
    master_limit_gr: f32,
    xruns: u64,
    listen_underruns: u64,
    listen_overruns: u64,
    listen_fill: u32,
    listen_rate_fault: bool,
    null_cycles: u64,
    short_cycles: u64,
    nonfinite: u64,
    quantum_changes: u64,
    peer_rates: Vec<(u64, u32)>,
    double_capture: Vec<String>,
    sample_rate: u32,
    quantum: u32,
    last_frame: Option<Instant>,
    clock: Instant,
    save_note: String,
    retarget_note: String,
    preset_name: String,
    preset_pick: usize,
    preset_names: Vec<String>,
    preset_note: String,
    loudness: LoudnessReader,
    remote_reading: Option<LoudnessReading>,
    master_wave: Waveform,
    spectrum: Spectrum,
    strip_waves: Vec<(u64, Waveform)>,
    shot_path: Option<String>,
    shot_frames: u32,
    shot_started: Option<Instant>,
    shot_requested: bool,
    tone_seeded: bool,
    remote_epoch: Option<u64>,
    seen_epoch: Option<u64>,
    seen_load_epoch: Option<u64>,
    mix_mic_listeners: u32,
    setup_open: bool,
    setup: omamix_core::setup::SetupState,
    setup_fixture_once: bool,
    record: RecordStatus,
}

enum Audio {
    #[cfg(feature = "pipewire")]
    Live(omamix_pw::WindowEngine),
    Remote(omamix_pw::ControlSession),
    Idle {
        engine: Box<NullEngine>,
        detail: String,
    },
}

fn record_seconds(status: &RecordStatus) -> u64 {
    if status.rate == 0 {
        0
    } else {
        status.frames / u64::from(status.rate)
    }
}

fn screenshot_routes() -> Vec<(u64, RouteState)> {
    if std::env::var("OMAMIX_SCREENSHOT")
        .ok()
        .filter(|path| !path.is_empty())
        .is_none()
    {
        return Vec::new();
    }
    let state = match std::env::var("OMAMIX_ROUTE_SHOT").ok().as_deref() {
        Some("routed") | Some("listen") => RouteState::Routed,
        Some("pinned") => RouteState::CouldNotMove,
        Some("moving") => RouteState::Moving,
        Some("loop") => RouteState::ReleasedLoopGuard,
        Some("removed") => RouteState::ReleasedStripRemoved,
        _ => return Vec::new(),
    };
    vec![(1, state)]
}

struct ListenFixture {
    listen: bool,
    sink: String,
    sinks: Vec<omamix_core::route::ListedSink>,
    catalog: Vec<omamix_core::route::ListedNode>,
    default_source: Option<String>,
    listeners: u32,
}

fn listen_fixture(kind: &str) -> Option<ListenFixture> {
    match kind {
        "off" => Some(ListenFixture {
            listen: false,
            sink: String::new(),
            sinks: Vec::new(),
            catalog: Vec::new(),
            default_source: None,
            listeners: 0,
        }),
        "combo" => Some(listen_case(
            FixtureSide {
                name: "combo-sink",
                label: "Combo headphones",
                form: "headset",
                id: "dev-1",
                bus: "",
                profile: "",
            },
            FixtureSide {
                name: "combo-source",
                label: "",
                form: "headset",
                id: "dev-1",
                bus: "",
                profile: "",
            },
        )),
        "speakers" => Some(listen_case(
            FixtureSide {
                name: "speaker-sink",
                label: "Room speakers",
                form: "speaker",
                id: "out-1",
                bus: "",
                profile: "",
            },
            FixtureSide {
                name: "mic-source",
                label: "",
                form: "microphone",
                id: "in-1",
                bus: "",
                profile: "",
            },
        )),
        "hfp" => Some(listen_case(
            FixtureSide {
                name: "bt-sink",
                label: "Headset",
                form: "headset",
                id: "bt-out",
                bus: "bluetooth",
                profile: "headset-head-unit",
            },
            FixtureSide {
                name: "mic-source",
                label: "",
                form: "microphone",
                id: "in-1",
                bus: "usb",
                profile: "",
            },
        )),
        _ => None,
    }
}

struct FixtureSide {
    name: &'static str,
    label: &'static str,
    form: &'static str,
    id: &'static str,
    bus: &'static str,
    profile: &'static str,
}

fn listen_case(sink: FixtureSide, source: FixtureSide) -> ListenFixture {
    ListenFixture {
        listen: true,
        sink: sink.name.to_string(),
        sinks: vec![omamix_core::route::ListedSink {
            node_name: sink.name.to_string(),
            description: sink.label.to_string(),
            form_factor: sink.form.to_string(),
            device_id: sink.id.to_string(),
            bus: sink.bus.to_string(),
            bluez_profile: sink.profile.to_string(),
        }],
        catalog: vec![omamix_core::route::ListedNode {
            kind: omamix_core::route::ListedKind::Device,
            node_name: source.name.to_string(),
            description: String::new(),
            application_name: String::new(),
            binary: String::new(),
            form_factor: source.form.to_string(),
            device_id: source.id.to_string(),
            bus: source.bus.to_string(),
            bluez_profile: source.profile.to_string(),
        }],
        default_source: Some(source.name.to_string()),
        listeners: 1,
    }
}

struct SetupFixture {
    open: bool,
    scene: Option<Scene>,
    sinks: Vec<omamix_core::route::ListedSink>,
    catalog: Vec<omamix_core::route::ListedNode>,
    default_source: Option<String>,
    state: omamix_core::setup::SetupState,
}

fn setup_fixture(kind: &str) -> Option<SetupFixture> {
    match kind {
        "combo" => Some(setup_case(false, Some("combo-sink"))),
        "speakers" => Some(setup_case(true, Some("speaker-sink"))),
        "hfp" => Some(setup_hfp()),
        "confirmed" => {
            let state = omamix_core::setup::SetupState::new();
            Some(SetupFixture {
                open: false,
                scene: Some(omamix_core::setup::scene_from_confirm(&state)),
                sinks: Vec::new(),
                catalog: Vec::new(),
                default_source: None,
                state,
            })
        }
        _ => None,
    }
}

fn setup_case(speaker: bool, sink: Option<&str>) -> SetupFixture {
    let mut state = omamix_core::setup::SetupState::new();
    state.sink = sink.map(str::to_string);
    state.sink_chosen = speaker;
    SetupFixture {
        open: true,
        scene: None,
        sinks: vec![
            fixture_sink("combo-sink", "Headset output", "", "shared-1", "usb", ""),
            fixture_sink("speaker-sink", "Room output", "speaker", "out-1", "", ""),
        ],
        catalog: vec![
            fixture_device(
                "combo-source",
                "Headset microphone",
                "",
                "shared-1",
                "usb",
                "",
            ),
            fixture_device(
                "usb-mic",
                "Analog microphone",
                "microphone",
                "in-1",
                "usb",
                "",
            ),
        ],
        default_source: Some("combo-source".to_string()),
        state,
    }
}

fn setup_hfp() -> SetupFixture {
    let mut state = omamix_core::setup::SetupState::new();
    state.sink = Some("bt-hfp-sink".to_string());
    state.sink_chosen = true;
    SetupFixture {
        open: true,
        scene: None,
        sinks: vec![
            fixture_sink(
                "bt-hfp-sink",
                "Headset output",
                "headset",
                "bt-h",
                "bluetooth",
                "hfp-hf",
            ),
            fixture_sink("speaker-sink", "Room output", "speaker", "out-1", "", ""),
        ],
        catalog: vec![fixture_device(
            "usb-mic",
            "Analog microphone",
            "microphone",
            "in-1",
            "usb",
            "",
        )],
        default_source: Some("usb-mic".to_string()),
        state,
    }
}

fn fixture_sink(
    name: &str,
    description: &str,
    form: &str,
    id: &str,
    bus: &str,
    profile: &str,
) -> omamix_core::route::ListedSink {
    omamix_core::route::ListedSink {
        node_name: name.to_string(),
        description: description.to_string(),
        form_factor: form.to_string(),
        device_id: id.to_string(),
        bus: bus.to_string(),
        bluez_profile: profile.to_string(),
    }
}

fn fixture_device(
    name: &str,
    description: &str,
    form: &str,
    id: &str,
    bus: &str,
    profile: &str,
) -> omamix_core::route::ListedNode {
    omamix_core::route::ListedNode {
        kind: omamix_core::route::ListedKind::Device,
        node_name: name.to_string(),
        description: description.to_string(),
        application_name: String::new(),
        binary: String::new(),
        form_factor: form.to_string(),
        device_id: id.to_string(),
        bus: bus.to_string(),
        bluez_profile: profile.to_string(),
    }
}

fn setup_devices_from_catalog(
    nodes: &[omamix_core::route::ListedNode],
) -> Vec<omamix_core::setup::SetupDevice> {
    nodes
        .iter()
        .filter(|node| node.kind == omamix_core::route::ListedKind::Device)
        .map(|node| {
            omamix_core::setup::SetupDevice::new(
                node.node_name.clone(),
                node.description.clone(),
                node.form_factor.clone(),
                node.device_id.clone(),
                node.bus.clone(),
                node.bluez_profile.clone(),
            )
        })
        .collect()
}

fn setup_devices_from_sinks(
    sinks: &[omamix_core::route::ListedSink],
) -> Vec<omamix_core::setup::SetupDevice> {
    sinks
        .iter()
        .map(|sink| {
            omamix_core::setup::SetupDevice::new(
                sink.node_name.clone(),
                sink.description.clone(),
                sink.form_factor.clone(),
                sink.device_id.clone(),
                sink.bus.clone(),
                sink.bluez_profile.clone(),
            )
        })
        .collect()
}

fn first_run_open_for(attached: bool, scene_path: Option<&std::path::Path>) -> bool {
    let scene_file_exists = scene_path.is_some_and(|path| path.is_file());
    let setup_done = if scene_file_exists {
        scene_path
            .and_then(|path| std::fs::read_to_string(path).ok())
            .map(|text| omamix_core::setup_marked_done(&text))
            .unwrap_or(true)
    } else {
        scene_path.is_none()
    };
    omamix_core::setup::first_run_open(attached, scene_file_exists, setup_done)
}

struct ScopePull {
    take_master: bool,
    take_strips: bool,
    master_l: Vec<f32>,
    master_r: Vec<f32>,
    strips: Vec<(u64, Vec<f32>, Vec<f32>)>,
    from_service: bool,
    reading: LoudnessReading,
}

struct LevelSnap {
    master_peak: f32,
    master_rms: f32,
    master_clip: u64,
    strips: Vec<(u64, f32, f32)>,
    strip_clips: Vec<(u64, u64)>,
    strip_gr: Vec<(u64, f32)>,
    strip_slots: Vec<(u64, u16)>,
    strip_muted: Vec<(u64, bool)>,
    master_gr: f32,
    master_limit_gr: f32,
    xruns: u64,
    listen_underruns: u64,
    listen_overruns: u64,
    listen_fill: u32,
    listen_rate_fault: bool,
    null_cycles: u64,
    short_cycles: u64,
    nonfinite: u64,
    quantum_changes: u64,
    peer_rates: Vec<(u64, u32)>,
    double_capture: Vec<String>,
    sample_rate: u32,
    quantum: u32,
    catalog: Vec<omamix_core::route::ListedNode>,
    sinks: Vec<omamix_core::route::ListedSink>,
    default_source: Option<String>,
    catalog_ready: bool,
    strip_routes: Vec<(u64, RouteState)>,
    mix_mic_listeners: u32,
    publish_mix_minus: bool,
    mix_minus_exclude: Vec<(u64, bool)>,
    record: RecordStatus,
    mix_minus_known: bool,
    listen_exclude: Vec<(u64, bool)>,
    listen_exclude_known: bool,
}

impl WindowHost {
    pub fn new(scene: Scene, scene_path: Option<PathBuf>) -> Self {
        Self::build(scene, scene_path, None)
    }

    pub fn attached(
        scene: Scene,
        scene_path: Option<PathBuf>,
        session: omamix_pw::ControlSession,
    ) -> Self {
        Self::build(scene, scene_path, Some(session))
    }

    fn build(
        scene: Scene,
        scene_path: Option<PathBuf>,
        session: Option<omamix_pw::ControlSession>,
    ) -> Self {
        let attached = session.is_some();
        let setup_open = first_run_open_for(attached, scene_path.as_deref());
        let audio = match session {
            Some(session) => Audio::Remote(session),
            None => open_audio(scene.clone()),
        };
        Self {
            picker: Picker::from_scene(scene),
            scene_path,
            attached,
            audio,
            strips: Vec::new(),
            strip_clips: Vec::new(),
            strip_gr: Vec::new(),
            strip_slots: Vec::new(),
            strip_muted: Vec::new(),
            strip_routes: Vec::new(),
            master: StripMeters::silent(),
            master_clip: ClipLatch::new(),
            master_gr: 0.0,
            master_limit_gr: 0.0,
            xruns: 0,
            listen_underruns: 0,
            listen_overruns: 0,
            listen_fill: 0,
            listen_rate_fault: false,
            null_cycles: 0,
            short_cycles: 0,
            nonfinite: 0,
            quantum_changes: 0,
            peer_rates: Vec::new(),
            double_capture: Vec::new(),
            sample_rate: 0,
            quantum: 0,
            last_frame: None,
            clock: Instant::now(),
            save_note: String::new(),
            retarget_note: String::new(),
            preset_name: String::new(),
            preset_pick: 0,
            preset_names: Vec::new(),
            preset_note: String::new(),
            loudness: LoudnessReader::new(),
            remote_reading: None,
            master_wave: Waveform::new(),
            spectrum: Spectrum::new(),
            strip_waves: Vec::new(),
            shot_path: std::env::var("OMAMIX_SCREENSHOT")
                .ok()
                .filter(|path| !path.is_empty()),
            shot_frames: 0,
            shot_started: None,
            shot_requested: false,
            tone_seeded: false,
            remote_epoch: None,
            seen_epoch: None,
            seen_load_epoch: None,
            mix_mic_listeners: 0,
            setup_open,
            setup: omamix_core::setup::SetupState::new(),
            setup_fixture_once: false,
            record: RecordStatus::idle(),
        }
    }

    fn refresh_preset_names(&mut self) {
        self.reload_preset_names(false);
    }

    fn reload_preset_names(&mut self, announce: bool) {
        match omamix_core::list_scene_presets() {
            Ok(user) => {
                if announce {
                    let scenes_dir = omamix_core::scenes_config_dir()
                        .map(|path| path.display().to_string())
                        .unwrap_or_else(|_| "?".to_string());
                    self.preset_note = preset_refresh_note(user.len(), &scenes_dir);
                }
                self.preset_names = with_built_ins(user);
            }
            Err(err) => {
                self.preset_note = format!("preset list failed: {err}");
                self.preset_names = with_built_ins(Vec::new());
            }
        }
        if self.preset_pick >= self.preset_names.len() {
            self.preset_pick = self.preset_names.len().saturating_sub(1);
        }
    }

    fn save_preset(&mut self, now: Instant) {
        let name = self.preset_name.trim();
        if name.is_empty() {
            self.preset_note = "enter a preset name".to_string();
            return;
        }
        match omamix_core::save_scene_preset(name, self.picker.scene()) {
            Ok(()) => {
                self.preset_note = format!("saved preset {name}");
                self.preset_name.clear();
                self.refresh_preset_names();
            }
            Err(err) => {
                self.preset_note = format!("preset save failed: {err}");
            }
        }
        let _ = now;
    }

    fn load_preset(&mut self, now: Instant) {
        if let Some(start) =
            LoudnessStart::from_list_index(self.preset_names.len(), self.preset_pick)
        {
            self.apply_loudness_start(start, now);
            return;
        }
        let Some(name) = self.preset_names.get(self.preset_pick).cloned() else {
            self.preset_note = "no preset selected".to_string();
            return;
        };
        match gui_preset_scene(
            &name,
            std::env::var_os("XDG_CONFIG_HOME").as_deref(),
            std::env::var_os("HOME").as_deref(),
        ) {
            Ok(scene) => {
                self.picker.replace_scene(scene, now);
                self.pusher_after_replace();
                self.preset_note = format!("loaded preset {name}");
            }
            Err(err) => {
                self.preset_note = format!("preset load failed: {err}");
            }
        }
    }

    fn apply_loudness_start(&mut self, start: LoudnessStart, now: Instant) {
        let label = start.label();
        match self.picker.apply_loudness_start(start, now) {
            Err(LoudnessApplyError::ChainAtCapacity) => {
                self.preset_note =
                    "loudness start skipped: master chain is full; free a block first".to_string();
            }
            Ok(warnings) => {
                for warning in warnings {
                    eprintln!("omamix: warning: master chain {warning}");
                }
                let master = self.picker.scene().master.clone();
                self.submit_loudness_master(&master);
                self.preset_note = format!(
                    "applied {label}: master compressor, limiter, and LUFS only. Watch LUFS I and set levels by ear."
                );
            }
        }
    }

    fn submit_loudness_master(&self, master: &MasterBus) {
        let comp = master.comp;
        self.audio
            .submit(EngineCommand::SetMasterComp(CompUpdate::Enabled(
                comp.enabled(),
            )));
        self.audio
            .submit(EngineCommand::SetMasterComp(CompUpdate::ThresholdDb(
                comp.threshold_db(),
            )));
        self.audio
            .submit(EngineCommand::SetMasterComp(CompUpdate::Ratio(
                comp.ratio(),
            )));
        self.audio
            .submit(EngineCommand::SetMasterComp(CompUpdate::AttackMs(
                comp.attack_ms(),
            )));
        self.audio
            .submit(EngineCommand::SetMasterComp(CompUpdate::ReleaseMs(
                comp.release_ms(),
            )));
        self.audio
            .submit(EngineCommand::SetMasterComp(CompUpdate::KneeDb(
                comp.knee_db(),
            )));
        self.audio
            .submit(EngineCommand::SetMasterComp(CompUpdate::MakeupDb(
                comp.makeup_db(),
            )));
        let limit = master.limit;
        self.audio
            .submit(EngineCommand::SetMasterLimit(LimitUpdate::Enabled(
                limit.enabled(),
            )));
        self.audio
            .submit(EngineCommand::SetMasterLimit(LimitUpdate::CeilingDb(
                limit.ceiling_db(),
            )));
        self.audio
            .submit(EngineCommand::SetMasterLimit(LimitUpdate::LookaheadMs(
                limit.lookahead_ms(),
            )));
        self.audio
            .submit(EngineCommand::SetMasterChain(Box::new(master.chain)));
    }

    fn pusher_after_replace(&mut self) {
        if self.picker.retarget_missing_once() {
            self.retarget_note =
                "a saved device is not on this machine; that strip uses the default source"
                    .to_string();
        }
        self.audio.submit_scene(self.picker.scene());
    }
}

fn open_audio(scene: Scene) -> Audio {
    open_audio_with(scene)
}

#[cfg(feature = "pipewire")]
fn open_audio_with(scene: Scene) -> Audio {
    match omamix_pw::backend::open_window_engine(scene) {
        Ok(engine) => Audio::Live(engine),
        Err(err) => {
            eprintln!("omamix: {err}");
            Audio::Idle {
                engine: Box::new(NullEngine::new()),
                detail: format!("PipeWire did not start: {err}"),
            }
        }
    }
}

#[cfg(not(feature = "pipewire"))]
fn open_audio_with(scene: Scene) -> Audio {
    let _ = scene;
    Audio::Idle {
        engine: Box::new(NullEngine::new()),
        detail: "built without PipeWire; virtual mic not published".to_string(),
    }
}

pub fn run_attached(
    scene: Scene,
    scene_path: Option<PathBuf>,
    session: omamix_pw::ControlSession,
) -> eframe::Result {
    let native_options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("omamix attached")
            .with_position([0.0, 0.0])
            .with_inner_size(super::window_inner_size())
            .with_min_inner_size([crate::ui::WINDOW_MIN_WIDTH, 480.0]),
        ..Default::default()
    };
    let host = WindowHost::attached(scene, scene_path, session);
    eframe::run_native("omamix", native_options, Box::new(|_cc| Ok(Box::new(host))))
}

fn preset_refresh_note(user_count: usize, scenes_dir: &str) -> String {
    if user_count == 0 {
        format!("no presets in {scenes_dir}")
    } else {
        let built_ins = LoudnessStart::ALL.len();
        format!("found {user_count} preset(s), {built_ins} built-in loudness start(s)")
    }
}

fn gui_preset_scene(
    name: &str,
    xdg_config_home: Option<&std::ffi::OsStr>,
    home: Option<&std::ffi::OsStr>,
) -> Result<Scene, omamix_core::SceneFileError> {
    omamix_core::load_scene_preset_at(name, xdg_config_home, home)
}

impl WindowHost {
    fn sync_levels(&mut self, dt: f32) {
        let show_lufs = self.picker.scene().master.show_lufs;
        let show_scope = self.picker.scene().master.show_scope;
        let show_spectrum = self.picker.scene().master.show_spectrum;
        let strip_ids: Vec<u64> = self
            .picker
            .scene()
            .strips
            .iter()
            .map(|strip| strip.id.0)
            .collect();
        self.audio.set_display(
            show_lufs,
            show_scope || show_spectrum,
            if show_scope {
                strip_ids.clone()
            } else {
                Vec::new()
            },
        );
        self.remote_epoch = self.audio.scene_epoch();
        let mut pull = ScopePull {
            take_master: show_lufs || show_scope || show_spectrum,
            take_strips: show_scope,
            master_l: Vec::with_capacity(SCOPE_FRAMES),
            master_r: Vec::with_capacity(SCOPE_FRAMES),
            strips: Vec::new(),
            from_service: false,
            reading: LoudnessReading::silence(),
        };
        let levels = self.audio.levels(Some(&mut pull));
        if levels.catalog_ready {
            self.picker.refresh(levels.catalog, levels.default_source);
            self.picker.set_sinks(levels.sinks);
            if self.picker.retarget_missing_once() {
                self.retarget_note =
                    "a saved device is not on this machine; that strip uses the default source"
                        .to_string();
                self.audio.submit_scene(self.picker.scene());
            }
            if self.picker.apply_auto_routes(Instant::now()) {
                self.audio.submit_scene(self.picker.scene());
            }
            self.picker.observe_offers(true);
        }
        let ids: Vec<u64> = self
            .picker
            .scene()
            .strips
            .iter()
            .map(|strip| strip.id.0)
            .collect();
        self.strips.retain(|(id, _)| ids.contains(id));
        self.strip_clips.retain(|(id, _)| ids.contains(id));
        for id in &ids {
            if !self.strips.iter().any(|(have, _)| have == id) {
                self.strips.push((*id, StripMeters::silent()));
            }
            if !self.strip_clips.iter().any(|(have, _)| have == id) {
                self.strip_clips.push((*id, ClipLatch::new()));
            }
        }
        let now_secs = self.clock.elapsed().as_secs_f32();
        self.master
            .peak
            .update(levels.master_peak, levels.master_rms, dt);
        self.master.rms_db = levels.master_rms;
        self.master_clip
            .observe(levels.master_clip, levels.master_peak, now_secs);
        self.master.clip_lit = self.master_clip.is_lit();
        self.master.clip_on = if self.master_clip.is_active(now_secs) {
            self.master_clip.blink_on(now_secs)
        } else {
            self.master_clip.is_lit()
        };
        self.master_gr = levels.master_gr;
        self.master_limit_gr = levels.master_limit_gr;
        self.xruns = levels.xruns;
        self.listen_underruns = levels.listen_underruns;
        self.listen_overruns = levels.listen_overruns;
        self.listen_fill = levels.listen_fill;
        self.listen_rate_fault = levels.listen_rate_fault;
        self.null_cycles = levels.null_cycles;
        self.short_cycles = levels.short_cycles;
        self.nonfinite = levels.nonfinite;
        self.quantum_changes = levels.quantum_changes;
        self.peer_rates = levels.peer_rates;
        self.double_capture = levels.double_capture;
        self.sample_rate = levels.sample_rate;
        self.quantum = levels.quantum;
        self.strip_gr = levels.strip_gr;
        self.strip_slots = levels.strip_slots;
        self.strip_muted = levels.strip_muted;
        self.strip_routes = levels.strip_routes;
        self.mix_mic_listeners = levels.mix_mic_listeners;
        self.record = levels.record.clone();
        self.apply_listen_fixture();
        self.apply_cue_fixture();
        self.apply_setup_fixture();
        for (id, display) in &mut self.strips {
            let (peak, rms) = levels
                .strips
                .iter()
                .find(|(level_id, _, _)| level_id == id)
                .map(|(_, peak, rms)| (*peak, *rms))
                .unwrap_or((f32::NEG_INFINITY, f32::NEG_INFINITY));
            display.peak.update(peak, rms, dt);
            display.rms_db = rms;
            let count = levels
                .strip_clips
                .iter()
                .find(|(clip_id, _)| clip_id == id)
                .map(|(_, count)| *count)
                .unwrap_or(0);
            if let Some((_, latch)) = self.strip_clips.iter_mut().find(|(have, _)| have == id) {
                latch.observe(count, peak, now_secs);
                display.clip_lit = latch.is_lit();
                display.clip_on = if latch.is_active(now_secs) {
                    latch.blink_on(now_secs)
                } else {
                    latch.is_lit()
                };
            }
        }
        self.apply_pull(show_lufs, show_scope, show_spectrum, pull);
        self.spectrum.update(self.sample_rate, dt.max(0.0));
        self.seed_screenshot_tone();
    }

    fn apply_listen_fixture(&mut self) {
        let Ok(kind) = std::env::var("OMAMIX_LISTEN_FIXTURE") else {
            return;
        };
        let Some(fixture) = listen_fixture(kind.trim()) else {
            return;
        };
        let now = Instant::now();
        let _ = self.picker.set_monitor_sink(&fixture.sink, now);
        let _ = self.picker.set_monitor_mix(fixture.listen, now);
        self.picker.set_sinks(fixture.sinks);
        self.picker.refresh(fixture.catalog, fixture.default_source);
        self.mix_mic_listeners = fixture.listeners;
    }

    fn apply_cue_fixture(&mut self) {
        if std::env::var("OMAMIX_CUE_SHOT").ok().as_deref() != Some("1") {
            return;
        }
        self.picker.mark_route_cue_strip();
        let now = Instant::now();
        let _ = self.picker.set_monitor_mix(true, now);
        self.null_cycles = 2;
        self.short_cycles = 1;
        self.nonfinite = 0;
        self.quantum_changes = 1;
        self.quantum = 512;
        self.peer_rates = vec![(1, 44_100)];
        self.double_capture = vec!["Recorder".to_string()];
        self.sample_rate = 48_000;
        if let Some(strip) = self.picker.scene().strips.first() {
            self.peer_rates = vec![(strip.id.0, 44_100)];
        }
    }

    fn apply_setup_fixture(&mut self) {
        let Ok(kind) = std::env::var("OMAMIX_SETUP_FIXTURE") else {
            return;
        };
        let Some(fixture) = setup_fixture(kind.trim()) else {
            return;
        };
        if fixture.open {
            self.setup_open = true;
            self.picker.set_sinks(fixture.sinks);
            self.picker.refresh(fixture.catalog, fixture.default_source);
            self.setup = fixture.state;
            return;
        }
        if self.setup_fixture_once {
            return;
        }
        self.setup_fixture_once = true;
        self.setup_open = false;
        if let Some(scene) = fixture.scene {
            self.picker.replace_scene(scene, Instant::now());
        }
    }

    fn refresh_setup_from_picker(&mut self) {
        let captures = setup_devices_from_catalog(self.picker.catalog());
        let sinks = setup_devices_from_sinks(self.picker.sinks());
        omamix_core::setup::refresh_setup(
            &mut self.setup,
            &captures,
            &sinks,
            self.picker.default_source(),
        );
    }

    fn confirm_setup(&mut self, now: Instant) {
        let scene = omamix_core::setup::scene_from_confirm(&self.setup);
        self.picker.replace_scene(scene, now);
        self.pusher_after_replace();
        self.save_now();
        self.setup_open = false;
    }

    fn apply_pull(
        &mut self,
        show_lufs: bool,
        show_scope: bool,
        show_spectrum: bool,
        pull: ScopePull,
    ) {
        if pull.from_service {
            self.apply_service(show_lufs, show_scope, show_spectrum, pull);
            return;
        }
        self.remote_reading = None;
        if !show_lufs && !show_scope && !show_spectrum {
            self.loudness.reset();
            self.master_wave.clear();
            self.strip_waves.clear();
            self.spectrum.clear();
            return;
        }
        if show_lufs {
            if !pull.master_l.is_empty() && self.sample_rate > 0 {
                self.loudness
                    .push(self.sample_rate, &pull.master_l, &pull.master_r);
            }
        } else {
            self.loudness.reset();
        }
        if show_scope {
            if !pull.master_l.is_empty() {
                self.master_wave.push(&pull.master_l, &pull.master_r);
            }
            for (id, left, right) in pull.strips {
                if let Some((_, wave)) = self.strip_waves.iter_mut().find(|(have, _)| *have == id) {
                    wave.push(&left, &right);
                } else {
                    let mut wave = Waveform::new();
                    wave.push(&left, &right);
                    self.strip_waves.push((id, wave));
                }
            }
            let ids: Vec<u64> = self
                .picker
                .scene()
                .strips
                .iter()
                .map(|strip| strip.id.0)
                .collect();
            self.strip_waves.retain(|(id, _)| ids.contains(id));
        } else {
            self.master_wave.clear();
            self.strip_waves.clear();
        }
        if show_spectrum {
            if !pull.master_l.is_empty() {
                self.spectrum.push(&pull.master_l, &pull.master_r);
            }
        } else {
            self.spectrum.clear();
        }
    }

    fn apply_service(
        &mut self,
        show_lufs: bool,
        show_scope: bool,
        show_spectrum: bool,
        pull: ScopePull,
    ) {
        if show_lufs {
            self.remote_reading = Some(pull.reading);
        } else {
            self.remote_reading = None;
            self.loudness.reset();
        }
        if show_scope {
            if !pull.master_l.is_empty() {
                self.master_wave.replace(&pull.master_l, &pull.master_r);
            }
            for (id, left, right) in pull.strips {
                if left.is_empty() {
                    continue;
                }
                if let Some((_, wave)) = self.strip_waves.iter_mut().find(|(have, _)| *have == id) {
                    wave.replace(&left, &right);
                } else {
                    let mut wave = Waveform::new();
                    wave.replace(&left, &right);
                    self.strip_waves.push((id, wave));
                }
            }
            let ids: Vec<u64> = self
                .picker
                .scene()
                .strips
                .iter()
                .map(|strip| strip.id.0)
                .collect();
            self.strip_waves.retain(|(id, _)| ids.contains(id));
        } else {
            self.master_wave.clear();
            self.strip_waves.clear();
        }
        if show_spectrum {
            if !pull.master_l.is_empty() {
                self.spectrum.clear();
                self.spectrum.push(&pull.master_l, &pull.master_r);
            }
        } else {
            self.spectrum.clear();
        }
    }

    fn seed_screenshot_tone(&mut self) {
        if self.attached
            || self.tone_seeded
            || std::env::var("OMAMIX_SCREENSHOT_TONE").ok().as_deref() != Some("1")
        {
            return;
        }
        self.tone_seeded = true;
        let rate = 48_000u32;
        let frames = rate as usize * 4;
        let mut left = Vec::with_capacity(frames);
        let mut right = Vec::with_capacity(frames);
        let step = 1000.0 / rate as f32;
        let mut phase = 0.0f32;
        for _ in 0..frames {
            let sample = (phase * std::f32::consts::TAU).sin() * 0.1;
            left.push(sample);
            right.push(sample);
            phase += step;
            if phase >= 1.0 {
                phase -= 1.0;
            }
        }
        self.loudness.push(rate, &left, &right);
        self.master_wave.push(&left, &right);
        let ids: Vec<u64> = self
            .picker
            .scene()
            .strips
            .iter()
            .map(|strip| strip.id.0)
            .collect();
        self.strip_waves.clear();
        for id in ids {
            let mut wave = Waveform::new();
            wave.push(&left, &right);
            self.strip_waves.push((id, wave));
        }
    }

    fn reduction_for(&self, id: u64) -> f32 {
        self.strip_gr
            .iter()
            .find(|(have, _)| *have == id)
            .map(|(_, gr)| *gr)
            .unwrap_or(0.0)
    }

    fn slot_for(&self, id: u64) -> Option<u16> {
        self.strip_slots
            .iter()
            .find(|(have, _)| *have == id)
            .map(|(_, slot)| *slot)
    }

    fn source_muted(&self, id: u64) -> bool {
        self.strip_muted
            .iter()
            .any(|(have, muted)| *have == id && *muted)
    }

    fn rate(&self) -> u32 {
        if self.sample_rate == 0 {
            48_000
        } else {
            self.sample_rate
        }
    }

    fn keep(result: EditResult, commands: &mut Vec<EffectCommand>, changed: &mut bool) {
        match result {
            EditResult::Unchanged => {}
            EditResult::Scene => *changed = true,
            EditResult::Command(command) => {
                *changed = true;
                commands.push(command);
            }
        }
    }

    fn note_eq(
        &mut self,
        id: Option<u64>,
        edit: &EqEdit,
        now: Instant,
        commands: &mut Vec<EffectCommand>,
        changed: &mut bool,
    ) {
        if edit.reset {
            let result = match id {
                Some(id) => self.picker.reset_strip_eq(id, now),
                None => self.picker.reset_master_eq(now),
            };
            Self::keep(result, commands, changed);
            return;
        }
        Self::keep(
            match id {
                Some(id) => self.picker.set_strip_eq_enabled(id, edit.enabled, now),
                None => self.picker.set_master_eq_enabled(edit.enabled, now),
            },
            commands,
            changed,
        );
        Self::keep(
            match id {
                Some(id) => self.picker.set_strip_hpf_enabled(id, edit.hpf_enabled, now),
                None => self.picker.set_master_hpf_enabled(edit.hpf_enabled, now),
            },
            commands,
            changed,
        );
        Self::keep(
            match id {
                Some(id) => self.picker.set_strip_hpf_hz(id, edit.hpf_hz, now),
                None => self.picker.set_master_hpf_hz(edit.hpf_hz, now),
            },
            commands,
            changed,
        );
        for index in 0..edit.bands.len() {
            Self::keep(
                match id {
                    Some(id) => self
                        .picker
                        .set_strip_band(id, index, edit.bands[index], now),
                    None => self.picker.set_master_band(index, edit.bands[index], now),
                },
                commands,
                changed,
            );
        }
    }

    fn note_limit(
        &mut self,
        edit: &LimitEdit,
        now: Instant,
        commands: &mut Vec<EffectCommand>,
        changed: &mut bool,
    ) {
        Self::keep(
            self.picker.set_master_limit_ceiling(edit.ceiling_db, now),
            commands,
            changed,
        );
        Self::keep(
            self.picker
                .set_master_limit_lookahead(edit.lookahead_ms, now),
            commands,
            changed,
        );
    }

    fn note_comp(
        &mut self,
        id: Option<u64>,
        edit: &CompEdit,
        now: Instant,
        commands: &mut Vec<EffectCommand>,
        changed: &mut bool,
    ) {
        Self::keep(
            match id {
                Some(id) => self.picker.set_strip_comp_enabled(id, edit.enabled, now),
                None => self.picker.set_master_comp_enabled(edit.enabled, now),
            },
            commands,
            changed,
        );
        Self::keep(
            match id {
                Some(id) => self
                    .picker
                    .set_strip_comp_threshold(id, edit.threshold_db, now),
                None => self
                    .picker
                    .set_master_comp_threshold(edit.threshold_db, now),
            },
            commands,
            changed,
        );
        Self::keep(
            match id {
                Some(id) => self.picker.set_strip_comp_ratio(id, edit.ratio, now),
                None => self.picker.set_master_comp_ratio(edit.ratio, now),
            },
            commands,
            changed,
        );
        Self::keep(
            match id {
                Some(id) => self.picker.set_strip_comp_attack(id, edit.attack_ms, now),
                None => self.picker.set_master_comp_attack(edit.attack_ms, now),
            },
            commands,
            changed,
        );
        Self::keep(
            match id {
                Some(id) => self.picker.set_strip_comp_release(id, edit.release_ms, now),
                None => self.picker.set_master_comp_release(edit.release_ms, now),
            },
            commands,
            changed,
        );
        Self::keep(
            match id {
                Some(id) => self.picker.set_strip_comp_makeup(id, edit.makeup_db, now),
                None => self.picker.set_master_comp_makeup(edit.makeup_db, now),
            },
            commands,
            changed,
        );
    }

    fn note_chain(
        &mut self,
        edit: &ui::ChainEdit,
        now: Instant,
        commands: &mut Vec<EffectCommand>,
        changed: &mut bool,
    ) {
        for (index, bypass) in edit.bypass.iter().enumerate() {
            Self::keep(
                self.picker.set_chain_bypass(index, *bypass, now),
                commands,
                changed,
            );
        }
        if let Some(index) = edit.move_up {
            Self::keep(
                self.picker.move_chain_block(index, -1, now),
                commands,
                changed,
            );
        }
        if let Some(index) = edit.move_down {
            Self::keep(
                self.picker.move_chain_block(index, 1, now),
                commands,
                changed,
            );
        }
    }

    fn submit_effect(&self, command: EffectCommand) {
        let engine_command = match command {
            EffectCommand::StripEq { id, update } => {
                let Some(slot) = self.slot_for(id) else {
                    return;
                };
                EngineCommand::SetStripEq { slot, update }
            }
            EffectCommand::MasterEq(update) => EngineCommand::SetMasterEq(update),
            EffectCommand::StripComp { id, update } => {
                let Some(slot) = self.slot_for(id) else {
                    return;
                };
                EngineCommand::SetStripComp { slot, update }
            }
            EffectCommand::MasterComp(update) => EngineCommand::SetMasterComp(update),
            EffectCommand::MasterLimit(update) => EngineCommand::SetMasterLimit(update),
            EffectCommand::Chain(chain) => EngineCommand::SetMasterChain(chain),
        };
        self.audio.submit(engine_command);
    }

    fn meters_for(&self, id: u64) -> StripMeters {
        self.strips
            .iter()
            .find(|(have, _)| *have == id)
            .map(|(_, meters)| meters.clone())
            .unwrap_or_else(StripMeters::silent)
    }

    fn push_scene(&mut self) {
        self.audio.submit_scene(self.picker.scene());
    }

    fn pull_remote_mutes(&mut self, now: Instant) {
        if let Some(epoch) = self.audio.scene_epoch() {
            self.remote_epoch = Some(epoch);
        }
        let Some(epoch) = self.remote_epoch else {
            return;
        };
        if self.seen_epoch == Some(epoch) {
            return;
        }
        let Some(scene) = self.audio.fetch_scene() else {
            return;
        };
        let pairs: Vec<(u64, bool)> = scene
            .strips
            .iter()
            .map(|strip| (strip.id.0, strip.mute))
            .collect();
        let _ = self.picker.adopt_strip_mutes(&pairs, now);
        self.seen_epoch = Some(epoch);
    }

    fn pull_remote_load(&mut self, now: Instant) {
        if !self.attached {
            return;
        }
        let Some(epoch) = self.audio.preset_epoch() else {
            return;
        };
        if load_epoch_moved(self.seen_load_epoch, epoch) != Some(true) {
            self.seen_load_epoch = seen_load_after(self.seen_load_epoch, epoch, false);
            return;
        }
        let Some(scene) = self.audio.fetch_scene() else {
            self.seen_load_epoch = seen_load_after(self.seen_load_epoch, epoch, false);
            return;
        };
        let dirty = self.picker.is_dirty();
        let name = scene.name.clone();
        self.picker.replace_scene(scene, now);
        self.picker.mark_saved();
        self.seen_load_epoch = seen_load_after(self.seen_load_epoch, epoch, true);
        if let Some(scene_epoch) = self.audio.scene_epoch() {
            self.seen_epoch = Some(scene_epoch);
        }
        self.preset_note = format!("the service loaded preset {name}");
        if dirty {
            self.preset_note
                .push_str("; edits made in this window since then were replaced");
        }
    }

    fn pull_remote_mix_minus(&mut self, now: Instant) {
        if !self.attached || self.picker.is_dirty() {
            return;
        }
        let snap = self.audio.levels(None);
        if snap.mix_minus_known {
            let _ = self
                .picker
                .set_publish_mix_minus(snap.publish_mix_minus, now);
            for (id, on) in snap.mix_minus_exclude {
                let _ = self.picker.set_mix_minus_exclude(id, on, now);
            }
        }
        if snap.listen_exclude_known {
            for (id, on) in snap.listen_exclude {
                let _ = self.picker.set_listen_exclude(id, on, now);
            }
        }
    }

    fn apply_header_mic(&mut self, mute: bool, now: Instant, changed: &mut bool) {
        let Ok(index) = omamix_core::graph::resolve_mic_strip(&self.picker.scene().strips, None)
        else {
            return;
        };
        let Some(id) = self
            .picker
            .scene()
            .strips
            .get(index)
            .map(|strip| strip.id.0)
        else {
            return;
        };
        if self.picker.set_mute(id, mute, now) {
            *changed = true;
        }
    }

    fn save_if_due(&mut self, now: Instant) {
        if !self.picker.save_due(now, SCENE_SAVE_DEBOUNCE) {
            return;
        }
        self.save_now();
    }

    fn save_now(&mut self) {
        if !self.picker.is_dirty() {
            return;
        }
        let Some(path) = &self.scene_path else {
            self.save_note = "scene path is unset; changes stay in this window".to_string();
            return;
        };
        match omamix_core::save_scene_file(path, self.picker.scene()) {
            Ok(()) => {
                self.picker.mark_saved();
                self.save_note = format!("saved {}", path.display());
            }
            Err(err) => {
                self.save_note = format!("save failed: {err}");
            }
        }
    }

    fn capture_shot(&mut self, ui: &egui::Ui) {
        let Some(path) = self.shot_path.clone() else {
            return;
        };
        if self.shot_frames == 2 {
            ui.ctx()
                .send_viewport_cmd(egui::ViewportCommand::InnerSize(egui::vec2(1280.0, 720.0)));
        }
        let sine = std::env::var("OMAMIX_ATTACH_SINE").ok().as_deref() == Some("1");
        if sine && self.shot_started.is_none() {
            self.shot_started = Some(Instant::now());
        }
        let waited = self
            .shot_started
            .map(|start| start.elapsed() >= Duration::from_secs(8))
            .unwrap_or(false);
        let ready = if sine {
            self.shot_frames >= 24 && (self.displays_live() || waited)
        } else {
            self.shot_frames >= 24
        };
        if !self.shot_requested && ready {
            ui.ctx()
                .send_viewport_cmd(egui::ViewportCommand::Screenshot(egui::UserData::new(0u8)));
            self.shot_requested = true;
        }
        self.shot_frames = self.shot_frames.saturating_add(1);
        let image = ui.input(|input| {
            input.events.iter().find_map(|event| match event {
                egui::Event::Screenshot { image, .. } => Some(image.clone()),
                _ => None,
            })
        });
        if let Some(image) = image {
            let _ = write_ppm(&path, image.width(), image.height(), image.as_raw());
            ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
        }
    }

    fn displays_live(&self) -> bool {
        let reading = match &self.remote_reading {
            Some(reading) => LoudnessReading {
                momentary_lufs: reading.momentary_lufs,
                short_term_lufs: reading.short_term_lufs,
                integrated_lufs: reading.integrated_lufs,
                peak_db: reading.peak_db,
            },
            None => self.loudness.reading(),
        };
        let strip_ready = self.strip_waves.iter().any(|(_, wave)| !wave.is_empty());
        reading.short_term_lufs.is_finite()
            && reading.momentary_lufs.is_finite()
            && !self.master_wave.is_empty()
            && strip_ready
    }
}

impl Audio {
    fn name(&self) -> &'static str {
        match self {
            #[cfg(feature = "pipewire")]
            Audio::Live(engine) => engine.name(),
            Audio::Remote(_) => "attached",
            Audio::Idle { engine, .. } => engine.name(),
        }
    }

    fn detail(&self) -> String {
        match self {
            #[cfg(feature = "pipewire")]
            Audio::Live(engine) => {
                if let Some(err) = engine.failure() {
                    format!("PipeWire stopped: {err}")
                } else if engine.published() {
                    "Mix Mic published".to_string()
                } else {
                    "Mix Mic not published yet".to_string()
                }
            }
            Audio::Remote(session) => {
                if let Some(err) = session.failure() {
                    format!("attached, service lost: {err}")
                } else if session.levels().published {
                    "attached".to_string()
                } else {
                    "attached, waiting for the service".to_string()
                }
            }
            Audio::Idle { detail, .. } => detail.clone(),
        }
    }

    fn levels(&self, pull: Option<&mut ScopePull>) -> LevelSnap {
        match self {
            #[cfg(feature = "pipewire")]
            Audio::Live(engine) => {
                let snap = engine.snapshot();
                if let Some(pull) = pull {
                    let mut left = [0.0f32; SCOPE_FRAMES];
                    let mut right = [0.0f32; SCOPE_FRAMES];
                    if pull.take_master {
                        let count = engine.pop_master_scope(&mut left, &mut right);
                        pull.master_l.extend_from_slice(&left[..count]);
                        pull.master_r.extend_from_slice(&right[..count]);
                    } else {
                        engine.discard_master_scope();
                    }
                    if pull.take_strips {
                        for (id, slot) in &snap.strip_slots {
                            let count =
                                engine.pop_strip_scope(*slot as usize, &mut left, &mut right);
                            if count == 0 {
                                continue;
                            }
                            pull.strips.push((
                                *id,
                                left[..count].to_vec(),
                                right[..count].to_vec(),
                            ));
                        }
                    } else {
                        engine.discard_strip_scopes();
                    }
                }
                LevelSnap {
                    master_peak: snap.master_peak,
                    master_rms: snap.master_rms,
                    master_clip: snap.master_clip,
                    strips: snap.strips,
                    strip_clips: snap.strip_clips,
                    strip_gr: snap.strip_gr,
                    strip_slots: snap.strip_slots,
                    strip_muted: snap.strip_muted,
                    master_gr: snap.master_gr,
                    master_limit_gr: snap.master_limit_gr,
                    xruns: snap.xruns,
                    listen_underruns: snap.listen_underruns,
                    listen_overruns: snap.listen_overruns,
                    listen_fill: snap.listen_fill,
                    listen_rate_fault: snap.listen_rate_fault,
                    null_cycles: snap.null_cycles,
                    short_cycles: snap.short_cycles,
                    nonfinite: snap.nonfinite,
                    quantum_changes: snap.quantum_changes,
                    peer_rates: snap.peer_rates.clone(),
                    double_capture: snap.double_capture.clone(),
                    sample_rate: snap.sample_rate,
                    quantum: snap.quantum,
                    catalog: snap.catalog,
                    sinks: snap.sinks,
                    default_source: snap.default_source,
                    catalog_ready: snap.catalog_ready,
                    strip_routes: snap.strip_routes,
                    mix_mic_listeners: snap.mix_mic_listeners,
                    publish_mix_minus: false,
                    mix_minus_exclude: Vec::new(),
                    mix_minus_known: false,
                    listen_exclude: Vec::new(),
                    listen_exclude_known: false,
                    record: snap.record,
                }
            }
            Audio::Remote(session) => {
                let snap = session.levels();
                if let Some(pull) = pull {
                    pull.from_service = true;
                    pull.reading = LoudnessReading {
                        momentary_lufs: snap.momentary_lufs,
                        short_term_lufs: snap.short_term_lufs,
                        integrated_lufs: snap.integrated_lufs,
                        peak_db: snap.sample_peak,
                    };
                    pull.master_l = snap.master_scope_l.clone();
                    pull.master_r = snap.master_scope_r.clone();
                    pull.strips = snap.strip_scopes.clone();
                }
                LevelSnap {
                    master_peak: snap.master_peak,
                    master_rms: snap.master_rms,
                    master_clip: snap.master_clip,
                    strips: snap.strips,
                    strip_clips: snap.strip_clips,
                    strip_gr: snap.strip_gr,
                    strip_slots: snap.strip_slots,
                    strip_muted: snap.strip_muted,
                    master_gr: snap.master_gr,
                    master_limit_gr: snap.master_limit_gr,
                    xruns: snap.xruns,
                    listen_underruns: snap.listen_underruns,
                    listen_overruns: snap.listen_overruns,
                    listen_fill: snap.listen_fill,
                    listen_rate_fault: snap.listen_rate_fault,
                    null_cycles: snap.null_cycles,
                    short_cycles: snap.short_cycles,
                    nonfinite: snap.nonfinite,
                    quantum_changes: snap.quantum_changes,
                    peer_rates: snap.peer_rates.clone(),
                    double_capture: snap.double_capture.clone(),
                    sample_rate: snap.sample_rate,
                    quantum: snap.quantum,
                    catalog: snap.catalog,
                    sinks: snap.sinks,
                    default_source: snap.default_source,
                    catalog_ready: snap.catalog_ready,
                    strip_routes: snap.strip_routes,
                    mix_mic_listeners: snap.mix_mic_listeners,
                    publish_mix_minus: snap.publish_mix_minus,
                    mix_minus_exclude: snap.mix_minus_exclude,
                    mix_minus_known: snap.mix_minus_known,
                    listen_exclude: snap.listen_exclude,
                    listen_exclude_known: snap.listen_exclude_known,
                    record: snap.record,
                }
            }
            Audio::Idle { .. } => {
                if let Some(pull) = pull {
                    let _ = (pull.take_master, pull.take_strips);
                }
                LevelSnap {
                    master_peak: f32::NEG_INFINITY,
                    master_rms: f32::NEG_INFINITY,
                    master_clip: 0,
                    strips: Vec::new(),
                    strip_clips: Vec::new(),
                    strip_gr: Vec::new(),
                    strip_slots: Vec::new(),
                    strip_muted: Vec::new(),
                    master_gr: 0.0,
                    master_limit_gr: 0.0,
                    xruns: 0,
                    listen_underruns: 0,
                    listen_overruns: 0,
                    listen_fill: 0,
                    listen_rate_fault: false,
                    null_cycles: 0,
                    short_cycles: 0,
                    nonfinite: 0,
                    quantum_changes: 0,
                    peer_rates: Vec::new(),
                    double_capture: Vec::new(),
                    sample_rate: 0,
                    quantum: 0,
                    catalog: Vec::new(),
                    sinks: Vec::new(),
                    default_source: None,
                    catalog_ready: false,
                    strip_routes: screenshot_routes(),
                    mix_mic_listeners: 0,
                    publish_mix_minus: false,
                    mix_minus_exclude: Vec::new(),
                    mix_minus_known: false,
                    listen_exclude: Vec::new(),
                    listen_exclude_known: false,
                    record: RecordStatus::idle(),
                }
            }
        }
    }

    fn scene_epoch(&self) -> Option<u64> {
        match self {
            Audio::Remote(session) => Some(session.levels().scene_epoch),
            _ => None,
        }
    }

    fn preset_epoch(&self) -> Option<u64> {
        match self {
            Audio::Remote(session) => Some(session.levels().preset_epoch),
            _ => None,
        }
    }

    fn fetch_scene(&self) -> Option<Scene> {
        match self {
            Audio::Remote(session) => session.hello().ok(),
            _ => None,
        }
    }

    fn reset_integrated(&self) {
        if let Audio::Remote(session) = self {
            let _ = session.reset_integrated();
        }
    }

    fn set_display(&self, lufs: bool, scope: bool, strips: Vec<u64>) {
        if let Audio::Remote(session) = self {
            session.set_display(omamix_pw::DisplayAsk {
                lufs,
                scope,
                strips,
            });
        }
    }

    fn submit_scene(&self, scene: &Scene) {
        match self {
            #[cfg(feature = "pipewire")]
            Audio::Live(engine) => engine.submit_scene(scene),
            Audio::Remote(session) => {
                let _ = session.submit(EngineCommand::ReplaceScene(Box::new(scene.clone())));
            }
            Audio::Idle { engine, .. } => {
                engine
                    .command_sender()
                    .submit(EngineCommand::ReplaceScene(Box::new(scene.clone())));
            }
        }
    }

    fn submit(&self, command: EngineCommand) {
        match self {
            #[cfg(feature = "pipewire")]
            Audio::Live(engine) => engine.command_sender().submit(command),
            Audio::Remote(session) => {
                let _ = session.submit(command);
            }
            Audio::Idle { engine, .. } => engine.command_sender().submit(command),
        }
    }

    fn shutdown(&mut self) {
        match self {
            #[cfg(feature = "pipewire")]
            Audio::Live(engine) => engine.shutdown(),
            Audio::Remote(session) => session.disconnect(),
            Audio::Idle { engine, .. } => {
                engine.command_sender().submit(EngineCommand::Shutdown);
            }
        }
    }
}

impl eframe::App for WindowHost {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        if self.preset_names.is_empty() {
            self.refresh_preset_names();
        }
        if self.shot_path.is_some() {
            ui.ctx().set_pixels_per_point(1.0);
        }
        let now = Instant::now();
        let dt = self
            .last_frame
            .map(|then| now.saturating_duration_since(then).as_secs_f32())
            .unwrap_or(0.0);
        self.last_frame = Some(now);
        self.sync_levels(dt);
        if self.setup_open {
            if std::env::var("OMAMIX_SETUP_FIXTURE")
                .ok()
                .filter(|value| !value.is_empty())
                .is_none()
            {
                self.refresh_setup_from_picker();
            }
            let default_source = self.picker.default_source().map(str::to_string);
            let captures = setup_devices_from_catalog(self.picker.catalog());
            let sinks = setup_devices_from_sinks(self.picker.sinks());
            let action = egui::CentralPanel::default()
                .show(ui, |ui| {
                    egui::ScrollArea::vertical()
                        .id_salt("omamix-setup")
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            ui::setup_panel(
                                ui,
                                ui::SetupView {
                                    captures: &captures,
                                    sinks: &sinks,
                                    default_source: default_source.as_deref(),
                                    state: &mut self.setup,
                                },
                            )
                        })
                        .inner
                })
                .inner;
            if action.confirm {
                self.confirm_setup(now);
            } else if action.skip {
                self.setup_open = false;
            }
            self.capture_shot(ui);
            ui.ctx().request_repaint_after(Duration::from_millis(33));
            return;
        }
        self.pull_remote_load(now);
        self.pull_remote_mutes(now);
        self.pull_remote_mix_minus(now);
        self.save_if_due(now);
        let mut changed = false;
        let mut commands = Vec::new();
        let sample_rate = self.rate();
        let latency_ms = self.picker.latency_ms(self.sample_rate, self.quantum);
        let sidechains = ui::duck_sidechain_choices(&self.picker.scene().strips);
        let master_view = ui::MasterView {
            fader_db: self.picker.scene().master.fader_db(),
            meters: &self.master,
            eq_enabled: self.picker.scene().master.eq_enabled,
            eq: self.picker.scene().master.eq,
            comp: self.picker.scene().master.comp,
            chain: &self.picker.scene().master.chain,
            comp_reduction_db: self.master_gr,
            limit_reduction_db: self.master_limit_gr,
            listen_rate_fault: self.listen_rate_fault,
            listen_trim_db: self.picker.scene().master.listen_trim_db(),
            null_cycles: self.null_cycles,
            short_cycles: self.short_cycles,
            nonfinite: self.nonfinite,
            quantum_changes: self.quantum_changes,
            quantum: self.quantum,
            double_capture: &self.double_capture,
            limit_ceiling_db: self.picker.scene().master.limit.ceiling_db(),
            limit_lookahead_ms: self.picker.scene().master.limit.lookahead_ms(),
            latency_ms,
            sample_rate,
            monitor_mix: self.picker.scene().master.monitor_mix,
            monitor_sink: &self.picker.scene().master.monitor_sink,
            sinks: self.picker.sinks(),
            ducking: &self.picker.scene().ducking,
            sidechains: &sidechains,
            show_lufs: self.picker.scene().master.show_lufs,
            show_scope: self.picker.scene().master.show_scope,
            show_spectrum: self.picker.scene().master.show_spectrum,
            spectrum: self.spectrum.bands(),
            strips: &self.picker.scene().strips,
            catalog: self.picker.catalog(),
            default_source: self.picker.default_source(),
            publish_mix_minus: self.picker.scene().master.publish_mix_minus,
            record: ui::RecordView {
                state: self.record.state,
                seconds: record_seconds(&self.record),
                path: &self.record.path,
                dropped: self.record.dropped,
                message: &self.record.message,
            },
            loudness: match &self.remote_reading {
                Some(reading) => LoudnessReading {
                    momentary_lufs: reading.momentary_lufs,
                    short_term_lufs: reading.short_term_lufs,
                    integrated_lufs: reading.integrated_lufs,
                    peak_db: reading.peak_db,
                },
                None => self.loudness.reading(),
            },
            scope: &self.master_wave,
        };
        let expand_strips = std::env::var("OMAMIX_EXPAND_STRIPS").ok().as_deref() == Some("1");
        let scroll_bottom = std::env::var("OMAMIX_SCROLL_LEFT").ok().as_deref() == Some("bottom");
        let master_edit = egui::Panel::right("omamix-master")
            .resizable(true)
            .default_size(ui::MASTER_SIDE_DEFAULT_WIDTH)
            .min_size(ui::MASTER_SIDE_MIN_WIDTH)
            .show(ui, |ui| {
                egui::ScrollArea::vertical()
                    .id_salt("omamix-master-scroll")
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        let edit = ui::master_panel(ui, master_view);
                        if scroll_bottom {
                            ui.scroll_to_cursor(Some(egui::Align::BOTTOM));
                        }
                        edit
                    })
                    .inner
            });
        if self
            .picker
            .set_master_fader(master_edit.inner.fader_db, now)
        {
            changed = true;
        }
        if self
            .picker
            .set_listen_trim(master_edit.inner.listen_trim_db, now)
        {
            changed = true;
        }
        if self
            .picker
            .set_monitor_mix(master_edit.inner.monitor_mix, now)
        {
            changed = true;
        }
        if self
            .picker
            .set_publish_mix_minus(master_edit.inner.publish_mix_minus, now)
        {
            changed = true;
        }
        if master_edit.inner.clear_clip {
            self.master_clip.clear();
            self.master.clip_lit = false;
            self.master.clip_on = false;
        }
        if master_edit.inner.record_toggle {
            let recording = matches!(
                self.record.state,
                RecordState::Recording | RecordState::Finishing
            );
            self.audio.submit(EngineCommand::SetRecord(!recording));
        }
        if master_edit.inner.monitor_sink != self.picker.scene().master.monitor_sink
            && self
                .picker
                .set_monitor_sink(&master_edit.inner.monitor_sink, now)
        {
            changed = true;
        }
        let duck = &master_edit.inner.duck;
        if self.picker.set_duck_enabled(duck.enabled, now) {
            changed = true;
        }
        if self.picker.set_duck_threshold(duck.threshold_db, now) {
            changed = true;
        }
        if self.picker.set_duck_depth(duck.depth_db, now) {
            changed = true;
        }
        if self.picker.set_duck_attack(duck.attack_ms, now) {
            changed = true;
        }
        if self.picker.set_duck_release(duck.release_ms, now) {
            changed = true;
        }
        if self.picker.set_duck_hold(duck.hold_ms, now) {
            changed = true;
        }
        if self.picker.set_duck_sidechain(&duck.sidechain, now) {
            changed = true;
        }
        if self.picker.set_show_lufs(master_edit.inner.show_lufs, now) {
            changed = true;
        }
        if master_edit.inner.reset_integrated {
            self.loudness.reset_integrated();
            self.audio.reset_integrated();
        }
        if self
            .picker
            .set_show_scope(master_edit.inner.show_scope, now)
        {
            changed = true;
        }
        if self
            .picker
            .set_show_spectrum(master_edit.inner.show_spectrum, now)
        {
            changed = true;
        }
        self.note_eq(
            None,
            &master_edit.inner.eq,
            now,
            &mut commands,
            &mut changed,
        );
        self.note_comp(
            None,
            &master_edit.inner.comp,
            now,
            &mut commands,
            &mut changed,
        );
        self.note_limit(&master_edit.inner.limit, now, &mut commands, &mut changed);
        self.note_chain(&master_edit.inner.chain, now, &mut commands, &mut changed);
        let copy = ui::mix_mic_copy(
            self.mix_mic_listeners,
            self.picker.scene().master.monitor_mix,
            self.picker
                .scene()
                .strips
                .iter()
                .any(|strip| strip.route_to_omamix),
        );
        egui::CentralPanel::default().show(ui, |ui| {
            egui::ScrollArea::both()
                .id_salt("omamix-left")
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    let detail = self.audio.detail();
                    let mic = ui::header_mic_from_scene(self.picker.scene());
                    let source_labels: Vec<String> = self
                        .picker
                        .catalog()
                        .iter()
                        .map(picker::choice_label)
                        .collect();
                    let source = match self.picker.selected() {
                        PickerChoice::Default => ui::BarSource::Default,
                        PickerChoice::Listed(index) => ui::BarSource::Listed(index),
                        PickerChoice::OtherDesktop => ui::BarSource::Other,
                    };
                    let source_caption = match source {
                        ui::BarSource::Default => "Default source".to_string(),
                        ui::BarSource::Other => "other desktop".to_string(),
                        ui::BarSource::Listed(index) => source_labels
                            .get(index)
                            .cloned()
                            .unwrap_or_else(|| "Default source".to_string()),
                    };
                    let bar = ui::window_bar(
                        ui,
                        ui::WindowBar {
                            engine: self.audio.name(),
                            attached: self.attached,
                            mic: &mic,
                            xruns: self.xruns,
                            detail: &detail,
                            mix_count: &copy.count,
                            listen_underruns: self.listen_underruns,
                            listen_overruns: self.listen_overruns,
                            listen_fill: self.listen_fill,
                            null_cycles: self.null_cycles,
                            short_cycles: self.short_cycles,
                            nonfinite: self.nonfinite,
                            quantum_changes: self.quantum_changes,
                            quantum: self.quantum,
                            double_capture: &self.double_capture,
                            nobody: copy.nobody,
                            routed: copy.routed,
                            retarget_note: &self.retarget_note,
                            save_note: &self.save_note,
                            preset_name: &mut self.preset_name,
                            preset_names: &self.preset_names,
                            preset_pick: self.preset_pick,
                            preset_note: &self.preset_note,
                            source_caption: &source_caption,
                            source_labels: &source_labels,
                            source,
                        },
                    );
                    if let Some(mute) = bar.mic_mute {
                        self.apply_header_mic(mute, now, &mut changed);
                    }
                    if bar.save_preset {
                        self.save_preset(now);
                    }
                    if bar.load_preset {
                        self.load_preset(now);
                    }
                    if bar.refresh_presets {
                        self.reload_preset_names(true);
                    }
                    self.preset_pick = bar.preset_pick;
                    if bar.refresh_sources {
                        let nodes = self.picker.catalog().to_vec();
                        let default_source = self.picker.default_source().map(str::to_string);
                        self.picker.refresh(nodes, default_source);
                    }
                    let choice = match bar.source {
                        ui::BarSource::Default => PickerChoice::Default,
                        ui::BarSource::Listed(index) => PickerChoice::Listed(index),
                        ui::BarSource::Other => PickerChoice::OtherDesktop,
                    };
                    if choice != self.picker.selected() {
                        self.picker.select(choice);
                    }
                    if bar.add_strip && self.picker.add(self.picker.selected(), now) {
                        changed = true;
                    }
                    let at_cap = self.picker.scene().strips.len() >= STRIP_SLOT_COUNT;
                    if let Some(action) = ui::app_offer_banner(ui, self.picker.offers(), at_cap) {
                        match action {
                            ui::AppOfferAction::Add(key) => {
                                if self.picker.add_offer(key, false, now) {
                                    changed = true;
                                }
                            }
                            ui::AppOfferAction::AddRoute(key) => {
                                if self.picker.add_offer(key, true, now) {
                                    changed = true;
                                }
                            }
                            ui::AppOfferAction::Dismiss(key) => {
                                self.picker.dismiss_offer(key);
                            }
                        }
                    }
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        let mut remove_id = None;
                        let strip_count = self.picker.scene().strips.len();
                        for index in 0..strip_count {
                            let Some(strip) = self.picker.scene().strips.get(index).cloned() else {
                                continue;
                            };
                            let id = strip.id.0;
                            let meters = self.meters_for(id);
                            let show_scope = self.picker.scene().master.show_scope;
                            let edit = {
                                let empty = Waveform::new();
                                let wave = self
                                    .strip_waves
                                    .iter()
                                    .find(|(have, _)| *have == id)
                                    .map(|(_, wave)| wave)
                                    .unwrap_or(&empty);
                                ui::strip_panel(
                                    ui,
                                    &strip,
                                    &meters,
                                    self.reduction_for(id),
                                    self.rate(),
                                    expand_strips,
                                    ui::StripFace {
                                        source_muted: self.source_muted(id),
                                        scope: if show_scope { Some(wave) } else { None },
                                        route: self
                                            .strip_routes
                                            .iter()
                                            .find(|(route_id, _)| *route_id == id)
                                            .map(|(_, state)| *state),
                                        monitor_mix: self.picker.scene().master.monitor_mix,
                                        peer_rate: self
                                            .peer_rates
                                            .iter()
                                            .find(|(rate_id, _)| *rate_id == id)
                                            .map(|(_, rate)| *rate)
                                            .unwrap_or(0),
                                        graph_rate: self.sample_rate,
                                        show_duck_tooltip: index == 0
                                            && std::env::var("OMAMIX_TOOLTIP_SHOT").ok().as_deref()
                                                == Some("1"),
                                        auto_route: self.picker.auto_route_on(id),
                                    },
                                )
                            };
                            if edit.clear_clip
                                && let Some((_, latch)) =
                                    self.strip_clips.iter_mut().find(|(have, _)| *have == id)
                            {
                                latch.clear();
                                if let Some((_, meters)) =
                                    self.strips.iter_mut().find(|(have, _)| *have == id)
                                {
                                    meters.clip_lit = false;
                                    meters.clip_on = false;
                                }
                            }
                            if edit.remove {
                                remove_id = Some(id);
                            }
                            if self.picker.set_fader(id, edit.fader_db, now) {
                                changed = true;
                            }
                            if self.picker.set_trim(id, edit.trim_db, now) {
                                changed = true;
                            }
                            if self.picker.set_mute(id, edit.mute, now) {
                                changed = true;
                            }
                            if self.picker.set_solo(id, edit.solo, now) {
                                changed = true;
                            }
                            if self.picker.set_route(id, edit.route_to_omamix, now) {
                                changed = true;
                            }
                            if self.picker.set_auto_route(id, edit.auto_route, now) {
                                changed = true;
                            }
                            if self.picker.set_duck_exclude(id, edit.duck_exclude, now) {
                                changed = true;
                            }
                            if self
                                .picker
                                .set_mix_minus_exclude(id, edit.mix_minus_exclude, now)
                            {
                                changed = true;
                            }
                            if self.picker.set_listen_exclude(id, edit.listen_exclude, now) {
                                changed = true;
                            }
                            if self.picker.set_strip_nr_enabled(id, edit.nr.enabled, now) {
                                changed = true;
                            }
                            if self.picker.set_strip_nr_mix(id, edit.nr.mix, now) {
                                changed = true;
                            }
                            if let Some(update) = self.picker.set_pan(id, edit.pan, now) {
                                changed = true;
                                if let Some(slot) = self.slot_for(id) {
                                    self.audio
                                        .submit(EngineCommand::SetStripParam { slot, update });
                                }
                            }
                            self.note_eq(Some(id), &edit.eq, now, &mut commands, &mut changed);
                            self.note_comp(Some(id), &edit.comp, now, &mut commands, &mut changed);
                        }
                        if let Some(id) = remove_id
                            && self.picker.remove(id, now)
                        {
                            changed = true;
                        }
                    });
                    if scroll_bottom {
                        ui.scroll_to_cursor(Some(egui::Align::BOTTOM));
                    }
                });
        });
        if changed {
            self.pull_remote_mutes(now);
            for command in commands {
                self.submit_effect(command);
            }
            self.push_scene();
        }
        self.capture_shot(ui);
        let now_secs = self.clock.elapsed().as_secs_f32();
        let clip_active = self.master_clip.is_active(now_secs)
            || self
                .strip_clips
                .iter()
                .any(|(_, latch)| latch.is_active(now_secs));
        let wait = if clip_active { 16 } else { 33 };
        ui.ctx().request_repaint_after(Duration::from_millis(wait));
    }

    fn on_exit(&mut self) {
        self.save_now();
        self.audio.shutdown();
    }
}

fn load_epoch_moved(seen: Option<u64>, now: u64) -> Option<bool> {
    match seen {
        None => None,
        Some(have) if have == now => Some(false),
        Some(_) => Some(true),
    }
}

fn seen_load_after(seen: Option<u64>, now: u64, fetched: bool) -> Option<u64> {
    match load_epoch_moved(seen, now) {
        None => Some(now),
        Some(false) => seen,
        Some(true) if fetched => Some(now),
        Some(true) => seen,
    }
}

fn write_ppm(path: &str, width: usize, height: usize, rgba: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut file = std::fs::File::create(path)?;
    write!(file, "P6\n{width} {height}\n255\n")?;
    let mut rgb = Vec::with_capacity(width.saturating_mul(height).saturating_mul(3));
    for pixel in rgba.chunks_exact(4) {
        rgb.extend_from_slice(&pixel[..3]);
    }
    file.write_all(&rgb)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use omamix_core::route::SourceKind;

    use super::{gui_preset_scene, load_epoch_moved, preset_refresh_note, seen_load_after};
    use crate::ui;

    #[test]
    fn preset_refresh_note_lists_scenes_dir_when_empty() {
        let dir = "/tmp/omamix-example/scenes";
        assert_eq!(preset_refresh_note(0, dir), format!("no presets in {dir}"));
    }

    #[test]
    fn gui_preset_load_does_not_add_default_strip() {
        let dir = omamix_core::test_temp_dir("window-gui_preset_load_does_not_add_default_strip");
        let _ = std::fs::remove_dir_all(&dir);
        let mut stored = omamix_core::graph::Scene::empty("preset");
        stored.strips.push(omamix_core::Strip::new(
            3,
            "mic",
            SourceKind::CaptureDevice {
                node_name: "node-a".into(),
            },
        ));
        omamix_core::save_scene_preset_at("desk", &stored, Some(dir.as_os_str()), None).unwrap();
        let scene = gui_preset_scene("desk", Some(dir.as_os_str()), None).unwrap();
        assert_eq!(scene.strips.len(), 1);
        assert!(matches!(
            scene.strips[0].source,
            SourceKind::CaptureDevice { ref node_name } if node_name == "node-a"
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn leave_out_of_listen_checkbox_starts_off() {
        use omamix_core::route::{RouteKey, SourceKind};
        let strip = omamix_core::Strip::new(
            4,
            "call",
            SourceKind::Application(RouteKey::new("call", "call")),
        );
        let ctx = egui::Context::default();
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::pos2(0.0, 0.0),
                egui::vec2(1280.0, 720.0),
            )),
            ..Default::default()
        };
        let mut output = ctx.run_ui(raw, |ui| {
            let edit = ui::strip_panel(
                ui,
                &strip,
                &ui::StripMeters::silent(),
                0.0,
                48_000,
                false,
                ui::StripFace {
                    source_muted: false,
                    scope: None,
                    route: None,
                    monitor_mix: false,
                    peer_rate: 0,
                    graph_rate: 0,
                    show_duck_tooltip: false,
                    auto_route: false,
                },
            );
            assert!(!edit.listen_exclude);
            assert!(!edit.mix_minus_exclude);
            assert!(!edit.duck_exclude);
        });
        output.textures_delta.clear();
        let mut scene = omamix_core::Scene::empty("window");
        scene.strips.push(strip);
        let mut picker = crate::picker::Picker::from_scene(scene);
        let now = std::time::Instant::now();
        assert!(picker.set_listen_exclude(4, true, now));
        assert!(picker.scene().strips[0].listen_exclude);
        assert!(!picker.set_listen_exclude(4, true, now));
    }

    #[test]
    fn load_epoch_helper_adopts_only_a_moved_epoch() {
        assert_eq!(load_epoch_moved(None, 1), None);
        assert_eq!(seen_load_after(None, 1, false), Some(1));
        assert_eq!(load_epoch_moved(Some(1), 1), Some(false));
        assert_eq!(seen_load_after(Some(1), 1, false), Some(1));
        assert_eq!(load_epoch_moved(Some(1), 2), Some(true));
        assert_eq!(seen_load_after(Some(1), 2, true), Some(2));
        assert_eq!(seen_load_after(Some(1), 2, false), Some(1));
    }
}
