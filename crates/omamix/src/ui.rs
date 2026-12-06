use eframe::egui;
use omamix_core::Strip;
use omamix_core::comp::{
    COMP_ATTACK_MAX_MS, COMP_ATTACK_MIN_MS, COMP_MAKEUP_MAX_DB, COMP_MAKEUP_MIN_DB, COMP_RATIO_MAX,
    COMP_RATIO_MIN, COMP_RELEASE_MAX_MS, COMP_RELEASE_MIN_MS, COMP_THRESHOLD_MAX_DB,
    COMP_THRESHOLD_MIN_DB, CompSettings,
};
use omamix_core::db::{format_db, parse_db_label};
use omamix_core::desktop_route::RouteState;
use omamix_core::device_role::{self, resolved_capture_node};
use omamix_core::duck::{
    DUCK_ATTACK_MAX_MS, DUCK_ATTACK_MIN_MS, DUCK_DEPTH_MAX_DB, DUCK_DEPTH_MIN_DB, DUCK_HOLD_MAX_MS,
    DUCK_HOLD_MIN_MS, DUCK_RELEASE_MAX_MS, DUCK_RELEASE_MIN_MS, DUCK_THRESHOLD_MAX_DB,
    DUCK_THRESHOLD_MIN_DB, Ducking,
};
use omamix_core::effect::{MasterChain, reorder_move_enabled};
use omamix_core::eq::{
    EQ_BAND_HZ, EQ_BANDS, EQ_GAIN_MAX_DB, EQ_GAIN_MIN_DB, EqSettings, HPF_MAX_HZ, HPF_MIN_HZ,
};
use omamix_core::fader::{self, FADER_MAX_DB, FADER_MIN_DB};
use omamix_core::graph::{
    INPUT_GAIN_MAX_DB, INPUT_GAIN_MIN_DB, LISTEN_TRIM_MAX_DB, LISTEN_TRIM_MIN_DB,
    capture_sidechain_role, sanitize_listen_trim_db,
};
use omamix_core::limit::{
    LIMIT_CEILING_DEFAULT_DB, LIMIT_CEILING_MAX_DB, LIMIT_CEILING_MIN_DB,
    LIMIT_LOOKAHEAD_DEFAULT_MS, LIMIT_LOOKAHEAD_MAX_MS, LIMIT_LOOKAHEAD_MIN_MS,
};
use omamix_core::loudness::{self, LoudnessReading};
use omamix_core::meter::{METER_BAR_FLOOR_DB, MeterDisplay};
use omamix_core::route::{ListedNode, ListedSink, SourceKind};
use omamix_core::setup::{self, MicChoice, SetupDevice, SetupState};

/// Minimum width of one strip column in the mixer row.
pub const STRIP_PANEL_MIN_WIDTH: f32 = 168.0;
/// Column width for the ten-band EQ in the master side panel.
pub const MASTER_EQ_BAND_WIDTH: f32 = 33.0;
/// Fader width inside each master EQ band column.
pub const MASTER_EQ_FADER_WIDTH: f32 = 24.0;
/// Minimum outer width of the master side panel (includes frame margins).
pub const MASTER_SIDE_MIN_WIDTH: f32 = 432.0;
/// Default outer width of the master side panel at the default window size.
pub const MASTER_SIDE_DEFAULT_WIDTH: f32 = 448.0;
/// Default window width: master panel plus one strip and layout margin.
pub const WINDOW_MIN_WIDTH: f32 = MASTER_SIDE_MIN_WIDTH + STRIP_PANEL_MIN_WIDTH + 32.0;
const SCOPE_VIEW: usize = 1024;

pub struct Waveform {
    left: Vec<f32>,
    right: Vec<f32>,
}

impl Waveform {
    pub fn new() -> Self {
        Self {
            left: Vec::new(),
            right: Vec::new(),
        }
    }

    pub fn clear(&mut self) {
        self.left.clear();
        self.right.clear();
    }

    pub fn is_empty(&self) -> bool {
        self.left.is_empty()
    }

    pub fn replace(&mut self, left: &[f32], right: &[f32]) {
        self.clear();
        self.push(left, right);
    }

    pub fn push(&mut self, left: &[f32], right: &[f32]) {
        let count = left.len().min(right.len());
        if count == 0 {
            return;
        }
        if count >= SCOPE_VIEW {
            self.left.clear();
            self.right.clear();
            let start = count - SCOPE_VIEW;
            self.left.extend_from_slice(&left[start..count]);
            self.right.extend_from_slice(&right[start..count]);
            return;
        }
        self.left.extend_from_slice(&left[..count]);
        self.right.extend_from_slice(&right[..count]);
        let extra = self.left.len().saturating_sub(SCOPE_VIEW);
        if extra > 0 {
            self.left.drain(..extra);
            self.right.drain(..extra);
        }
    }

    fn left(&self) -> &[f32] {
        &self.left
    }

    fn right(&self) -> &[f32] {
        &self.right
    }
}

#[derive(Clone)]
pub struct StripMeters {
    pub peak: MeterDisplay,
    pub rms_db: f32,
}

impl StripMeters {
    pub fn silent() -> Self {
        Self {
            peak: MeterDisplay::new(),
            rms_db: f32::NEG_INFINITY,
        }
    }
}

pub const HEADER_MIC_OFF: &str = "Mic mute";
pub const HEADER_MIC_ON: &str = "Mic muted";
pub const HEADER_MIC_PICK: &str = "pick the mic strip's M";

pub struct HeaderMic {
    pub mute: bool,
    pub note: String,
}

pub fn header_mic_from_scene(scene: &omamix_core::Scene) -> HeaderMic {
    match omamix_core::graph::resolve_mic_strip(&scene.strips, None) {
        Ok(index) => HeaderMic {
            mute: scene.strips[index].mute,
            note: String::new(),
        },
        Err(_) => HeaderMic {
            mute: false,
            note: HEADER_MIC_PICK.to_string(),
        },
    }
}

pub fn header_mic_control(ui: &mut egui::Ui, mic: &HeaderMic) -> Option<bool> {
    header_mic_widget(ui, mic).0
}

fn header_mic_widget(ui: &mut egui::Ui, mic: &HeaderMic) -> (Option<bool>, egui::Response) {
    if !mic.note.is_empty() {
        let response = ui.add_enabled(false, egui::Button::new(HEADER_MIC_OFF));
        ui.label(&mic.note);
        return (None, response);
    }
    let mut mute = mic.mute;
    let label = if mute { HEADER_MIC_ON } else { HEADER_MIC_OFF };
    let response = ui.toggle_value(&mut mute, label);
    let next = if response.changed() { Some(mute) } else { None };
    (next, response)
}

pub fn source_label(source: &SourceKind) -> String {
    match source {
        SourceKind::DefaultSource => "default source".to_string(),
        SourceKind::OtherDesktopAudio => "other desktop".to_string(),
        SourceKind::CaptureDevice { node_name } => node_name.clone(),
        SourceKind::Application(key) => {
            if key.media_name.is_empty() {
                format!("{} ({})", key.application_name, key.binary)
            } else {
                format!("{} / {}", key.application_name, key.media_name)
            }
        }
    }
}

pub struct EqEdit {
    pub enabled: bool,
    pub reset: bool,
    pub hpf_enabled: bool,
    pub hpf_hz: f32,
    pub bands: [f32; EQ_BANDS],
}

pub struct CompEdit {
    pub enabled: bool,
    pub threshold_db: f32,
    pub ratio: f32,
    pub attack_ms: f32,
    pub release_ms: f32,
    pub makeup_db: f32,
}

pub struct LimitEdit {
    pub ceiling_db: f32,
    pub lookahead_ms: f32,
}

pub struct ChainEdit {
    pub bypass: Vec<bool>,
    pub move_up: Option<usize>,
    pub move_down: Option<usize>,
}

pub struct NrEdit {
    pub enabled: bool,
    pub mix: f32,
}

pub struct StripEdit {
    pub fader_db: f32,
    pub trim_db: f32,
    pub pan: f32,
    pub mute: bool,
    pub solo: bool,
    pub route_to_omamix: bool,
    pub duck_exclude: bool,
    pub mix_minus_exclude: bool,
    pub remove: bool,
    pub nr: NrEdit,
    pub eq: EqEdit,
    pub comp: CompEdit,
}

pub struct DuckEdit {
    pub enabled: bool,
    pub threshold_db: f32,
    pub depth_db: f32,
    pub attack_ms: f32,
    pub release_ms: f32,
    pub hold_ms: f32,
    pub sidechain: String,
}

pub struct DuckChoice {
    pub role: String,
    pub label: String,
}

pub struct MasterEdit {
    pub fader_db: f32,
    pub listen_trim_db: f32,
    pub monitor_mix: bool,
    pub monitor_sink: String,
    pub eq: EqEdit,
    pub comp: CompEdit,
    pub limit: LimitEdit,
    pub chain: ChainEdit,
    pub duck: DuckEdit,
    pub show_lufs: bool,
    pub show_scope: bool,
    pub reset_integrated: bool,
    pub publish_mix_minus: bool,
}

pub struct MasterView<'a> {
    pub fader_db: f32,
    pub meters: &'a StripMeters,
    pub eq_enabled: bool,
    pub eq: EqSettings,
    pub comp: CompSettings,
    pub chain: &'a MasterChain,
    pub comp_reduction_db: f32,
    pub limit_reduction_db: f32,
    pub limit_ceiling_db: f32,
    pub limit_lookahead_ms: f32,
    pub xruns: u64,
    pub listen_underruns: u64,
    pub listen_overruns: u64,
    pub listen_fill: u32,
    pub listen_rate_fault: bool,
    pub listen_trim_db: f32,
    pub null_cycles: u64,
    pub short_cycles: u64,
    pub nonfinite: u64,
    pub quantum_changes: u64,
    pub double_capture: &'a [String],
    pub latency_ms: f32,
    pub sample_rate: u32,
    pub monitor_mix: bool,
    pub monitor_sink: &'a str,
    pub sinks: &'a [ListedSink],
    pub ducking: &'a Ducking,
    pub sidechains: &'a [DuckChoice],
    pub show_lufs: bool,
    pub show_scope: bool,
    pub loudness: LoudnessReading,
    pub scope: &'a Waveform,
    pub strips: &'a [Strip],
    pub catalog: &'a [ListedNode],
    pub default_source: Option<&'a str>,
    pub publish_mix_minus: bool,
}

pub struct StripFace<'a> {
    pub source_muted: bool,
    pub scope: Option<&'a Waveform>,
    pub route: Option<RouteState>,
    pub monitor_mix: bool,
    pub peer_rate: u32,
    pub graph_rate: u32,
}

pub fn strip_panel(
    ui: &mut egui::Ui,
    strip: &Strip,
    meters: &StripMeters,
    reduction_db: f32,
    sample_rate: u32,
    expand_effects: bool,
    face: StripFace<'_>,
) -> StripEdit {
    let source_muted = face.source_muted;
    let route = face.route;
    let monitor_mix = face.monitor_mix;
    let show_scope = face.scope.is_some();
    let empty = Waveform::new();
    let scope = face.scope.unwrap_or(&empty);
    let mut edit = StripEdit {
        fader_db: strip.fader_db,
        trim_db: strip.input_gain_db,
        pan: strip.pan,
        mute: strip.mute,
        solo: strip.solo,
        route_to_omamix: strip.route_to_omamix,
        duck_exclude: strip.duck_exclude,
        mix_minus_exclude: strip.mix_minus_exclude,
        remove: false,
        nr: NrEdit {
            enabled: strip.nr_enabled,
            mix: strip.nr_mix,
        },
        eq: eq_edit(strip.eq_enabled, strip.eq),
        comp: comp_edit(strip.comp),
    };
    ui.group(|ui| {
        ui.set_min_width(STRIP_PANEL_MIN_WIDTH);
        ui.vertical(|ui| {
            strip_header(ui, &strip.name, source_muted);
            ui.label(source_label(&strip.source));
            let peer = omamix_core::capture_warn::peer_rate_line(face.peer_rate, face.graph_rate);
            if !peer.is_empty() {
                ui.label(peer);
            }
            if matches!(strip.source, SourceKind::Application(_)) {
                ui.checkbox(&mut edit.route_to_omamix, "Route to omamix");
            }
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                meter_column(ui, meters);
                ui.vertical(|ui| {
                    ui.label("level");
                    let response = db_fader(ui, &mut edit.fader_db);
                    fader_db_readout(ui, &mut edit.fader_db, &response, FaderInputKind::Channel);
                });
                ui.vertical(|ui| {
                    ui.label("trim");
                    let response = trim_fader(ui, &mut edit.trim_db);
                    fader_db_readout(ui, &mut edit.trim_db, &response, FaderInputKind::Trim);
                });
            });
            ui.label(format!(
                "peak {}  rms {}",
                format_db(meters.peak.peak_db()),
                format_db(meters.rms_db)
            ));
            if show_scope {
                ui.label("scope");
                scope_plot(ui, scope, STRIP_PANEL_MIN_WIDTH - 16.0, 64.0);
            }
            ui.horizontal(|ui| {
                ui.label("pan");
                let pan_resp = ui.add(
                    egui::Slider::new(&mut edit.pan, -1.0..=1.0)
                        .step_by(0.05)
                        .show_value(false),
                );
                if pan_resp.double_clicked() {
                    edit.pan = 0.0;
                }
                ui.label(format_pan(edit.pan));
            });
            ui.horizontal(|ui| {
                ui.toggle_value(&mut edit.mute, "M");
                ui.toggle_value(&mut edit.solo, "S");
                if ui.button("Remove").clicked() {
                    edit.remove = true;
                }
            });
            if matches!(strip.source, SourceKind::Application(_))
                && let Some(state) = route
            {
                ui.label(route_status_line(state));
                if state == RouteState::Routed && !monitor_mix {
                    ui.label(
                        "Listen is off, so you will not hear this app. Mix Mic still gets it.",
                    );
                }
            }
            ui.horizontal(|ui| {
                ui.checkbox(&mut edit.duck_exclude, "Exclude");
                ui.checkbox(&mut edit.mix_minus_exclude, "Exclude from mix minus");
            });
            let effects =
                egui::CollapsingHeader::new("Effects").id_salt(("strip-effects", strip.id.0));
            let effects = if expand_effects {
                effects.default_open(true)
            } else {
                effects
            };
            effects.show(ui, |ui| {
                ui.set_min_width(420.0);
                ui.checkbox(&mut edit.nr.enabled, "Noise reduction");
                ui.horizontal(|ui| {
                    ui.label("mix");
                    ui.add(
                        egui::Slider::new(&mut edit.nr.mix, 0.0..=1.0)
                            .step_by(0.05)
                            .fixed_decimals(2),
                    );
                });
                eq_controls(ui, strip.id.0, &mut edit.eq, sample_rate, EqLayout::Strip);
                comp_controls(ui, strip.id.0, &mut edit.comp);
                ui.label(format!("gain reduction {}", format_db(reduction_db)));
            });
        });
    });
    edit
}

fn sink_picker(ui: &mut egui::Ui, sink: &mut String, sinks: &[ListedSink]) {
    let caption = sink_caption(sink, sinks);
    egui::ComboBox::from_id_salt("monitor-sink")
        .selected_text(caption)
        .show_ui(ui, |ui| {
            if ui.selectable_label(sink.is_empty(), "None").clicked() {
                sink.clear();
            }
            if ui
                .selectable_label(sink == "default", "Default sink")
                .clicked()
            {
                *sink = "default".to_string();
            }
            for item in sinks {
                let label = sink_label(item);
                if ui
                    .selectable_label(sink == &item.node_name, label)
                    .clicked()
                {
                    *sink = item.node_name.clone();
                }
            }
        });
}

fn sink_label(sink: &ListedSink) -> String {
    if sink.description.is_empty() {
        sink.node_name.clone()
    } else {
        format!("{} ({})", sink.description, sink.node_name)
    }
}

fn strip_header(ui: &mut egui::Ui, name: &str, source_muted: bool) {
    ui.horizontal(|ui| {
        ui.set_min_height(22.0);
        ui.strong(name);
        ui.add_space(8.0);
        let (rect, _) = ui.allocate_exact_size(egui::vec2(58.0, 16.0), egui::Sense::hover());
        if source_muted {
            paint_muted_badge(ui, rect);
        }
    });
}

fn paint_muted_badge(ui: &egui::Ui, rect: egui::Rect) {
    let painter = ui.painter();
    painter.rect_filled(
        rect,
        egui::CornerRadius::same(3),
        egui::Color32::from_rgb(148, 36, 40),
    );
    painter.text(
        rect.center(),
        egui::Align2::CENTER_CENTER,
        "MUTED",
        egui::FontId::proportional(12.0),
        egui::Color32::from_rgb(255, 244, 236),
    );
}

pub fn master_panel(ui: &mut egui::Ui, view: MasterView<'_>) -> MasterEdit {
    let mut edit = MasterEdit {
        fader_db: view.fader_db,
        listen_trim_db: view.listen_trim_db,
        monitor_mix: view.monitor_mix,
        monitor_sink: view.monitor_sink.to_string(),
        eq: eq_edit(view.eq_enabled, view.eq),
        comp: comp_edit(view.comp),
        limit: limit_edit(view.limit_ceiling_db, view.limit_lookahead_ms),
        chain: ChainEdit {
            bypass: view
                .chain
                .blocks()
                .iter()
                .map(|block| block.bypassed())
                .collect(),
            move_up: None,
            move_down: None,
        },
        duck: duck_edit(view.ducking),
        show_lufs: view.show_lufs,
        show_scope: view.show_scope,
        reset_integrated: false,
        publish_mix_minus: view.publish_mix_minus,
    };
    ui.group(|ui| {
        let width = ui.available_width();
        ui.set_width(width);
        ui.vertical(|ui| {
            ui.set_width(width);
            ui.horizontal(|ui| {
                ui.strong("Master");
                ui.checkbox(&mut edit.show_lufs, "LUFS");
                ui.checkbox(&mut edit.show_scope, "Scope");
                ui.checkbox(&mut edit.publish_mix_minus, "Mix minus");
            });
            if edit.publish_mix_minus {
                ui.label("Point the call app at Mix Minus, not Mix Mic.");
            }
            ui.checkbox(&mut edit.monitor_mix, "Listen");
            ui.label("listen level");
            let response = listen_fader(ui, &mut edit.listen_trim_db);
            fader_db_readout(
                ui,
                &mut edit.listen_trim_db,
                &response,
                FaderInputKind::Listen,
            );
            ui.label(format!(
                "xruns {}   listen underruns {}   overruns {}   fill {}",
                view.xruns, view.listen_underruns, view.listen_overruns, view.listen_fill
            ));
            ui.label(format!(
                "null {}   short {}   nonfinite {}   quantum changes {}",
                view.null_cycles, view.short_cycles, view.nonfinite, view.quantum_changes
            ));
            if view.listen_rate_fault {
                ui.label("Listen rate does not match and cannot be resampled");
            }
            sink_picker(ui, &mut edit.monitor_sink, view.sinks);
            for app in view.double_capture {
                ui.label(format!(
                    "This app records both Mix Mic and the Listen output, so the mix is recorded twice and will sound phasey. Capture only Mix Mic. {app}"
                ));
            }
            for line in listen_lines(
                edit.monitor_mix,
                &edit.monitor_sink,
                view.sinks,
                view.strips,
                view.catalog,
                view.default_source,
            ) {
                ui.label(line);
            }
            duck_controls(ui, &mut edit.duck, view.sidechains);
            ui.label("mix");
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                meter_column(ui, view.meters);
                ui.vertical(|ui| {
                    ui.label("level");
                    let response = db_fader(ui, &mut edit.fader_db);
                    fader_db_readout(ui, &mut edit.fader_db, &response, FaderInputKind::Channel);
                });
            });
            ui.label(format!(
                "peak {}  rms {}",
                format_db(view.meters.peak.peak_db()),
                format_db(view.meters.rms_db)
            ));
            if view.show_lufs && lufs_readout(ui, view.loudness) {
                edit.reset_integrated = true;
            }
            if view.show_scope {
                ui.label("scope");
                let width = ui.available_width();
                scope_plot(ui, view.scope, width, 48.0);
            }
            egui::CollapsingHeader::new("EQ")
                .id_salt("master-eq")
                .default_open(true)
                .show(ui, |ui| {
                    eq_controls(
                        ui,
                        u64::MAX,
                        &mut edit.eq,
                        view.sample_rate,
                        EqLayout::Master,
                    );
                });
            ui.label("Chain");
            chain_rows(ui, view.chain, &mut edit.chain);
            ui.label(format!("latency {:.1} ms", view.latency_ms));
            comp_controls(ui, u64::MAX - 1, &mut edit.comp);
            ui.label(format!(
                "gain reduction {} / {}",
                format_db(view.comp_reduction_db),
                format_db(view.limit_reduction_db)
            ));
            limit_controls(ui, u64::MAX - 2, &mut edit.limit);
            ui.label(format!("xruns {}", view.xruns));
        });
    });
    edit
}

fn eq_edit(enabled: bool, settings: EqSettings) -> EqEdit {
    EqEdit {
        enabled,
        reset: false,
        hpf_enabled: settings.hpf_enabled(),
        hpf_hz: settings.hpf_hz(),
        bands: settings.band_db(),
    }
}

fn duck_edit(ducking: &Ducking) -> DuckEdit {
    DuckEdit {
        enabled: ducking.enabled(),
        threshold_db: ducking.threshold_db(),
        depth_db: ducking.depth_db(),
        attack_ms: ducking.attack_ms(),
        release_ms: ducking.release_ms(),
        hold_ms: ducking.hold_ms(),
        sidechain: ducking.sidechain().to_string(),
    }
}

pub fn duck_sidechain_choices(strips: &[Strip]) -> Vec<DuckChoice> {
    let mut choices = vec![DuckChoice {
        role: String::new(),
        label: "Auto".to_string(),
    }];
    for strip in strips {
        let Some(role) = capture_sidechain_role(&strip.source) else {
            continue;
        };
        choices.push(DuckChoice {
            role,
            label: format!("{} ({})", strip.name, source_label(&strip.source)),
        });
    }
    choices
}

fn duck_controls(ui: &mut egui::Ui, edit: &mut DuckEdit, choices: &[DuckChoice]) {
    ui.push_id("ducking", |ui| {
        ui.checkbox(&mut edit.enabled, "Ducking");
        let caption = choices
            .iter()
            .find(|choice| choice.role == edit.sidechain)
            .map(|choice| choice.label.as_str())
            .unwrap_or("Auto");
        ui.horizontal(|ui| {
            ui.label("Sidechain");
            egui::ComboBox::from_id_salt("duck-sidechain")
                .selected_text(caption)
                .show_ui(ui, |ui| {
                    for choice in choices {
                        if ui
                            .selectable_label(edit.sidechain == choice.role, choice.label.as_str())
                            .clicked()
                        {
                            edit.sidechain = choice.role.clone();
                        }
                    }
                });
        });
        range_slider(
            ui,
            "threshold",
            &mut edit.threshold_db,
            DUCK_THRESHOLD_MIN_DB..=DUCK_THRESHOLD_MAX_DB,
            " dB",
        );
        range_slider(
            ui,
            "depth",
            &mut edit.depth_db,
            DUCK_DEPTH_MIN_DB..=DUCK_DEPTH_MAX_DB,
            " dB",
        );
        range_slider(
            ui,
            "attack",
            &mut edit.attack_ms,
            DUCK_ATTACK_MIN_MS..=DUCK_ATTACK_MAX_MS,
            " ms",
        );
        range_slider(
            ui,
            "release",
            &mut edit.release_ms,
            DUCK_RELEASE_MIN_MS..=DUCK_RELEASE_MAX_MS,
            " ms",
        );
        range_slider(
            ui,
            "hold",
            &mut edit.hold_ms,
            DUCK_HOLD_MIN_MS..=DUCK_HOLD_MAX_MS,
            " ms",
        );
    });
}

fn limit_edit(ceiling_db: f32, lookahead_ms: f32) -> LimitEdit {
    LimitEdit {
        ceiling_db,
        lookahead_ms,
    }
}

fn comp_edit(settings: CompSettings) -> CompEdit {
    CompEdit {
        enabled: settings.enabled(),
        threshold_db: settings.threshold_db(),
        ratio: settings.ratio(),
        attack_ms: settings.attack_ms(),
        release_ms: settings.release_ms(),
        makeup_db: settings.makeup_db(),
    }
}

#[derive(Clone, Copy)]
enum EqLayout {
    Strip,
    Master,
}

fn eq_controls(
    ui: &mut egui::Ui,
    salt: u64,
    edit: &mut EqEdit,
    sample_rate: u32,
    layout: EqLayout,
) {
    let started_bands = edit.bands;
    let started_hpf = edit.hpf_enabled;
    let started_hz = edit.hpf_hz;
    let (band_w, fader_w) = match layout {
        EqLayout::Strip => (40.0, 28.0),
        EqLayout::Master => (MASTER_EQ_BAND_WIDTH, MASTER_EQ_FADER_WIDTH),
    };
    ui.horizontal(|ui| {
        ui.checkbox(&mut edit.enabled, "EQ");
        if ui.button("Flat").clicked() {
            edit.reset = true;
        }
    });
    ui.horizontal(|ui| {
        ui.checkbox(&mut edit.hpf_enabled, "High-pass");
        let slider_w = ui.available_width().max(80.0);
        ui.add_sized(
            [slider_w, ui.spacing().interact_size.y],
            egui::Slider::new(&mut edit.hpf_hz, HPF_MIN_HZ..=HPF_MAX_HZ)
                .suffix(" Hz")
                .text("cutoff"),
        );
    });
    ui.horizontal(|ui| {
        for (index, hz) in EQ_BAND_HZ.iter().enumerate() {
            ui.push_id((salt, index), |ui| {
                ui.vertical(|ui| {
                    ui.set_width(band_w);
                    ui.label(band_caption(*hz));
                    let inactive = EqSettings::flat(sample_rate).band_disabled(index);
                    let response = band_fader(ui, &mut edit.bands[index], !inactive, fader_w);
                    fader_eq_readout(ui, &mut edit.bands[index], &response);
                });
            });
        }
    });
    let curve_moved =
        edit.bands != started_bands || edit.hpf_enabled != started_hpf || edit.hpf_hz != started_hz;
    if curve_moved {
        edit.enabled = true;
    }
}

fn band_caption(hz: f32) -> String {
    if hz >= 1000.0 {
        format!("{:.0}k", hz / 1000.0)
    } else if hz < 100.0 {
        format!("{hz:.1}")
    } else {
        format!("{hz:.0}")
    }
}

fn band_fader(ui: &mut egui::Ui, db: &mut f32, active: bool, width: f32) -> egui::Response {
    let height = 120.0;
    let (rect, response) =
        ui.allocate_exact_size(egui::vec2(width, height), egui::Sense::click_and_drag());
    if !db.is_finite() {
        *db = 0.0;
    }
    *db = db.clamp(EQ_GAIN_MIN_DB, EQ_GAIN_MAX_DB);
    if active {
        if response.clicked() || response.drag_started() {
            response.request_focus();
        }
        if response.double_clicked() {
            *db = FaderInputKind::EqBand.clamp_value(fader::home_db());
        }
        lock_fader_focus(ui, &response);
        apply_fader_keys(ui, &response, db, FaderInputKind::EqBand);
        if response.dragged() {
            let span = EQ_GAIN_MAX_DB - EQ_GAIN_MIN_DB;
            let delta = response.drag_delta().y;
            if delta.is_finite() && delta != 0.0 {
                *db = (*db - delta / height * span).clamp(EQ_GAIN_MIN_DB, EQ_GAIN_MAX_DB);
            }
        }
        db_type_open_on_ctrl(ui, &response);
    }
    let focused = active && response.has_focus();
    paint_fader(ui, rect, *db, EQ_GAIN_MIN_DB, EQ_GAIN_MAX_DB, focused);
    response.on_hover_text(FADER_INPUT_HINT)
}

fn limit_controls(ui: &mut egui::Ui, salt: u64, edit: &mut LimitEdit) {
    ui.push_id(("limit", salt), |ui| {
        ui.label("Limiter");
        range_slider(
            ui,
            "ceiling",
            &mut edit.ceiling_db,
            LIMIT_CEILING_MIN_DB..=LIMIT_CEILING_MAX_DB,
            " dBTP",
        );
        range_slider(
            ui,
            "lookahead",
            &mut edit.lookahead_ms,
            LIMIT_LOOKAHEAD_MIN_MS..=LIMIT_LOOKAHEAD_MAX_MS,
            " ms",
        );
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            if ui.button("ceiling default").clicked() {
                edit.ceiling_db = LIMIT_CEILING_DEFAULT_DB;
            }
            if ui.button("lookahead default").clicked() {
                edit.lookahead_ms = LIMIT_LOOKAHEAD_DEFAULT_MS;
            }
        });
    });
}

fn comp_controls(ui: &mut egui::Ui, salt: u64, edit: &mut CompEdit) {
    ui.push_id(("comp", salt), |ui| {
        ui.checkbox(&mut edit.enabled, "Compressor");
        range_slider(
            ui,
            "threshold",
            &mut edit.threshold_db,
            COMP_THRESHOLD_MIN_DB..=COMP_THRESHOLD_MAX_DB,
            " dB",
        );
        range_slider(
            ui,
            "ratio",
            &mut edit.ratio,
            COMP_RATIO_MIN..=COMP_RATIO_MAX,
            ":1",
        );
        range_slider(
            ui,
            "attack",
            &mut edit.attack_ms,
            COMP_ATTACK_MIN_MS..=COMP_ATTACK_MAX_MS,
            " ms",
        );
        range_slider(
            ui,
            "release",
            &mut edit.release_ms,
            COMP_RELEASE_MIN_MS..=COMP_RELEASE_MAX_MS,
            " ms",
        );
        range_slider(
            ui,
            "makeup",
            &mut edit.makeup_db,
            COMP_MAKEUP_MIN_DB..=COMP_MAKEUP_MAX_DB,
            " dB",
        );
    });
}

fn range_slider(
    ui: &mut egui::Ui,
    name: &str,
    value: &mut f32,
    range: std::ops::RangeInclusive<f32>,
    suffix: &str,
) {
    ui.add(egui::Slider::new(value, range).text(name).suffix(suffix));
}

fn chain_rows(ui: &mut egui::Ui, chain: &MasterChain, edit: &mut ChainEdit) {
    let blocks = chain.blocks();
    for index in 0..blocks.len() {
        let (up_ok, down_ok) = reorder_move_enabled(blocks, index);
        ui.push_id(("chain", index), |ui| {
            ui.horizontal(|ui| {
                if index < edit.bypass.len() {
                    ui.checkbox(&mut edit.bypass[index], "bypass");
                }
                ui.label(blocks[index].kind_id());
                if up_ok && ui.button("Up").clicked() {
                    edit.move_up = Some(index);
                }
                if down_ok && ui.button("Down").clicked() {
                    edit.move_down = Some(index);
                }
            });
        });
    }
}

fn lufs_readout(ui: &mut egui::Ui, reading: LoudnessReading) -> bool {
    let integrated = match reading.integrated_lufs {
        Some(value) => loudness::format_lufs(value),
        None => loudness::format_lufs(f32::NEG_INFINITY),
    };
    let mut reset = false;
    ui.horizontal(|ui| {
        ui.label(format!(
            "M {} LUFS",
            loudness::format_lufs(reading.momentary_lufs)
        ));
        ui.label(format!(
            "S {} LUFS",
            loudness::format_lufs(reading.short_term_lufs)
        ));
        ui.label(format!("I {integrated} LUFS"));
    });
    ui.horizontal(|ui| {
        ui.label(format!("peak {}", format_db(reading.peak_db)));
        if ui.small_button("Reset I").clicked() {
            reset = true;
        }
    });
    reset
}

fn scope_plot(ui: &mut egui::Ui, wave: &Waveform, width: f32, height: f32) {
    let width = width.max(80.0).min(ui.available_width().max(80.0));
    let (rect, _) = ui.allocate_exact_size(egui::vec2(width, height), egui::Sense::hover());
    paint_scope(ui, rect, wave);
}

fn paint_scope(ui: &egui::Ui, rect: egui::Rect, wave: &Waveform) {
    let painter = ui.painter_at(rect);
    painter.rect_filled(
        rect,
        egui::CornerRadius::same(3),
        egui::Color32::from_rgb(24, 24, 28),
    );
    let inner = rect.shrink(3.0);
    let mid = inner.center().y;
    painter.hline(
        inner.x_range(),
        mid,
        egui::Stroke::new(1.0, egui::Color32::from_rgb(60, 60, 68)),
    );
    let left = wave.left();
    let right = wave.right();
    let count = left.len().min(right.len());
    if count < 2 || inner.width() < 2.0 {
        return;
    }
    let mut peak = 0.0f32;
    for index in 0..count {
        peak = peak.max(left[index].abs()).max(right[index].abs());
    }
    let scale = if peak > 1.0e-4 { peak } else { 1.0 };
    let columns = (inner.width() as usize).max(1);
    let step = (count / columns).max(1);
    let mut left_pts = Vec::new();
    let mut right_pts = Vec::new();
    let mut index = 0;
    while index < count {
        let x = inner.left() + (index as f32 / (count - 1) as f32) * inner.width();
        let y_l = mid - (left[index] / scale).clamp(-1.0, 1.0) * (inner.height() * 0.5);
        let y_r = mid - (right[index] / scale).clamp(-1.0, 1.0) * (inner.height() * 0.5);
        left_pts.push(egui::pos2(x, y_l));
        right_pts.push(egui::pos2(x, y_r));
        index += step;
    }
    if let Some(last) = left.last() {
        let x = inner.right();
        let y_l = mid - (*last / scale).clamp(-1.0, 1.0) * (inner.height() * 0.5);
        let y_r =
            mid - (*right.last().unwrap_or(last) / scale).clamp(-1.0, 1.0) * (inner.height() * 0.5);
        if left_pts.last().is_none_or(|point| point.x < x - 0.5) {
            left_pts.push(egui::pos2(x, y_l));
            right_pts.push(egui::pos2(x, y_r));
        }
    }
    painter.line(
        left_pts,
        egui::Stroke::new(1.0, egui::Color32::from_rgb(72, 168, 96)),
    );
    painter.line(
        right_pts,
        egui::Stroke::new(1.0, egui::Color32::from_rgb(120, 186, 255)),
    );
}

fn meter_column(ui: &mut egui::Ui, meters: &StripMeters) {
    ui.vertical(|ui| {
        ui.label("meter");
        let (rect, _) = ui.allocate_exact_size(egui::vec2(18.0, 220.0), egui::Sense::hover());
        paint_meter(ui, rect, meters.rms_db, meters.peak.peak_db());
    });
}

fn paint_meter(ui: &mut egui::Ui, rect: egui::Rect, rms_db: f32, peak_db: f32) {
    let painter = ui.painter_at(rect);
    painter.rect_filled(
        rect,
        egui::CornerRadius::same(3),
        egui::Color32::from_rgb(24, 24, 28),
    );
    let inner = rect.shrink(3.0);
    let rms_top = meter_y(inner, rms_db);
    let filled = egui::Rect::from_min_max(egui::pos2(inner.left(), rms_top), inner.right_bottom());
    painter.rect_filled(
        filled,
        egui::CornerRadius::same(2),
        egui::Color32::from_rgb(72, 168, 96),
    );
    let peak_y = meter_y(inner, peak_db);
    painter.hline(
        inner.x_range(),
        peak_y,
        egui::Stroke::new(2.0, egui::Color32::from_rgb(230, 210, 90)),
    );
}

fn meter_y(rect: egui::Rect, db: f32) -> f32 {
    let floor = METER_BAR_FLOOR_DB;
    let top = 0.0;
    let t = if db.is_finite() {
        ((db - floor) / (top - floor)).clamp(0.0, 1.0)
    } else {
        0.0
    };
    rect.bottom() - t * rect.height()
}

pub(crate) const FADER_INPUT_HINT: &str = "Drag a fader, or click it and use arrow keys. Shift fine, PageUp/PageDown coarse, double-click or Home for 0 dB, Ctrl-click to type. Faders set this strip's level in Mix Mic. Use Mix Mic as the microphone in OBS or Chrome.";

pub(crate) const NOBODY_LISTENING: &str = "Mix Mic: nobody listening. Faders shape Mix Mic, which OBS and Chrome can use as a microphone. Turn on Listen to hear it.";

pub(crate) const ROUTED_THROUGH_LISTEN: &str = "Routed apps are heard only through Listen.";

const HARDWARE_MONITOR_HINT: &str = "If this device has hardware mic monitoring, set it to playback so you do not hear your voice twice.";

const SPEAKER_WARNING: &str = "This output looks like speakers. A live mic can pick it up.";

const BLUETOOTH_HFP_WARNING: &str =
    "This Bluetooth link may drop to low-quality mono while the mic is in use.";

const PICK_OUTPUT: &str = "Pick an output.";

pub(crate) struct MixMicCopy {
    pub count: String,
    pub nobody: Option<&'static str>,
    pub routed: Option<&'static str>,
}

pub(crate) fn mix_mic_copy(listeners: u32, listen_on: bool, any_routed: bool) -> MixMicCopy {
    MixMicCopy {
        count: format!("Mix Mic: {listeners} listening"),
        nobody: if listeners == 0 && !listen_on {
            Some(NOBODY_LISTENING)
        } else {
            None
        },
        routed: if any_routed {
            Some(ROUTED_THROUGH_LISTEN)
        } else {
            None
        },
    }
}

fn listen_lines(
    listen_on: bool,
    monitor_sink: &str,
    sinks: &[ListedSink],
    strips: &[Strip],
    catalog: &[ListedNode],
    default_source: Option<&str>,
) -> Vec<String> {
    let mut lines = Vec::new();
    if listen_on && monitor_sink.trim().is_empty() {
        lines.push(PICK_OUTPUT.to_string());
    } else if listen_on && !monitor_sink.trim().is_empty() {
        lines.push(format!(
            "Listening on {}",
            sink_caption(monitor_sink, sinks)
        ));
    }
    let selected = sinks.iter().find(|sink| {
        !monitor_sink.is_empty() && monitor_sink != "default" && sink.node_name == monitor_sink
    });
    let captures: Vec<&ListedNode> = strips
        .iter()
        .filter_map(|strip| resolved_capture_node(strip, catalog, default_source))
        .collect();
    let capture_exists = strips.iter().any(device_role::is_capture_strip);
    if listen_on
        && selected.is_some_and(|sink| {
            device_role::shares_device_id(
                &sink.device_id,
                captures.iter().map(|node| node.device_id.as_str()),
            )
        })
    {
        lines.push(HARDWARE_MONITOR_HINT.to_string());
    }
    if listen_on
        && capture_exists
        && selected.is_some_and(|sink| device_role::form_factor_is_loudspeaker(&sink.form_factor))
    {
        lines.push(SPEAKER_WARNING.to_string());
    }
    if listen_on {
        let sink_hfp = selected
            .is_some_and(|sink| device_role::bluetooth_handsfree(&sink.bus, &sink.bluez_profile));
        let mic_hfp = captures
            .iter()
            .any(|node| device_role::bluetooth_handsfree(&node.bus, &node.bluez_profile));
        if sink_hfp || mic_hfp {
            lines.push(BLUETOOTH_HFP_WARNING.to_string());
        }
    }
    lines
}

fn sink_caption(sink: &str, sinks: &[ListedSink]) -> String {
    if sink.is_empty() {
        "None".to_string()
    } else if sink == "default" {
        "Default sink".to_string()
    } else {
        sinks
            .iter()
            .find(|item| item.node_name == sink)
            .map(sink_label)
            .unwrap_or_else(|| sink.to_string())
    }
}

#[derive(Clone, Copy)]
enum FaderInputKind {
    Channel,
    Trim,
    Listen,
    EqBand,
}

impl FaderInputKind {
    fn clamp_value(self, db: f32) -> f32 {
        match self {
            FaderInputKind::Channel => fader::sanitize_fader_db(db),
            FaderInputKind::Trim => {
                let db = if db.is_finite() { db } else { 0.0 };
                db.clamp(INPUT_GAIN_MIN_DB, INPUT_GAIN_MAX_DB)
            }
            FaderInputKind::Listen => sanitize_listen_trim_db(db),
            FaderInputKind::EqBand => {
                let db = if db.is_finite() { db } else { 0.0 };
                db.clamp(EQ_GAIN_MIN_DB, EQ_GAIN_MAX_DB)
            }
        }
    }

    fn home_db(self) -> f32 {
        match self {
            FaderInputKind::Channel
            | FaderInputKind::Trim
            | FaderInputKind::Listen
            | FaderInputKind::EqBand => fader::home_db(),
        }
    }

    fn edit_caption(self, db: f32) -> String {
        match self {
            FaderInputKind::EqBand => format!("{db:.1}"),
            _ => format_db(db),
        }
    }
}

fn lock_fader_focus(ui: &mut egui::Ui, response: &egui::Response) {
    if response.has_focus() {
        ui.memory_mut(|mem| {
            mem.set_focus_lock_filter(
                response.id,
                egui::EventFilter {
                    horizontal_arrows: true,
                    vertical_arrows: true,
                    ..Default::default()
                },
            );
        });
    }
}

fn apply_fader_keys(
    ui: &mut egui::Ui,
    response: &egui::Response,
    db: &mut f32,
    kind: FaderInputKind,
) {
    if !response.has_focus() {
        return;
    }
    let home = ui.input(|input| input.key_pressed(egui::Key::Home));
    let fine = ui.input(|input| input.modifiers.shift);
    let mut notches = 0i32;
    ui.input(|input| {
        if input.key_pressed(egui::Key::ArrowUp) || input.key_pressed(egui::Key::ArrowRight) {
            notches += 1;
        }
        if input.key_pressed(egui::Key::ArrowDown) || input.key_pressed(egui::Key::ArrowLeft) {
            notches -= 1;
        }
        if input.key_pressed(egui::Key::PageUp) {
            notches += fader::FADER_PAGE_NOTCHES;
        }
        if input.key_pressed(egui::Key::PageDown) {
            notches -= fader::FADER_PAGE_NOTCHES;
        }
    });
    ui.input_mut(|input| {
        let keys = [
            egui::Key::ArrowUp,
            egui::Key::ArrowRight,
            egui::Key::ArrowDown,
            egui::Key::ArrowLeft,
            egui::Key::PageUp,
            egui::Key::PageDown,
            egui::Key::Home,
        ];
        for key in keys {
            let _ = input.count_and_consume_key(egui::Modifiers::NONE, key);
            let _ = input.count_and_consume_key(egui::Modifiers::SHIFT, key);
        }
    });
    if home {
        *db = kind.clamp_value(kind.home_db());
        return;
    }
    if notches == 0 {
        return;
    }
    match kind {
        FaderInputKind::Channel => {
            if fine {
                *db = fader::apply_nudge_db(*db, notches as f32 * fader::FADER_FINE_STEP_DB);
            } else {
                *db = fader::apply_step_notches(*db, notches);
            }
        }
        FaderInputKind::Trim | FaderInputKind::Listen | FaderInputKind::EqBand => {
            let step = if fine {
                fader::FADER_FINE_STEP_DB
            } else {
                fader::FADER_STEP_DB
            };
            *db = kind.clamp_value(*db + notches as f32 * step);
        }
    }
}

fn db_type_open_on_ctrl(ui: &mut egui::Ui, anchor: &egui::Response) {
    if anchor.clicked() && ui.input(|input| input.modifiers.ctrl) {
        ui.ctx().data_mut(|data| {
            *data.get_temp_mut_or_default::<bool>(anchor.id.with("db_type")) = true;
        });
    }
}

fn db_type_popup(
    ui: &mut egui::Ui,
    db: &mut f32,
    anchor: &egui::Response,
    kind: FaderInputKind,
    anchor_rect: egui::Rect,
) {
    let open_id = anchor.id.with("db_type");
    let mut open = ui
        .ctx()
        .data_mut(|data| *data.get_temp_mut_or_default::<bool>(open_id));
    if !open {
        return;
    }
    let text_id = open_id.with("text");
    let ctx = ui.ctx().clone();
    let mut pending = DbTypeEdit::default();
    egui::Area::new(open_id.with("editor"))
        .fixed_pos(anchor_rect.left_bottom() + egui::vec2(0.0, 4.0))
        .order(egui::Order::Foreground)
        .show(&ctx, |ui| {
            ui.set_min_width(140.0);
            egui::Frame::popup(ui.style()).show(ui, |ui| {
                ui.label("Type dB");
                let mut text = ui.ctx().data_mut(|data| {
                    data.get_temp_mut_or_insert_with(text_id, || kind.edit_caption(*db))
                        .clone()
                });
                let edit = ui.text_edit_singleline(&mut text);
                ui.ctx()
                    .data_mut(|data| *data.get_temp_mut_or_default::<String>(text_id) = text);
                if ui.button("OK").clicked() {
                    pending.commit = true;
                }
                if ui.button("Cancel").clicked() {
                    pending.cancel = true;
                }
                if edit.lost_focus() && ui.input(|input| input.key_pressed(egui::Key::Enter)) {
                    pending.commit = true;
                }
            });
        });
    if pending.commit {
        let text = ui
            .ctx()
            .data(|data| {
                data.get_temp::<String>(text_id)
                    .map(|value| value.to_owned())
            })
            .unwrap_or_default();
        if let Some(parsed) = parse_db_label(&text) {
            *db = kind.clamp_value(parsed);
        }
        open = false;
        ui.ctx().data_mut(|data| data.remove::<String>(text_id));
    } else if pending.cancel {
        open = false;
        ui.ctx().data_mut(|data| data.remove::<String>(text_id));
    }
    ui.ctx()
        .data_mut(|data| *data.get_temp_mut_or_default::<bool>(open_id) = open);
}

#[derive(Default)]
struct DbTypeEdit {
    commit: bool,
    cancel: bool,
}

fn fader_db_readout(
    ui: &mut egui::Ui,
    db: &mut f32,
    anchor: &egui::Response,
    kind: FaderInputKind,
) {
    let caption = kind.edit_caption(*db);
    let readout = ui.selectable_label(false, caption);
    if readout.clicked() {
        ui.ctx().data_mut(|data| {
            *data.get_temp_mut_or_default::<bool>(anchor.id.with("db_type")) = true;
        });
    }
    db_type_popup(ui, db, anchor, kind, readout.rect);
}

fn fader_eq_readout(ui: &mut egui::Ui, db: &mut f32, anchor: &egui::Response) {
    let caption = format!("{:.1}", *db);
    let readout = ui.selectable_label(false, caption);
    if readout.clicked() {
        ui.ctx().data_mut(|data| {
            *data.get_temp_mut_or_default::<bool>(anchor.id.with("db_type")) = true;
        });
    }
    db_type_popup(ui, db, anchor, FaderInputKind::EqBand, readout.rect);
}

fn db_fader(ui: &mut egui::Ui, db: &mut f32) -> egui::Response {
    let height = 220.0;
    let (rect, response) = allocate_fader(ui, height);
    *db = fader::sanitize_fader_db(*db);
    if response.clicked() {
        response.request_focus();
        *db = fader::apply_pointer(*db, fader::PointerGesture::FocusClick);
    }
    if response.drag_started() {
        response.request_focus();
    }
    if response.double_clicked() {
        *db = FaderInputKind::Channel.clamp_value(fader::home_db());
    }
    lock_fader_focus(ui, &response);
    apply_fader_keys(ui, &response, db, FaderInputKind::Channel);
    if response.dragged() {
        *db = fader::apply_pointer(
            *db,
            fader::PointerGesture::Drag {
                delta_y: response.drag_delta().y,
                height,
            },
        );
    }
    let focused = response.has_focus();
    paint_fader(ui, rect, *db, FADER_MIN_DB, FADER_MAX_DB, focused);
    db_type_open_on_ctrl(ui, &response);
    response.on_hover_text(FADER_INPUT_HINT)
}

fn listen_fader(ui: &mut egui::Ui, db: &mut f32) -> egui::Response {
    let height = 140.0;
    let (rect, response) = allocate_fader(ui, height);
    *db = sanitize_listen_trim_db(*db);
    if response.clicked() || response.drag_started() {
        response.request_focus();
    }
    if response.double_clicked() {
        *db = FaderInputKind::Listen.clamp_value(fader::home_db());
    }
    lock_fader_focus(ui, &response);
    apply_fader_keys(ui, &response, db, FaderInputKind::Listen);
    if response.dragged() {
        let span = LISTEN_TRIM_MAX_DB - LISTEN_TRIM_MIN_DB;
        let delta = response.drag_delta().y;
        if delta.is_finite() && delta != 0.0 {
            *db = sanitize_listen_trim_db(*db - delta / height * span);
        }
    }
    let focused = response.has_focus();
    paint_fader(
        ui,
        rect,
        *db,
        LISTEN_TRIM_MIN_DB,
        LISTEN_TRIM_MAX_DB,
        focused,
    );
    db_type_open_on_ctrl(ui, &response);
    response.on_hover_text(FADER_INPUT_HINT)
}

fn trim_fader(ui: &mut egui::Ui, db: &mut f32) -> egui::Response {
    let height = 220.0;
    let (rect, response) = allocate_fader(ui, height);
    if !db.is_finite() {
        *db = 0.0;
    }
    *db = db.clamp(INPUT_GAIN_MIN_DB, INPUT_GAIN_MAX_DB);
    if response.clicked() || response.drag_started() {
        response.request_focus();
    }
    if response.double_clicked() {
        *db = FaderInputKind::Trim.clamp_value(fader::home_db());
    }
    lock_fader_focus(ui, &response);
    apply_fader_keys(ui, &response, db, FaderInputKind::Trim);
    if response.dragged() {
        let span = INPUT_GAIN_MAX_DB - INPUT_GAIN_MIN_DB;
        let delta = response.drag_delta().y;
        if delta.is_finite() && delta != 0.0 {
            *db = (*db - delta / height * span).clamp(INPUT_GAIN_MIN_DB, INPUT_GAIN_MAX_DB);
        }
    }
    let focused = response.has_focus();
    paint_fader(ui, rect, *db, INPUT_GAIN_MIN_DB, INPUT_GAIN_MAX_DB, focused);
    db_type_open_on_ctrl(ui, &response);
    response.on_hover_text(FADER_INPUT_HINT)
}

fn allocate_fader(ui: &mut egui::Ui, height: f32) -> (egui::Rect, egui::Response) {
    ui.allocate_exact_size(egui::vec2(28.0, height), egui::Sense::click_and_drag())
}

fn paint_fader(
    ui: &mut egui::Ui,
    rect: egui::Rect,
    db: f32,
    min_db: f32,
    max_db: f32,
    focused: bool,
) {
    let painter = ui.painter_at(rect);
    painter.rect_filled(
        rect,
        egui::CornerRadius::same(3),
        egui::Color32::from_rgb(24, 24, 28),
    );
    let finite = if db.is_finite() { db } else { min_db };
    let span = (max_db - min_db).max(1.0);
    let t = ((finite - min_db) / span).clamp(0.0, 1.0);
    let y = rect.bottom() - t * rect.height();
    let track = egui::Rect::from_center_size(
        egui::pos2(rect.center().x, rect.center().y),
        egui::vec2(4.0, rect.height() - 12.0),
    );
    painter.rect_filled(
        track,
        egui::CornerRadius::same(2),
        egui::Color32::from_rgb(60, 60, 68),
    );
    let knob = egui::Rect::from_center_size(
        egui::pos2(rect.center().x, y),
        egui::vec2(rect.width() - 8.0, 12.0),
    );
    let color = if focused {
        egui::Color32::from_rgb(120, 186, 255)
    } else {
        egui::Color32::from_rgb(176, 176, 184)
    };
    painter.rect_filled(knob, egui::CornerRadius::same(2), color);
    if focused {
        let ring = egui::Color32::from_rgb(120, 186, 255);
        ui.painter().rect_stroke(
            rect.expand(2.0),
            egui::CornerRadius::same(4),
            egui::Stroke::new(2.0, ring),
            egui::StrokeKind::Outside,
        );
    }
}

pub(crate) fn format_pan(pan: f32) -> String {
    let pan = sanitize_pan(pan);
    if pan.abs() < 0.05 {
        "center".to_string()
    } else if pan < 0.0 {
        format!("L {:.0}%", (-pan * 100.0).round())
    } else {
        format!("R {:.0}%", (pan * 100.0).round())
    }
}

fn sanitize_pan(pan: f32) -> f32 {
    if pan.is_finite() {
        pan.clamp(-1.0, 1.0)
    } else {
        0.0
    }
}

fn route_status_line(state: RouteState) -> &'static str {
    match state {
        RouteState::Moving => "moving",
        RouteState::Routed => "routed",
        RouteState::CouldNotMove => "could not move (the app pins its output)",
        RouteState::ReleasedLoopGuard => "released: loop guard",
        RouteState::ReleasedStripRemoved => "released: strip removed",
    }
}

pub struct SetupView<'a> {
    pub captures: &'a [SetupDevice],
    pub sinks: &'a [SetupDevice],
    pub default_source: Option<&'a str>,
    pub state: &'a mut SetupState,
}

pub struct SetupAction {
    pub confirm: bool,
    pub skip: bool,
}

pub fn setup_panel(ui: &mut egui::Ui, view: SetupView<'_>) -> SetupAction {
    ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Wrap);
    let sink_before = view.state.sink.clone();
    let mut action = SetupAction {
        confirm: false,
        skip: false,
    };
    ui.heading("Set up omamix");
    ui.label("Choose a microphone and a Listen output. Labels use device properties.");
    ui.add_space(8.0);
    let width = ui.available_width();
    let column = ((width - 12.0) / 2.0).max(240.0);
    let capture_ids: Vec<&str> = view
        .captures
        .iter()
        .map(|device| device.device_id.as_str())
        .collect();
    let sink_ids: Vec<&str> = view
        .sinks
        .iter()
        .map(|device| device.device_id.as_str())
        .collect();
    ui.horizontal(|ui| {
        ui.vertical(|ui| {
            ui.set_max_width(column);
            ui.strong("Microphone");
            let default_device = view
                .default_source
                .and_then(|name| view.captures.iter().find(|device| device.node_name == name));
            let default_label = match default_device {
                Some(device) => {
                    let shares = omamix_core::device_role::shares_device_id(
                        &device.device_id,
                        sink_ids.iter().copied(),
                    );
                    let role = setup::device_role_label(device, true, shares);
                    format!(
                        "Default source, {}",
                        setup::entry_label(role, &device.description, &device.node_name)
                    )
                }
                None => "Default source".to_string(),
            };
            ui.radio_value(&mut view.state.mic, MicChoice::Default, default_label);
            for device in view.captures {
                let shares = omamix_core::device_role::shares_device_id(
                    &device.device_id,
                    sink_ids.iter().copied(),
                );
                let role = setup::device_role_label(device, true, shares);
                let label = setup::entry_label(role, &device.description, &device.node_name);
                ui.radio_value(
                    &mut view.state.mic,
                    MicChoice::Device(device.node_name.clone()),
                    label,
                );
            }
        });
        ui.vertical(|ui| {
            ui.set_max_width(column);
            ui.strong("Listen output");
            for device in view.sinks {
                let shares = omamix_core::device_role::shares_device_id(
                    &device.device_id,
                    capture_ids.iter().copied(),
                );
                let role = setup::device_role_label(device, false, shares);
                let label = setup::entry_label(role, &device.description, &device.node_name);
                ui.radio_value(&mut view.state.sink, Some(device.node_name.clone()), label);
            }
            ui.radio_value(
                &mut view.state.sink,
                Some("default".to_string()),
                "Default sink",
            );
        });
    });
    let notice = setup::setup_notice(view.state, view.captures, view.sinks, view.default_source);
    if notice.combo {
        ui.label(HARDWARE_MONITOR_HINT);
    }
    if notice.speaker {
        ui.label(SPEAKER_WARNING);
    }
    if notice.hfp {
        ui.label(BLUETOOTH_HFP_WARNING);
    }
    ui.add_space(8.0);
    let sink_ready = view
        .state
        .sink
        .as_ref()
        .is_some_and(|sink| !sink.is_empty());
    ui.add_enabled_ui(sink_ready, |ui| {
        ui.checkbox(
            &mut view.state.listen,
            "Turn Listen on for the chosen output",
        );
    });
    if !sink_ready {
        view.state.listen = false;
    }
    ui.checkbox(&mut view.state.other_desktop, "Add other desktop audio");
    ui.checkbox(
        &mut view.state.highpass,
        "High-pass the microphone at 80 Hz",
    );
    ui.add_space(8.0);
    ui.horizontal(|ui| {
        if ui.button("Confirm").clicked() {
            action.confirm = true;
        }
        if ui.button("Skip").clicked() {
            action.skip = true;
        }
    });
    if view.state.sink != sink_before {
        view.state.sink_chosen = true;
    }
    if view.state.sink.is_some() && view.state.listen {
        view.state.sink_chosen = true;
    }
    action
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fader_input_hint_matches_keyboard_not_scroll() {
        assert!(!FADER_INPUT_HINT.to_ascii_lowercase().contains("scroll"));
        assert!(FADER_INPUT_HINT.contains("arrow keys"));
        assert!(FADER_INPUT_HINT.contains("Faders set this strip's level in Mix Mic."));
        assert!(FADER_INPUT_HINT.contains("Use Mix Mic as the microphone in OBS or Chrome."));
    }

    #[test]
    fn format_pan_labels_center_and_sides() {
        assert_eq!(format_pan(0.0), "center");
        assert_eq!(format_pan(-0.5), "L 50%");
        assert_eq!(format_pan(0.4), "R 40%");
        assert_eq!(format_pan(f32::NAN), "center");
        assert_eq!(format_pan(2.0), "R 100%");
    }

    fn run_fader_frame(
        ctx: &egui::Context,
        db: &mut f32,
        mut raw: egui::RawInput,
        focus: bool,
    ) -> f32 {
        raw.viewport_id = egui::ViewportId::ROOT;
        let mut scroll_y = 0.0f32;
        let mut output = ctx.run_ui(raw, |ui| {
            egui::ScrollArea::vertical().show(ui, |ui| {
                let response = db_fader(ui, db);
                if focus {
                    response.request_focus();
                }
                scroll_y = ui.input(|input| input.smooth_scroll_delta.y);
            });
        });
        output.textures_delta.clear();
        scroll_y
    }

    #[test]
    fn fader_db_is_unchanged_by_wheel_and_steps_on_arrow() {
        let ctx = egui::Context::default();
        let mut db = -12.0f32;
        let screen = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(400.0, 800.0));
        let pointer = egui::pos2(40.0, 200.0);
        let raw = egui::RawInput {
            screen_rect: Some(screen),
            events: vec![
                egui::Event::PointerMoved(pointer),
                egui::Event::PointerButton {
                    pos: pointer,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::default(),
                },
            ],
            ..Default::default()
        };
        run_fader_frame(&ctx, &mut db, raw, true);
        assert_eq!(db, -12.0);
        let raw = egui::RawInput {
            screen_rect: Some(screen),
            events: vec![
                egui::Event::PointerMoved(pointer),
                egui::Event::MouseWheel {
                    unit: egui::MouseWheelUnit::Line,
                    delta: egui::vec2(0.0, 1.0),
                    phase: egui::TouchPhase::Move,
                    modifiers: egui::Modifiers::default(),
                },
            ],
            ..Default::default()
        };
        let scroll_y = run_fader_frame(&ctx, &mut db, raw, false);
        assert_eq!(db, -12.0);
        assert_ne!(scroll_y, 0.0);
        let raw = egui::RawInput {
            screen_rect: Some(screen),
            events: vec![egui::Event::Key {
                key: egui::Key::ArrowUp,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::default(),
            }],
            ..Default::default()
        };
        run_fader_frame(&ctx, &mut db, raw, false);
        assert_eq!(db, -11.5);
    }

    #[test]
    fn listen_level_ignores_the_wheel_and_steps_on_arrow() {
        let ctx = egui::Context::default();
        let mut db = 0.0f32;
        let screen = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(400.0, 800.0));
        let pointer = egui::pos2(40.0, 80.0);
        let raw = egui::RawInput {
            screen_rect: Some(screen),
            events: vec![
                egui::Event::PointerMoved(pointer),
                egui::Event::PointerButton {
                    pos: pointer,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::default(),
                },
            ],
            ..Default::default()
        };
        raw_listen_frame(&ctx, &mut db, raw, true);
        assert_eq!(db, 0.0);
        let raw = egui::RawInput {
            screen_rect: Some(screen),
            events: vec![
                egui::Event::PointerMoved(pointer),
                egui::Event::MouseWheel {
                    unit: egui::MouseWheelUnit::Line,
                    delta: egui::vec2(0.0, 1.0),
                    phase: egui::TouchPhase::Move,
                    modifiers: egui::Modifiers::default(),
                },
            ],
            ..Default::default()
        };
        let scroll_y = raw_listen_frame(&ctx, &mut db, raw, false);
        assert_eq!(db, 0.0);
        assert_ne!(scroll_y, 0.0);
        let raw = egui::RawInput {
            screen_rect: Some(screen),
            events: vec![egui::Event::Key {
                key: egui::Key::ArrowUp,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::default(),
            }],
            ..Default::default()
        };
        raw_listen_frame(&ctx, &mut db, raw, false);
        assert_eq!(db, 0.5);
        let raw = egui::RawInput {
            screen_rect: Some(screen),
            events: vec![egui::Event::Key {
                key: egui::Key::Home,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::default(),
            }],
            ..Default::default()
        };
        raw_listen_frame(&ctx, &mut db, raw, false);
        assert_eq!(db, 0.0);
    }

    fn raw_listen_frame(
        ctx: &egui::Context,
        db: &mut f32,
        mut raw: egui::RawInput,
        focus: bool,
    ) -> f32 {
        raw.viewport_id = egui::ViewportId::ROOT;
        let mut scroll_y = 0.0f32;
        let mut output = ctx.run_ui(raw, |ui| {
            egui::ScrollArea::vertical().show(ui, |ui| {
                let response = listen_fader(ui, db);
                if focus {
                    response.request_focus();
                }
                scroll_y = ui.input(|input| input.smooth_scroll_delta.y);
            });
        });
        output.textures_delta.clear();
        scroll_y
    }

    fn painted(output: &egui::FullOutput) -> String {
        let mut text = String::new();
        for clipped in &output.shapes {
            collect_shape(&clipped.shape, &mut text);
        }
        text
    }

    fn collect_shape(shape: &egui::epaint::Shape, text: &mut String) {
        match shape {
            egui::epaint::Shape::Text(painted) => {
                text.push_str(painted.galley.text());
                text.push('\n');
            }
            egui::epaint::Shape::Vec(shapes) => {
                for shape in shapes {
                    collect_shape(shape, text);
                }
            }
            _ => {}
        }
    }

    fn paint_strip(
        strip: &omamix_core::Strip,
        route: Option<RouteState>,
        monitor_mix: bool,
    ) -> String {
        let ctx = egui::Context::default();
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::pos2(0.0, 0.0),
                egui::vec2(1280.0, 720.0),
            )),
            ..Default::default()
        };
        let mut output = ctx.run_ui(raw, |ui| {
            strip_panel(
                ui,
                strip,
                &StripMeters::silent(),
                0.0,
                48_000,
                false,
                StripFace {
                    source_muted: false,
                    scope: None,
                    route,
                    monitor_mix,
                    peer_rate: 0,
                    graph_rate: 0,
                },
            );
        });
        let text = painted(&output);
        output.textures_delta.clear();
        text
    }

    #[test]
    fn route_checkbox_is_only_on_application_strips_and_states_render() {
        use omamix_core::route::{RouteKey, SourceKind};
        let app = omamix_core::Strip::new(
            1,
            "browser",
            SourceKind::Application(RouteKey::new("browser", "browser")),
        );
        let off = paint_strip(&app, None, true);
        assert!(off.contains("Route to omamix"));
        assert!(!off.contains("Headphones"));
        assert!(!off.contains("moving"));
        assert!(!off.contains("Listen is off"));
        let moving = paint_strip(&app, Some(RouteState::Moving), true);
        assert!(moving.contains("moving"));
        let routed = paint_strip(&app, Some(RouteState::Routed), true);
        assert!(routed.contains("routed"));
        assert!(
            !routed
                .contains("Listen is off, so you will not hear this app. Mix Mic still gets it.")
        );
        let quiet = paint_strip(&app, Some(RouteState::Routed), false);
        assert!(quiet.contains("routed"));
        assert!(
            quiet.contains("Listen is off, so you will not hear this app. Mix Mic still gets it.")
        );
        let pinned = paint_strip(&app, Some(RouteState::CouldNotMove), true);
        assert!(pinned.contains("could not move (the app pins its output)"));
        let released = paint_strip(&app, Some(RouteState::ReleasedLoopGuard), true);
        assert!(released.contains("released: loop guard"));
        let removed = paint_strip(&app, Some(RouteState::ReleasedStripRemoved), true);
        assert!(removed.contains("released: strip removed"));
        let device = omamix_core::Strip::new(
            2,
            "mic",
            SourceKind::CaptureDevice {
                node_name: "mic-node".into(),
            },
        );
        let device_text = paint_strip(&device, Some(RouteState::Routed), false);
        assert!(!device_text.contains("Route to omamix"));
        assert!(!device_text.contains("routed"));
        let other = omamix_core::Strip::new(3, "other", SourceKind::OtherDesktopAudio);
        assert!(!paint_strip(&other, None, true).contains("Route to omamix"));
        let default_strip = omamix_core::Strip::new(4, "default", SourceKind::DefaultSource);
        assert!(!paint_strip(&default_strip, None, false).contains("Route to omamix"));
    }

    #[test]
    fn mix_minus_checkbox_and_call_hint_render() {
        use omamix_core::route::{RouteKey, SourceKind};
        let app = omamix_core::Strip::new(
            1,
            "call",
            SourceKind::Application(RouteKey::new("call", "call")),
        );
        let app_text = paint_strip(&app, None, true);
        assert!(app_text.contains("Exclude from mix minus"));
        let device = omamix_core::Strip::new(
            2,
            "mic",
            SourceKind::CaptureDevice {
                node_name: "mic-node".into(),
            },
        );
        assert!(paint_strip(&device, None, true).contains("Exclude from mix minus"));
        let off = paint_master(true, "", &[], &[], &[], None);
        assert!(off.contains("Mix minus"));
        assert!(!off.contains("Point the call app at Mix Minus, not Mix Mic."));
        let meters = StripMeters::silent();
        let chain = omamix_core::effect::MasterChain::default();
        let duck = omamix_core::duck::Ducking::default();
        let scope = Waveform::new();
        let eq = omamix_core::eq::EqSettings::flat(48_000);
        let comp = omamix_core::comp::CompSettings::bypass(48_000);
        let ctx = egui::Context::default();
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::pos2(0.0, 0.0),
                egui::vec2(1280.0, 720.0),
            )),
            ..Default::default()
        };
        let mut output = ctx.run_ui(raw, |ui| {
            master_panel(
                ui,
                MasterView {
                    fader_db: 0.0,
                    meters: &meters,
                    eq_enabled: false,
                    eq,
                    comp,
                    chain: &chain,
                    comp_reduction_db: 0.0,
                    limit_reduction_db: 0.0,
                    limit_ceiling_db: -1.0,
                    limit_lookahead_ms: 5.0,
                    xruns: 0,
                    listen_underruns: 0,
                    listen_overruns: 0,
                    listen_fill: 0,
                    listen_rate_fault: false,
                    listen_trim_db: 0.0,
                    null_cycles: 0,
                    short_cycles: 0,
                    nonfinite: 0,
                    quantum_changes: 0,
                    double_capture: &[],
                    latency_ms: 0.0,
                    sample_rate: 48_000,
                    monitor_mix: false,
                    monitor_sink: "",
                    sinks: &[],
                    ducking: &duck,
                    sidechains: &[],
                    show_lufs: false,
                    show_scope: false,
                    loudness: omamix_core::loudness::LoudnessReading::silence(),
                    scope: &scope,
                    strips: &[],
                    catalog: &[],
                    default_source: None,
                    publish_mix_minus: true,
                },
            );
        });
        let on = painted(&output);
        output.textures_delta.clear();
        assert!(on.contains("Mix minus"));
        assert!(on.contains("Point the call app at Mix Minus, not Mix Mic."));
    }

    fn click_header(mic: &HeaderMic) -> Option<bool> {
        let ctx = egui::Context::default();
        let screen = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(1280.0, 720.0));
        let mut raw = egui::RawInput {
            screen_rect: Some(screen),
            ..Default::default()
        };
        raw.viewport_id = egui::ViewportId::ROOT;
        let mut rect = egui::Rect::NOTHING;
        let mut placed = ctx.run_ui(raw, |ui| {
            ui.horizontal(|ui| {
                ui.label("engine: null");
                rect = header_mic_widget(ui, mic).1.rect;
            });
        });
        placed.textures_delta.clear();
        let pointer = rect.center();
        let raw = egui::RawInput {
            screen_rect: Some(screen),
            events: vec![
                egui::Event::PointerMoved(pointer),
                egui::Event::PointerButton {
                    pos: pointer,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::default(),
                },
                egui::Event::PointerButton {
                    pos: pointer,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::default(),
                },
            ],
            ..Default::default()
        };
        let mut toggled = None;
        let mut output = ctx.run_ui(raw, |ui| {
            ui.horizontal(|ui| {
                ui.label("engine: null");
                toggled = header_mic_control(ui, mic);
            });
        });
        output.textures_delta.clear();
        toggled
    }

    #[test]
    fn header_mic_follows_the_default_source_and_disables_when_ambiguous() {
        let mut scene = omamix_core::Scene::empty("window");
        scene.strips.push(omamix_core::Strip::new(
            1,
            "voice",
            SourceKind::DefaultSource,
        ));
        scene.strips.push(omamix_core::Strip::new(
            2,
            "left",
            SourceKind::CaptureDevice {
                node_name: "node-a".into(),
            },
        ));
        scene.strips[1].mute = true;
        let mic = header_mic_from_scene(&scene);
        assert!(mic.note.is_empty());
        assert!(!mic.mute);
        assert_eq!(click_header(&mic), Some(true));
        scene.strips[0].mute = true;
        let mic = header_mic_from_scene(&scene);
        assert!(mic.mute);
        assert_eq!(click_header(&mic), Some(false));
        let mut ambiguous = omamix_core::Scene::empty("window");
        ambiguous.strips.push(omamix_core::Strip::new(
            3,
            "left",
            SourceKind::CaptureDevice {
                node_name: "node-a".into(),
            },
        ));
        ambiguous.strips.push(omamix_core::Strip::new(
            4,
            "right",
            SourceKind::CaptureDevice {
                node_name: "node-b".into(),
            },
        ));
        let mic = header_mic_from_scene(&ambiguous);
        assert_eq!(mic.note, HEADER_MIC_PICK);
        assert_eq!(click_header(&mic), None);
    }

    fn role_node(name: &str, form: &str, id: &str, bus: &str, profile: &str) -> ListedNode {
        ListedNode {
            kind: omamix_core::route::ListedKind::Device,
            node_name: name.into(),
            description: String::new(),
            application_name: String::new(),
            binary: String::new(),
            form_factor: form.into(),
            device_id: id.into(),
            bus: bus.into(),
            bluez_profile: profile.into(),
        }
    }

    fn role_sink(
        name: &str,
        description: &str,
        form: &str,
        id: &str,
        bus: &str,
        profile: &str,
    ) -> ListedSink {
        ListedSink {
            node_name: name.into(),
            description: description.into(),
            form_factor: form.into(),
            device_id: id.into(),
            bus: bus.into(),
            bluez_profile: profile.into(),
        }
    }

    fn capture_strip(name: &str) -> omamix_core::Strip {
        omamix_core::Strip::new(
            1,
            name,
            SourceKind::CaptureDevice {
                node_name: name.into(),
            },
        )
    }

    fn paint_master(
        listen: bool,
        sink: &str,
        sinks: &[ListedSink],
        strips: &[omamix_core::Strip],
        catalog: &[ListedNode],
        default_source: Option<&str>,
    ) -> String {
        let meters = StripMeters::silent();
        let chain = omamix_core::effect::MasterChain::default();
        let duck = omamix_core::duck::Ducking::default();
        let scope = Waveform::new();
        let eq = omamix_core::eq::EqSettings::flat(48_000);
        let comp = omamix_core::comp::CompSettings::bypass(48_000);
        let ctx = egui::Context::default();
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::pos2(0.0, 0.0),
                egui::vec2(1280.0, 720.0),
            )),
            ..Default::default()
        };
        let mut output = ctx.run_ui(raw, |ui| {
            master_panel(
                ui,
                MasterView {
                    fader_db: 0.0,
                    meters: &meters,
                    eq_enabled: false,
                    eq,
                    comp,
                    chain: &chain,
                    comp_reduction_db: 0.0,
                    limit_reduction_db: 0.0,
                    limit_ceiling_db: -1.0,
                    limit_lookahead_ms: 5.0,
                    xruns: 0,
                    listen_underruns: 0,
                    listen_overruns: 0,
                    listen_fill: 0,
                    listen_rate_fault: false,
                    listen_trim_db: 6.0,
                    null_cycles: 0,
                    short_cycles: 0,
                    nonfinite: 0,
                    quantum_changes: 0,
                    double_capture: &[],
                    latency_ms: 0.0,
                    sample_rate: 48_000,
                    monitor_mix: listen,
                    monitor_sink: sink,
                    sinks,
                    ducking: &duck,
                    sidechains: &[],
                    show_lufs: false,
                    show_scope: false,
                    loudness: omamix_core::loudness::LoudnessReading::silence(),
                    scope: &scope,
                    strips,
                    catalog,
                    default_source,
                    publish_mix_minus: false,
                },
            );
        });
        let text = painted(&output);
        output.textures_delta.clear();
        text
    }

    #[test]
    fn listen_role_hints_follow_catalog_properties() {
        let mic = capture_strip("combo-source");
        let combo_sink = role_sink("combo-sink", "Combo headphones", "headset", "dev-1", "", "");
        let combo_source = role_node("combo-source", "headset", "dev-1", "", "");
        let combo = paint_master(
            true,
            "combo-sink",
            &[combo_sink],
            std::slice::from_ref(&mic),
            &[combo_source],
            None,
        );
        assert!(combo.contains("Listen"));
        assert!(combo.contains("listen level"));
        assert!(combo.contains("listen underruns"));
        assert!(!combo.contains("Monitor mix"));
        assert!(combo.contains("Listening on Combo headphones (combo-sink)"));
        assert!(combo.contains(super::HARDWARE_MONITOR_HINT));
        assert!(!combo.contains(super::SPEAKER_WARNING));
        assert!(!combo.contains(super::BLUETOOTH_HFP_WARNING));

        let empty_factor = paint_master(
            true,
            "combo-sink",
            &[role_sink(
                "combo-sink",
                "Combo headphones",
                "",
                "dev-1",
                "",
                "",
            )],
            std::slice::from_ref(&mic),
            &[role_node("combo-source", "", "dev-1", "", "")],
            None,
        );
        assert!(empty_factor.contains(super::HARDWARE_MONITOR_HINT));
        assert!(!empty_factor.contains(super::SPEAKER_WARNING));

        let listen_off = paint_master(
            false,
            "combo-sink",
            &[role_sink(
                "combo-sink",
                "Combo headphones",
                "headset",
                "dev-1",
                "",
                "",
            )],
            std::slice::from_ref(&mic),
            &[role_node("combo-source", "headset", "dev-1", "", "")],
            None,
        );
        assert!(!listen_off.contains(super::HARDWARE_MONITOR_HINT));
        assert!(!listen_off.contains("Listening on"));

        let speakers = paint_master(
            true,
            "speaker-sink",
            &[role_sink(
                "speaker-sink",
                "Room speakers",
                "speaker",
                "out-1",
                "",
                "",
            )],
            &[capture_strip("mic-source")],
            &[role_node("mic-source", "microphone", "in-1", "", "")],
            None,
        );
        assert!(speakers.contains(super::SPEAKER_WARNING));
        assert!(!speakers.contains(super::HARDWARE_MONITOR_HINT));
        assert!(speakers.contains("Listening on Room speakers (speaker-sink)"));

        let speakers_off = paint_master(
            false,
            "speaker-sink",
            &[role_sink(
                "speaker-sink",
                "Room speakers",
                "speaker",
                "out-1",
                "",
                "",
            )],
            &[capture_strip("mic-source")],
            &[role_node("mic-source", "microphone", "in-1", "", "")],
            None,
        );
        assert!(!speakers_off.contains(super::SPEAKER_WARNING));

        let unpicked = paint_master(true, "", &[], std::slice::from_ref(&mic), &[], None);
        assert!(unpicked.contains("Pick an output."));
        assert!(!unpicked.contains("Listening on"));

        let internal = paint_master(
            true,
            "speaker-sink",
            &[role_sink(
                "speaker-sink",
                "Built in",
                "internal",
                "",
                "",
                "",
            )],
            std::slice::from_ref(&mic),
            &[role_node("combo-source", "", "other", "", "")],
            None,
        );
        assert!(internal.contains(super::SPEAKER_WARNING));
        assert!(!internal.contains(super::HARDWARE_MONITOR_HINT));

        let app_only = paint_master(
            true,
            "speaker-sink",
            &[role_sink(
                "speaker-sink",
                "Room speakers",
                "speaker",
                "",
                "",
                "",
            )],
            &[omamix_core::Strip::new(
                2,
                "browser",
                SourceKind::Application(omamix_core::route::RouteKey::new("browser", "browser")),
            )],
            &[],
            None,
        );
        assert!(!app_only.contains(super::SPEAKER_WARNING));

        let hfp_sink = paint_master(
            true,
            "bt-sink",
            &[role_sink(
                "bt-sink",
                "Headset",
                "headset",
                "bt-out",
                "bluetooth",
                "headset-head-unit",
            )],
            &[capture_strip("mic-source")],
            &[role_node("mic-source", "microphone", "in-1", "usb", "")],
            None,
        );
        assert!(hfp_sink.contains(super::BLUETOOTH_HFP_WARNING));

        let hfp_mic = paint_master(
            true,
            "bt-sink",
            &[role_sink(
                "bt-sink",
                "Music",
                "headphone",
                "bt-out",
                "bluetooth",
                "a2dp-sink",
            )],
            &[capture_strip("bt-source")],
            &[role_node(
                "bt-source",
                "headset",
                "bt-in",
                "bluetooth",
                "hfp-hf",
            )],
            None,
        );
        assert!(hfp_mic.contains(super::BLUETOOTH_HFP_WARNING));

        let a2dp = paint_master(
            true,
            "bt-sink",
            &[role_sink(
                "bt-sink",
                "Music",
                "headphone",
                "bt-out",
                "bluetooth",
                "a2dp-sink",
            )],
            &[capture_strip("mic-source")],
            &[role_node("mic-source", "microphone", "in-1", "usb", "")],
            None,
        );
        assert!(!a2dp.contains(super::BLUETOOTH_HFP_WARNING));

        let a2dp_mic = paint_master(
            true,
            "speaker-sink",
            &[role_sink(
                "speaker-sink",
                "Room speakers",
                "",
                "out-1",
                "",
                "",
            )],
            &[capture_strip("bt-source")],
            &[role_node(
                "bt-source",
                "microphone",
                "bt-in",
                "bluetooth",
                "a2dp-source",
            )],
            None,
        );
        assert!(!a2dp_mic.contains(super::BLUETOOTH_HFP_WARNING));
        assert!(!a2dp_mic.contains(super::SPEAKER_WARNING));

        let unknown = paint_master(
            true,
            "combo-sink",
            &[role_sink("combo-sink", "Output", "", "", "", "")],
            &[capture_strip("combo-source")],
            &[role_node("combo-source", "", "", "", "")],
            None,
        );
        assert!(unknown.contains("Listening on Output (combo-sink)"));
        assert!(!unknown.contains(super::HARDWARE_MONITOR_HINT));
        assert!(!unknown.contains(super::SPEAKER_WARNING));
        assert!(!unknown.contains(super::BLUETOOTH_HFP_WARNING));

        let missing_bus = paint_master(
            true,
            "bt-sink",
            &[role_sink("bt-sink", "Headset", "", "bt-out", "", "hsp-hs")],
            &[capture_strip("mic-source")],
            &[role_node("mic-source", "", "in-1", "bluetooth", "")],
            None,
        );
        assert!(!missing_bus.contains(super::BLUETOOTH_HFP_WARNING));
    }

    #[test]
    fn mix_mic_copy_nobody_listening_and_routed_apps() {
        let idle = mix_mic_copy(0, false, false);
        assert_eq!(idle.count, "Mix Mic: 0 listening");
        assert_eq!(idle.nobody, Some(NOBODY_LISTENING));
        assert!(idle.nobody.unwrap().contains("nobody listening"));
        assert!(idle.routed.is_none());
        let hearing = mix_mic_copy(1, false, false);
        assert!(hearing.nobody.is_none());
        assert_eq!(hearing.count, "Mix Mic: 1 listening");
        let listen_on = mix_mic_copy(0, true, false);
        assert!(listen_on.nobody.is_none());
        let routed = mix_mic_copy(2, true, true);
        assert_eq!(routed.routed, Some(ROUTED_THROUGH_LISTEN));
        assert!(routed.nobody.is_none());
    }

    fn setup_device(
        name: &str,
        description: &str,
        form: &str,
        id: &str,
        bus: &str,
        profile: &str,
    ) -> omamix_core::setup::SetupDevice {
        omamix_core::setup::SetupDevice::new(name, description, form, id, bus, profile)
    }

    fn paint_setup(
        captures: &[omamix_core::setup::SetupDevice],
        sinks: &[omamix_core::setup::SetupDevice],
        default_source: Option<&str>,
        state: &mut omamix_core::setup::SetupState,
    ) -> String {
        let ctx = egui::Context::default();
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::pos2(0.0, 0.0),
                egui::vec2(1280.0, 720.0),
            )),
            ..Default::default()
        };
        let mut output = ctx.run_ui(raw, |ui| {
            setup_panel(
                ui,
                SetupView {
                    captures,
                    sinks,
                    default_source,
                    state,
                },
            );
        });
        let text = painted(&output);
        output.textures_delta.clear();
        text
    }

    #[test]
    fn first_run_hints_match_listen_rules_and_follow_catalog_changes() {
        let captures = vec![
            setup_device(
                "combo-source",
                "Headset microphone",
                "",
                "shared-1",
                "usb",
                "",
            ),
            setup_device(
                "usb-mic",
                "Analog microphone",
                "microphone",
                "in-1",
                "usb",
                "",
            ),
        ];
        let combo = vec![
            setup_device("combo-sink", "Headset output", "", "shared-1", "usb", ""),
            setup_device("speaker-sink", "Room output", "speaker", "out-1", "", ""),
        ];
        let mut state = omamix_core::setup::SetupState::new();
        omamix_core::setup::refresh_setup(&mut state, &captures, &combo, Some("combo-source"));
        let painted_combo = paint_setup(&captures, &combo, Some("combo-source"), &mut state);
        assert!(painted_combo.contains("USB headset, mic and headphones"));
        assert!(painted_combo.contains("Headset output"));
        assert!(painted_combo.contains("combo-sink"));
        assert!(painted_combo.contains("usb-mic"));
        assert!(painted_combo.contains("USB microphone"));
        assert!(painted_combo.contains(super::HARDWARE_MONITOR_HINT));
        assert!(!painted_combo.contains(super::SPEAKER_WARNING));
        assert!(!painted_combo.contains(super::BLUETOOTH_HFP_WARNING));
        assert!(painted_combo.contains("Turn Listen on for the chosen output"));
        assert!(painted_combo.contains("Confirm"));
        assert!(painted_combo.contains("Skip"));

        let mut speaker = state.clone();
        speaker.sink = Some("speaker-sink".to_string());
        speaker.sink_chosen = true;
        let painted_speaker = paint_setup(&captures, &combo, Some("combo-source"), &mut speaker);
        assert!(painted_speaker.contains(super::SPEAKER_WARNING));
        assert!(painted_speaker.contains("Speakers, feedback risk"));
        assert!(!painted_speaker.contains(super::HARDWARE_MONITOR_HINT));

        let hfp_sinks = vec![setup_device(
            "bt-hfp-sink",
            "Headset output",
            "headset",
            "bt-h",
            "bluetooth",
            "hfp-hf",
        )];
        let mut hfp = omamix_core::setup::SetupState::new();
        hfp.sink = Some("bt-hfp-sink".to_string());
        hfp.sink_chosen = true;
        let painted_hfp = paint_setup(&captures, &hfp_sinks, Some("combo-source"), &mut hfp);
        assert!(painted_hfp.contains(super::BLUETOOTH_HFP_WARNING));
        assert!(
            painted_hfp.contains("Bluetooth headphones, call quality may drop when the mic is on")
        );
        assert!(!painted_hfp.contains(super::SPEAKER_WARNING));

        let unknown_sinks = vec![setup_device("plain-sink", "Output", "", "", "", "")];
        let mut unknown = omamix_core::setup::SetupState::new();
        unknown.sink = Some("plain-sink".to_string());
        unknown.sink_chosen = true;
        let painted_unknown = paint_setup(
            &captures,
            &unknown_sinks,
            Some("combo-source"),
            &mut unknown,
        );
        assert!(painted_unknown.contains("Playback device"));
        assert!(painted_unknown.contains("plain-sink"));
        assert!(!painted_unknown.contains(super::HARDWARE_MONITOR_HINT));
        assert!(!painted_unknown.contains(super::SPEAKER_WARNING));
        assert!(!painted_unknown.contains(super::BLUETOOTH_HFP_WARNING));

        let mut hot = omamix_core::setup::SetupState::new();
        omamix_core::setup::refresh_setup(&mut hot, &captures, &combo, Some("combo-source"));
        let before = paint_setup(&captures, &combo, Some("combo-source"), &mut hot);
        assert!(before.contains("combo-sink"));
        assert!(before.contains(super::HARDWARE_MONITOR_HINT));
        let removed = vec![setup_device(
            "speaker-sink",
            "Room output",
            "speaker",
            "out-1",
            "",
            "",
        )];
        omamix_core::setup::refresh_setup(&mut hot, &captures, &removed, Some("combo-source"));
        let after_remove = paint_setup(&captures, &removed, Some("combo-source"), &mut hot);
        assert!(!after_remove.contains("combo-sink"));
        assert!(after_remove.contains("speaker-sink"));
        assert!(!after_remove.contains(super::HARDWARE_MONITOR_HINT));
        assert!(!after_remove.contains(super::SPEAKER_WARNING));
        let added = vec![
            setup_device("speaker-sink", "Room output", "speaker", "out-1", "", ""),
            setup_device(
                "phone-sink",
                "Headphone output",
                "headphone",
                "out-9",
                "usb",
                "",
            ),
        ];
        omamix_core::setup::refresh_setup(&mut hot, &captures, &added, Some("combo-source"));
        let after_add = paint_setup(&captures, &added, Some("combo-source"), &mut hot);
        assert!(after_add.contains("phone-sink"));
        assert!(after_add.contains("speaker-sink"));
        assert!(after_add.contains("Headphones"));
        assert!(!after_add.contains(super::SPEAKER_WARNING));
    }
}
