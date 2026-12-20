use crate::help::{
    self, Control, HEADER_MIC_OFF, HEADER_MIC_ON, MASTER_FADER_TITLE, hint, hint_above,
    hint_above_enabled, label, tooltip,
};
use eframe::egui;
use omamix_core::Strip;
use omamix_core::app_offer::{AppKey, AppOffer};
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
    pub clip_lit: bool,
    pub clip_on: bool,
}

impl StripMeters {
    pub fn silent() -> Self {
        Self {
            peak: MeterDisplay::new(),
            rms_db: f32::NEG_INFINITY,
            clip_lit: false,
            clip_on: false,
        }
    }
}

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
        let response = hint(
            ui.add_enabled(false, egui::Button::new(HEADER_MIC_OFF)),
            Control::HeaderMic,
        );
        hint(ui.label(&mic.note), Control::HeaderMicPick);
        return (None, response);
    }
    let mut mute = mic.mute;
    let caption = if mute { HEADER_MIC_ON } else { HEADER_MIC_OFF };
    let response = hint(ui.toggle_value(&mut mute, caption), Control::HeaderMic);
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
    pub auto_route: bool,
    pub duck_exclude: bool,
    pub mix_minus_exclude: bool,
    pub listen_exclude: bool,
    pub remove: bool,
    pub clear_clip: bool,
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
    pub show_spectrum: bool,
    pub reset_integrated: bool,
    pub publish_mix_minus: bool,
    pub record_toggle: bool,
    pub clear_clip: bool,
}

#[derive(Clone, Copy)]
pub struct RecordView<'a> {
    pub state: omamix_core::record::RecordState,
    pub seconds: u64,
    pub path: &'a str,
    pub dropped: u64,
    pub message: &'a str,
}

#[cfg(test)]
impl RecordView<'static> {
    pub const fn idle() -> Self {
        Self {
            state: omamix_core::record::RecordState::Idle,
            seconds: 0,
            path: "",
            dropped: 0,
            message: "",
        }
    }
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
    pub listen_rate_fault: bool,
    pub listen_trim_db: f32,
    pub null_cycles: u64,
    pub short_cycles: u64,
    pub nonfinite: u64,
    pub quantum_changes: u64,
    pub quantum: u32,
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
    pub show_spectrum: bool,
    pub loudness: LoudnessReading,
    pub scope: &'a Waveform,
    pub spectrum: &'a [f32],
    pub strips: &'a [Strip],
    pub catalog: &'a [ListedNode],
    pub default_source: Option<&'a str>,
    pub publish_mix_minus: bool,
    pub record: RecordView<'a>,
}

pub struct StripFace<'a> {
    pub source_muted: bool,
    pub scope: Option<&'a Waveform>,
    pub route: Option<RouteState>,
    pub monitor_mix: bool,
    pub peer_rate: u32,
    pub graph_rate: u32,
    pub show_duck_tooltip: bool,
    pub auto_route: bool,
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
        auto_route: face.auto_route,
        duck_exclude: strip.duck_exclude,
        mix_minus_exclude: strip.mix_minus_exclude,
        listen_exclude: strip.listen_exclude,
        remove: false,
        clear_clip: false,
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
                hint(ui.label(peer), Control::PeerRate);
            }
            if matches!(strip.source, SourceKind::Application(_)) {
                hint(
                    ui.checkbox(&mut edit.route_to_omamix, label(Control::RouteToOmamix)),
                    Control::RouteToOmamix,
                );
                hint(
                    ui.checkbox(&mut edit.auto_route, label(Control::AutoRoute)),
                    Control::AutoRoute,
                );
            }
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                edit.clear_clip = meter_column(ui, meters, Control::StripMeter, Control::StripClip);
                ui.vertical(|ui| {
                    hint(ui.label(label(Control::StripLevel)), Control::StripLevel);
                    let response =
                        hint_above(db_fader(ui, &mut edit.fader_db), Control::StripLevel);
                    fader_db_readout(ui, &mut edit.fader_db, &response, FaderInputKind::Channel);
                });
                ui.vertical(|ui| {
                    hint(ui.label(label(Control::StripTrim)), Control::StripTrim);
                    let response =
                        hint_above(trim_fader(ui, &mut edit.trim_db), Control::StripTrim);
                    fader_db_readout(ui, &mut edit.trim_db, &response, FaderInputKind::Trim);
                });
            });
            hint(
                ui.label(format!(
                    "peak {}  rms {}",
                    format_db(meters.peak.peak_db()),
                    format_db(meters.rms_db)
                )),
                Control::StripMeter,
            );
            if show_scope {
                hint(ui.label("scope"), Control::StripWave);
                hint(
                    scope_plot(ui, scope, STRIP_PANEL_MIN_WIDTH - 16.0, 64.0),
                    Control::StripWave,
                );
            }
            ui.horizontal(|ui| {
                hint(ui.label(label(Control::Pan)), Control::Pan);
                let pan_resp = hint_above(
                    ui.add(
                        egui::Slider::new(&mut edit.pan, -1.0..=1.0)
                            .step_by(0.05)
                            .show_value(false),
                    ),
                    Control::Pan,
                );
                if pan_resp.double_clicked() {
                    edit.pan = 0.0;
                }
                ui.label(format_pan(edit.pan));
            });
            ui.horizontal(|ui| {
                hint(
                    ui.toggle_value(&mut edit.mute, label(Control::Mute)),
                    Control::Mute,
                );
                hint(
                    ui.toggle_value(&mut edit.solo, label(Control::Solo)),
                    Control::Solo,
                );
                if hint(ui.button(label(Control::RemoveStrip)), Control::RemoveStrip).clicked() {
                    edit.remove = true;
                }
            });
            if matches!(strip.source, SourceKind::Application(_))
                && let Some(state) = route
            {
                hint(ui.label(route_status_line(state)), Control::RouteStatus);
                if state == RouteState::Routed && !monitor_mix {
                    hint(
                        ui.label(tooltip(Control::RouteSilent)),
                        Control::RouteSilent,
                    );
                }
            }
            ui.horizontal(|ui| {
                let duck = hint(
                    ui.checkbox(&mut edit.duck_exclude, label(Control::DuckExclude)),
                    Control::DuckExclude,
                );
                if face.show_duck_tooltip {
                    show_forced_tooltip(ui, &duck, Control::DuckExclude);
                }
                hint(
                    ui.checkbox(&mut edit.mix_minus_exclude, label(Control::MixMinusExclude)),
                    Control::MixMinusExclude,
                );
                hint(
                    ui.checkbox(&mut edit.listen_exclude, label(Control::ListenExclude)),
                    Control::ListenExclude,
                );
            });
            let effects = egui::CollapsingHeader::new(label(Control::Effects))
                .id_salt(("strip-effects", strip.id.0));
            let effects = if expand_effects {
                effects.default_open(true)
            } else {
                effects
            };
            let shown = effects.show(ui, |ui| {
                ui.set_min_width(420.0);
                hint(
                    ui.checkbox(&mut edit.nr.enabled, label(Control::NoiseReduction)),
                    Control::NoiseReduction,
                );
                ui.horizontal(|ui| {
                    hint(ui.label(label(Control::NrAmount)), Control::NrAmount);
                    hint_above(
                        ui.add(
                            egui::Slider::new(&mut edit.nr.mix, 0.0..=1.0)
                                .step_by(0.05)
                                .fixed_decimals(2),
                        ),
                        Control::NrAmount,
                    );
                });
                eq_controls(ui, strip.id.0, &mut edit.eq, sample_rate, EqLayout::Strip);
                comp_controls(ui, strip.id.0, &mut edit.comp);
                hint(
                    ui.label(format!("gain reduction {}", format_db(reduction_db))),
                    Control::StripGainReduction,
                );
            });
            hint(shown.header_response, Control::Effects);
        });
    });
    edit
}

fn sink_picker(ui: &mut egui::Ui, sink: &mut String, sinks: &[ListedSink]) -> egui::Response {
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
                let item_label = sink_label(item);
                if ui
                    .selectable_label(sink == &item.node_name, item_label)
                    .clicked()
                {
                    *sink = item.node_name.clone();
                }
            }
        })
        .response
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
        let (rect, response) = ui.allocate_exact_size(egui::vec2(58.0, 16.0), egui::Sense::hover());
        if source_muted {
            paint_muted_badge(ui, rect);
            hint(response, Control::SourceMuted);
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

fn record_row(ui: &mut egui::Ui, view: RecordView<'_>, toggle: &mut bool) {
    use omamix_core::record::RecordState;
    ui.horizontal(|ui| match view.state {
        RecordState::Recording => {
            if hint(ui.button("Stop"), Control::Record).clicked() {
                *toggle = true;
            }
            let minutes = view.seconds / 60;
            let seconds = view.seconds % 60;
            ui.label(format!("{minutes:02}:{seconds:02}  {}", view.path));
        }
        RecordState::Finishing => {
            ui.label("Saving...");
        }
        RecordState::Failed => {
            if hint(ui.button(label(Control::Record)), Control::Record).clicked() {
                *toggle = true;
            }
            ui.colored_label(ui.visuals().warn_fg_color, view.message);
        }
        RecordState::Idle => {
            if hint(ui.button(label(Control::Record)), Control::Record).clicked() {
                *toggle = true;
            }
            if !view.message.is_empty() {
                ui.label(view.message);
            }
        }
    });
    if view.dropped > 0 {
        ui.label(format!("dropped {} frames", view.dropped));
    }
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
        show_spectrum: view.show_spectrum,
        reset_integrated: false,
        publish_mix_minus: view.publish_mix_minus,
        record_toggle: false,
        clear_clip: false,
    };
    ui.group(|ui| {
        let width = ui.available_width();
        ui.set_width(width);
        ui.vertical(|ui| {
            ui.set_width(width);
            ui.horizontal(|ui| {
                ui.strong("Master");
                hint(
                    ui.checkbox(&mut edit.show_lufs, label(Control::Lufs)),
                    Control::Lufs,
                );
                hint(
                    ui.checkbox(&mut edit.show_scope, label(Control::Scope)),
                    Control::Scope,
                );
                hint(
                    ui.checkbox(&mut edit.show_spectrum, label(Control::Spectrum)),
                    Control::Spectrum,
                );
                hint(
                    ui.checkbox(&mut edit.publish_mix_minus, label(Control::MixMinus)),
                    Control::MixMinus,
                );
            });
            if edit.publish_mix_minus {
                hint(
                    ui.label("Point the call app at Mix Minus, not Mix Mic."),
                    Control::MixMinus,
                );
            }
            record_row(ui, view.record, &mut edit.record_toggle);
            hint(
                ui.checkbox(&mut edit.monitor_mix, label(Control::Listen)),
                Control::Listen,
            );
            if edit.monitor_mix {
                let names: Vec<&str> = view
                    .strips
                    .iter()
                    .filter(|strip| strip.listen_exclude)
                    .map(|strip| strip.name.as_str())
                    .collect();
                if !names.is_empty() {
                    ui.label(format!("Not in Listen: {}", names.join(", ")));
                }
            }
            ui.horizontal(|ui| {
                hint(ui.label(label(Control::ListenOn)), Control::ListenOn);
                hint(
                    sink_picker(ui, &mut edit.monitor_sink, view.sinks),
                    Control::ListenOn,
                );
            });
            hint(
                ui.label(label(Control::ListenVolume)),
                Control::ListenVolume,
            );
            let response = hint_above(
                listen_fader(ui, &mut edit.listen_trim_db),
                Control::ListenVolume,
            );
            fader_db_readout(
                ui,
                &mut edit.listen_trim_db,
                &response,
                FaderInputKind::Listen,
            );
            if view.listen_rate_fault {
                hint(
                    ui.label("Listen rate does not match and cannot be resampled"),
                    Control::ListenRateFault,
                );
            }
            for app in view.double_capture {
                hint(ui.label(double_capture_line(app)), Control::DoubleCapture);
            }
            for line in listen_lines(
                edit.monitor_mix,
                &edit.monitor_sink,
                view.sinks,
                view.strips,
                view.catalog,
                view.default_source,
            ) {
                if let Some(control) = help::listen_line_control(&line) {
                    hint(ui.label(line), control);
                } else {
                    ui.label(line);
                }
            }
            hint(
                ui.label(format!(
                    "null {}   short {}   nonfinite {}   quantum changes {}   quantum {}",
                    view.null_cycles,
                    view.short_cycles,
                    view.nonfinite,
                    view.quantum_changes,
                    view.quantum
                )),
                Control::TapCounters,
            );
            duck_controls(ui, &mut edit.duck, view.sidechains);
            hint(ui.label(MASTER_FADER_TITLE), Control::MasterLevel);
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                edit.clear_clip =
                    meter_column(ui, view.meters, Control::MasterMeter, Control::MasterClip);
                ui.vertical(|ui| {
                    hint(ui.label(label(Control::MasterLevel)), Control::MasterLevel);
                    let response =
                        hint_above(db_fader(ui, &mut edit.fader_db), Control::MasterLevel);
                    fader_db_readout(ui, &mut edit.fader_db, &response, FaderInputKind::Channel);
                });
            });
            hint(
                ui.label(format!(
                    "peak {}  rms {}",
                    format_db(view.meters.peak.peak_db()),
                    format_db(view.meters.rms_db)
                )),
                Control::MasterMeter,
            );
            if view.show_lufs && lufs_readout(ui, view.loudness) {
                edit.reset_integrated = true;
            }
            if view.show_scope {
                hint(ui.label("scope"), Control::MasterWave);
                let width = ui.available_width();
                hint(scope_plot(ui, view.scope, width, 48.0), Control::MasterWave);
            }
            if view.show_spectrum {
                hint(ui.label("spectrum"), Control::MasterSpectrum);
                let width = ui.available_width();
                hint(
                    spectrum_plot(ui, view.spectrum, width, 48.0),
                    Control::MasterSpectrum,
                );
            }
            let eq_section = egui::CollapsingHeader::new(label(Control::MasterEq))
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
            hint(eq_section.header_response, Control::MasterEq);
            hint(ui.label("Chain"), Control::ChainHeading);
            chain_rows(ui, view.chain, &mut edit.chain);
            hint(
                ui.label(format!("latency {:.1} ms", view.latency_ms)),
                Control::Latency,
            );
            comp_controls(ui, u64::MAX - 1, &mut edit.comp);
            hint(
                ui.label(format!(
                    "gain reduction {} / {}",
                    format_db(view.comp_reduction_db),
                    format_db(view.limit_reduction_db)
                )),
                Control::MasterGainReduction,
            );
            limit_controls(ui, u64::MAX - 2, &mut edit.limit);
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
        hint(
            ui.checkbox(&mut edit.enabled, label(Control::Ducking)),
            Control::Ducking,
        );
        let caption = choices
            .iter()
            .find(|choice| choice.role == edit.sidechain)
            .map(|choice| choice.label.as_str())
            .unwrap_or("Auto");
        ui.horizontal(|ui| {
            hint(ui.label(label(Control::DuckTrigger)), Control::DuckTrigger);
            hint(
                egui::ComboBox::from_id_salt("duck-sidechain")
                    .selected_text(caption)
                    .show_ui(ui, |ui| {
                        for choice in choices {
                            if ui
                                .selectable_label(
                                    edit.sidechain == choice.role,
                                    choice.label.as_str(),
                                )
                                .clicked()
                            {
                                edit.sidechain = choice.role.clone();
                            }
                        }
                    })
                    .response,
                Control::DuckTrigger,
            );
        });
        range_slider(
            ui,
            &mut edit.threshold_db,
            DUCK_THRESHOLD_MIN_DB..=DUCK_THRESHOLD_MAX_DB,
            " dB",
            Control::DuckThreshold,
        );
        range_slider(
            ui,
            &mut edit.depth_db,
            DUCK_DEPTH_MIN_DB..=DUCK_DEPTH_MAX_DB,
            " dB",
            Control::DuckDepth,
        );
        range_slider(
            ui,
            &mut edit.attack_ms,
            DUCK_ATTACK_MIN_MS..=DUCK_ATTACK_MAX_MS,
            " ms",
            Control::DuckAttack,
        );
        range_slider(
            ui,
            &mut edit.release_ms,
            DUCK_RELEASE_MIN_MS..=DUCK_RELEASE_MAX_MS,
            " ms",
            Control::DuckRelease,
        );
        range_slider(
            ui,
            &mut edit.hold_ms,
            DUCK_HOLD_MIN_MS..=DUCK_HOLD_MAX_MS,
            " ms",
            Control::DuckHold,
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
        hint(
            ui.checkbox(&mut edit.enabled, label(Control::Eq)),
            Control::Eq,
        );
        if hint(ui.button(label(Control::Flat)), Control::Flat).clicked() {
            edit.reset = true;
        }
    });
    ui.horizontal(|ui| {
        hint(
            ui.checkbox(&mut edit.hpf_enabled, label(Control::HighPass)),
            Control::HighPass,
        );
        let slider_w = ui.available_width().max(80.0);
        hint_above_enabled(
            ui.add_sized(
                [slider_w, ui.spacing().interact_size.y],
                egui::Slider::new(&mut edit.hpf_hz, HPF_MIN_HZ..=HPF_MAX_HZ)
                    .suffix(" Hz")
                    .text(label(Control::HighPassCutoff)),
            ),
            Control::HighPassCutoff,
        );
    });
    ui.horizontal(|ui| {
        for (index, hz) in EQ_BAND_HZ.iter().enumerate() {
            ui.push_id((salt, index), |ui| {
                ui.vertical(|ui| {
                    ui.set_width(band_w);
                    hint(ui.label(band_caption(*hz)), Control::EqBand);
                    let inactive = EqSettings::flat(sample_rate).band_disabled(index);
                    let response = hint_above(
                        band_fader(ui, &mut edit.bands[index], !inactive, fader_w),
                        Control::EqBand,
                    );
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
    response
}

fn limit_controls(ui: &mut egui::Ui, salt: u64, edit: &mut LimitEdit) {
    ui.push_id(("limit", salt), |ui| {
        hint(ui.label("Limiter"), Control::LimiterHeading);
        range_slider(
            ui,
            &mut edit.ceiling_db,
            LIMIT_CEILING_MIN_DB..=LIMIT_CEILING_MAX_DB,
            " dBTP",
            Control::LimitCeiling,
        );
        range_slider(
            ui,
            &mut edit.lookahead_ms,
            LIMIT_LOOKAHEAD_MIN_MS..=LIMIT_LOOKAHEAD_MAX_MS,
            " ms",
            Control::LimitLookahead,
        );
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            if hint(
                ui.button(label(Control::ResetCeiling)),
                Control::ResetCeiling,
            )
            .clicked()
            {
                edit.ceiling_db = LIMIT_CEILING_DEFAULT_DB;
            }
            if hint(
                ui.button(label(Control::ResetLookahead)),
                Control::ResetLookahead,
            )
            .clicked()
            {
                edit.lookahead_ms = LIMIT_LOOKAHEAD_DEFAULT_MS;
            }
        });
    });
}

fn comp_controls(ui: &mut egui::Ui, salt: u64, edit: &mut CompEdit) {
    ui.push_id(("comp", salt), |ui| {
        hint(
            ui.checkbox(&mut edit.enabled, label(Control::Compressor)),
            Control::Compressor,
        );
        range_slider(
            ui,
            &mut edit.threshold_db,
            COMP_THRESHOLD_MIN_DB..=COMP_THRESHOLD_MAX_DB,
            " dB",
            Control::CompThreshold,
        );
        range_slider(
            ui,
            &mut edit.ratio,
            COMP_RATIO_MIN..=COMP_RATIO_MAX,
            ":1",
            Control::CompRatio,
        );
        range_slider(
            ui,
            &mut edit.attack_ms,
            COMP_ATTACK_MIN_MS..=COMP_ATTACK_MAX_MS,
            " ms",
            Control::CompAttack,
        );
        range_slider(
            ui,
            &mut edit.release_ms,
            COMP_RELEASE_MIN_MS..=COMP_RELEASE_MAX_MS,
            " ms",
            Control::CompRelease,
        );
        range_slider(
            ui,
            &mut edit.makeup_db,
            COMP_MAKEUP_MIN_DB..=COMP_MAKEUP_MAX_DB,
            " dB",
            Control::CompMakeup,
        );
    });
}

fn range_slider(
    ui: &mut egui::Ui,
    value: &mut f32,
    range: std::ops::RangeInclusive<f32>,
    suffix: &str,
    control: Control,
) {
    hint_above(
        ui.add(
            egui::Slider::new(value, range)
                .text(label(control))
                .suffix(suffix),
        ),
        control,
    );
}

fn chain_rows(ui: &mut egui::Ui, chain: &MasterChain, edit: &mut ChainEdit) {
    let blocks = chain.blocks();
    for index in 0..blocks.len() {
        let (up_ok, down_ok) = reorder_move_enabled(blocks, index);
        ui.push_id(("chain", index), |ui| {
            ui.horizontal(|ui| {
                if index < edit.bypass.len() {
                    hint(
                        ui.checkbox(&mut edit.bypass[index], label(Control::ChainBypass)),
                        Control::ChainBypass,
                    );
                }
                ui.label(blocks[index].kind_id());
                if up_ok && hint(ui.button(label(Control::ChainUp)), Control::ChainUp).clicked() {
                    edit.move_up = Some(index);
                }
                if down_ok
                    && hint(ui.button(label(Control::ChainDown)), Control::ChainDown).clicked()
                {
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
        hint(
            ui.label(format!(
                "M {} LUFS",
                loudness::format_lufs(reading.momentary_lufs)
            )),
            Control::LufsReading,
        );
        hint(
            ui.label(format!(
                "S {} LUFS",
                loudness::format_lufs(reading.short_term_lufs)
            )),
            Control::LufsReading,
        );
        hint(
            ui.label(format!("I {integrated} LUFS")),
            Control::LufsReading,
        );
    });
    ui.horizontal(|ui| {
        hint(
            ui.label(format!("peak {}", format_db(reading.peak_db))),
            Control::LufsReading,
        );
        if hint(
            ui.small_button(label(Control::ResetIntegrated)),
            Control::ResetIntegrated,
        )
        .clicked()
        {
            reset = true;
        }
    });
    reset
}

pub enum AppOfferAction {
    Add(AppKey),
    AddRoute(AppKey),
    Dismiss(AppKey),
}

const APP_OFFER_VISIBLE: usize = 3;

pub fn app_offer_banner(
    ui: &mut egui::Ui,
    offers: &[AppOffer],
    at_cap: bool,
) -> Option<AppOfferAction> {
    if offers.is_empty() {
        return None;
    }
    let mut action = None;
    ui.group(|ui| {
        let visible = offers.len().min(APP_OFFER_VISIBLE);
        for offer in offers.iter().take(visible) {
            ui.horizontal(|ui| {
                hint(
                    ui.label(format!(
                        "New audio app: {} ({})",
                        offer.application_name, offer.binary
                    )),
                    Control::AppOffer,
                );
                let key = offer.key.clone();
                let add = ui.add_enabled(!at_cap, egui::Button::new(label(Control::AppOfferAdd)));
                if at_cap {
                    add.clone().on_disabled_hover_text("strip limit reached");
                } else {
                    hint(add.clone(), Control::AppOfferAdd);
                }
                if add.clicked() {
                    action = Some(AppOfferAction::Add(key.clone()));
                }
                let add_route =
                    ui.add_enabled(!at_cap, egui::Button::new(label(Control::AppOfferAddRoute)));
                if at_cap {
                    add_route
                        .clone()
                        .on_disabled_hover_text("strip limit reached");
                } else {
                    hint(add_route.clone(), Control::AppOfferAddRoute);
                }
                if add_route.clicked() {
                    action = Some(AppOfferAction::AddRoute(key.clone()));
                }
                if hint(
                    ui.button(label(Control::AppOfferDismiss)),
                    Control::AppOfferDismiss,
                )
                .clicked()
                {
                    action = Some(AppOfferAction::Dismiss(key));
                }
            });
        }
        if offers.len() > APP_OFFER_VISIBLE {
            ui.label(format!("+{} more", offers.len() - APP_OFFER_VISIBLE));
        }
    });
    action
}

fn spectrum_plot(ui: &mut egui::Ui, bands: &[f32], width: f32, height: f32) -> egui::Response {
    let width = width.max(80.0).min(ui.available_width().max(80.0));
    let (rect, response) = ui.allocate_exact_size(egui::vec2(width, height), egui::Sense::hover());
    let painter = ui.painter_at(rect);
    painter.rect_filled(
        rect,
        egui::CornerRadius::same(3),
        egui::Color32::from_rgb(24, 24, 28),
    );
    let inner = rect.shrink(3.0);
    if bands.is_empty() || inner.width() < 2.0 {
        return response;
    }
    let count = bands.len();
    let bar_w = (inner.width() / count as f32).max(1.0);
    const MIN_DB: f32 = -90.0;
    for (index, &db) in bands.iter().enumerate() {
        let norm = ((db - MIN_DB) / -MIN_DB).clamp(0.0, 1.0);
        let bar_h = norm * inner.height();
        let x = inner.left() + index as f32 * bar_w;
        let bar_rect = egui::Rect::from_min_size(
            egui::pos2(x, inner.bottom() - bar_h),
            egui::vec2(bar_w * 0.85, bar_h),
        );
        painter.rect_filled(
            bar_rect,
            egui::CornerRadius::ZERO,
            egui::Color32::from_rgb(80, 160, 220),
        );
    }
    response
}

fn scope_plot(ui: &mut egui::Ui, wave: &Waveform, width: f32, height: f32) -> egui::Response {
    let width = width.max(80.0).min(ui.available_width().max(80.0));
    let (rect, response) = ui.allocate_exact_size(egui::vec2(width, height), egui::Sense::hover());
    paint_scope(ui, rect, wave);
    response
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

fn meter_column(
    ui: &mut egui::Ui,
    meters: &StripMeters,
    control: Control,
    clip_control: Control,
) -> bool {
    ui.vertical(|ui| {
        hint(ui.label("meter"), control);
        let (led_rect, led) = ui.allocate_exact_size(egui::vec2(18.0, 12.0), egui::Sense::click());
        hint(led.clone(), clip_control);
        paint_clip_led(ui, led_rect, meters.clip_lit, meters.clip_on);
        let (rect, response) =
            ui.allocate_exact_size(egui::vec2(18.0, 220.0), egui::Sense::hover());
        hint(response, control);
        paint_meter(ui, rect, meters.rms_db, meters.peak.peak_db());
        led.clicked()
    })
    .inner
}

fn paint_clip_led(ui: &mut egui::Ui, rect: egui::Rect, lit: bool, on: bool) {
    let painter = ui.painter_at(rect);
    let center = rect.center();
    let color = if lit && on {
        egui::Color32::from_rgb(220, 48, 48)
    } else {
        egui::Color32::from_rgb(70, 40, 42)
    };
    painter.circle_filled(center, 5.0, color);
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

#[cfg(test)]
pub(crate) const FADER_INPUT_HINT: &str = "Drag a fader, or click it and use arrow keys. Shift fine, PageUp/PageDown coarse, double-click or Home for 0 dB, Ctrl-click to type. Faders set this strip's level in Mix Mic. Use Mix Mic as the microphone in OBS or Chrome.";

pub(crate) const NOBODY_LISTENING: &str = "Nobody is using Mix Mic yet.";

pub(crate) const ROUTED_THROUGH_LISTEN: &str = "Routed apps are heard only through Listen.";

const HARDWARE_MONITOR_HINT: &str = "If this device has hardware mic monitoring, set it to playback so you do not hear your voice twice.";

fn double_capture_line(app: &str) -> String {
    format!("Double capture: {app}. Record Mix Mic only.")
}

fn detail_is_healthy(detail: &str) -> bool {
    detail == "Mix Mic published" || detail == "attached"
}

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
                hint(ui.label(label(Control::TypeDb)), Control::TypeDb);
                let mut text = ui.ctx().data_mut(|data| {
                    data.get_temp_mut_or_insert_with(text_id, || kind.edit_caption(*db))
                        .clone()
                });
                let edit = hint(ui.text_edit_singleline(&mut text), Control::TypeDb);
                ui.ctx()
                    .data_mut(|data| *data.get_temp_mut_or_default::<String>(text_id) = text);
                if hint(ui.button(label(Control::TypeOk)), Control::TypeOk).clicked() {
                    pending.commit = true;
                }
                if hint(ui.button(label(Control::TypeCancel)), Control::TypeCancel).clicked() {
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
    let readout = hint(ui.selectable_label(false, caption), Control::DbReadout);
    if readout.clicked() {
        ui.ctx().data_mut(|data| {
            *data.get_temp_mut_or_default::<bool>(anchor.id.with("db_type")) = true;
        });
    }
    db_type_popup(ui, db, anchor, kind, readout.rect);
}

fn fader_eq_readout(ui: &mut egui::Ui, db: &mut f32, anchor: &egui::Response) {
    let caption = format!("{:.1}", *db);
    let readout = hint(ui.selectable_label(false, caption), Control::DbReadout);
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
    response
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
    response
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
    response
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
            hint(ui.strong("Microphone"), Control::SetupMic);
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
            hint(
                ui.radio_value(&mut view.state.mic, MicChoice::Default, default_label),
                Control::SetupMic,
            );
            for device in view.captures {
                let shares = omamix_core::device_role::shares_device_id(
                    &device.device_id,
                    sink_ids.iter().copied(),
                );
                let role = setup::device_role_label(device, true, shares);
                let caption = setup::entry_label(role, &device.description, &device.node_name);
                hint(
                    ui.radio_value(
                        &mut view.state.mic,
                        MicChoice::Device(device.node_name.clone()),
                        caption,
                    ),
                    Control::SetupMic,
                );
            }
        });
        ui.vertical(|ui| {
            ui.set_max_width(column);
            hint(ui.strong("Listen output"), Control::SetupListen);
            for device in view.sinks {
                let shares = omamix_core::device_role::shares_device_id(
                    &device.device_id,
                    capture_ids.iter().copied(),
                );
                let role = setup::device_role_label(device, false, shares);
                let caption = setup::entry_label(role, &device.description, &device.node_name);
                hint(
                    ui.radio_value(
                        &mut view.state.sink,
                        Some(device.node_name.clone()),
                        caption,
                    ),
                    Control::SetupListen,
                );
            }
            hint(
                ui.radio_value(
                    &mut view.state.sink,
                    Some("default".to_string()),
                    "Default sink",
                ),
                Control::SetupListen,
            );
        });
    });
    let notice = setup::setup_notice(view.state, view.captures, view.sinks, view.default_source);
    if notice.combo {
        hint_line(ui, HARDWARE_MONITOR_HINT);
    }
    if notice.speaker {
        hint_line(ui, SPEAKER_WARNING);
    }
    if notice.hfp {
        hint_line(ui, BLUETOOTH_HFP_WARNING);
    }
    ui.add_space(8.0);
    let sink_ready = view
        .state
        .sink
        .as_ref()
        .is_some_and(|sink| !sink.is_empty());
    ui.add_enabled_ui(sink_ready, |ui| {
        hint(
            ui.checkbox(&mut view.state.listen, label(Control::SetupListenOn)),
            Control::SetupListenOn,
        );
    });
    if !sink_ready {
        view.state.listen = false;
    }
    hint(
        ui.checkbox(&mut view.state.other_desktop, label(Control::SetupOther)),
        Control::SetupOther,
    );
    hint(
        ui.checkbox(&mut view.state.highpass, label(Control::SetupHighpass)),
        Control::SetupHighpass,
    );
    ui.add_space(8.0);
    ui.horizontal(|ui| {
        if hint(
            ui.button(label(Control::SetupConfirm)),
            Control::SetupConfirm,
        )
        .clicked()
        {
            action.confirm = true;
        }
        if hint(ui.button(label(Control::SetupSkip)), Control::SetupSkip).clicked() {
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

fn hint_line(ui: &mut egui::Ui, line: &str) {
    if let Some(control) = help::listen_line_control(line) {
        hint(ui.label(line), control);
    } else {
        ui.label(line);
    }
}

fn show_forced_tooltip(ui: &egui::Ui, response: &egui::Response, control: Control) {
    let text = tooltip(control);
    let ctx = ui.ctx().clone();
    egui::Area::new(response.id.with("forced-tip"))
        .fixed_pos(response.rect.left_bottom() + egui::vec2(0.0, 4.0))
        .order(egui::Order::Tooltip)
        .show(&ctx, |ui| {
            egui::Frame::popup(ui.style()).show(ui, |ui| {
                ui.set_max_width(280.0);
                ui.label(text);
            });
        });
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum BarSource {
    Default,
    Listed(usize),
    Other,
}

pub(crate) struct WindowBar<'a> {
    pub engine: &'a str,
    pub attached: bool,
    pub mic: &'a HeaderMic,
    pub xruns: u64,
    pub detail: &'a str,
    pub mix_count: &'a str,
    pub listen_underruns: u64,
    pub listen_overruns: u64,
    pub listen_fill: u32,
    pub null_cycles: u64,
    pub short_cycles: u64,
    pub nonfinite: u64,
    pub quantum_changes: u64,
    pub quantum: u32,
    pub double_capture: &'a [String],
    pub nobody: Option<&'a str>,
    pub routed: Option<&'a str>,
    pub retarget_note: &'a str,
    pub save_note: &'a str,
    pub preset_name: &'a mut String,
    pub preset_names: &'a [String],
    pub preset_pick: usize,
    pub preset_note: &'a str,
    pub source_caption: &'a str,
    pub source_labels: &'a [String],
    pub source: BarSource,
}

pub(crate) struct WindowBarEdit {
    pub mic_mute: Option<bool>,
    pub save_preset: bool,
    pub load_preset: bool,
    pub refresh_presets: bool,
    pub preset_pick: usize,
    pub refresh_sources: bool,
    pub add_strip: bool,
    pub source: BarSource,
}

pub(crate) fn window_bar(ui: &mut egui::Ui, bar: WindowBar<'_>) -> WindowBarEdit {
    let mut edit = WindowBarEdit {
        mic_mute: None,
        save_preset: false,
        load_preset: false,
        refresh_presets: false,
        preset_pick: bar.preset_pick,
        refresh_sources: false,
        add_strip: false,
        source: bar.source,
    };
    ui.horizontal(|ui| {
        ui.heading("omamix");
        hint(ui.label(format!("engine: {}", bar.engine)), Control::Engine);
        edit.mic_mute = header_mic_control(ui, bar.mic);
        if bar.attached {
            hint(ui.label("mode: attached"), Control::Attached);
        }
        hint(ui.label(format!("xruns {}", bar.xruns)), Control::Xruns);
        ui.separator();
        if !bar.detail.is_empty() && !detail_is_healthy(bar.detail) {
            ui.label(bar.detail);
        }
        let mix = hint(ui.label(bar.mix_count), Control::MixMicClients);
        if bar.routed.is_some() {
            hint(mix, Control::RoutedApps);
        }
    });
    for app in bar.double_capture {
        hint(ui.label(double_capture_line(app)), Control::DoubleCapture);
    }
    if let Some(text) = bar.nobody {
        hint(ui.label(text), Control::NobodyListening);
    }
    if !bar.retarget_note.is_empty() {
        ui.label(bar.retarget_note);
    }
    if !bar.save_note.is_empty() {
        ui.label(bar.save_note);
    }
    ui.horizontal(|ui| {
        hint(ui.label(label(Control::PresetName)), Control::PresetName);
        hint(
            ui.text_edit_singleline(bar.preset_name),
            Control::PresetName,
        );
        if hint(ui.button(label(Control::SavePreset)), Control::SavePreset).clicked() {
            edit.save_preset = true;
        }
    });
    ui.horizontal(|ui| {
        let caption = bar
            .preset_names
            .get(bar.preset_pick)
            .map(String::as_str)
            .unwrap_or(label(Control::PresetList));
        hint(
            egui::ComboBox::from_id_salt("preset-picker")
                .selected_text(caption)
                .show_ui(ui, |ui| {
                    for (index, name) in bar.preset_names.iter().enumerate() {
                        if ui
                            .selectable_label(bar.preset_pick == index, name.as_str())
                            .clicked()
                        {
                            edit.preset_pick = index;
                        }
                    }
                })
                .response,
            Control::PresetList,
        );
        if hint(ui.button(label(Control::LoadPreset)), Control::LoadPreset).clicked() {
            edit.load_preset = true;
        }
        if hint(
            ui.button(label(Control::RefreshPresets)),
            Control::RefreshPresets,
        )
        .clicked()
        {
            edit.refresh_presets = true;
        }
    });
    if !bar.preset_note.is_empty() {
        ui.label(bar.preset_note);
    }
    ui.separator();
    let diagnostics = egui::CollapsingHeader::new("Diagnostics")
        .id_salt("header-diagnostics")
        .show(ui, |ui| {
            hint(
                ui.label(format!(
                    "listen underruns {}   overruns {}   fill {}",
                    bar.listen_underruns, bar.listen_overruns, bar.listen_fill
                )),
                Control::ListenCounters,
            );
            hint(
                ui.label(format!(
                    "null {}   short {}   nonfinite {}   quantum changes {}   quantum {}",
                    bar.null_cycles,
                    bar.short_cycles,
                    bar.nonfinite,
                    bar.quantum_changes,
                    bar.quantum
                )),
                Control::TapCounters,
            );
        });
    let diagnostics_header = hint(diagnostics.header_response, Control::ListenCounters);
    hint(diagnostics_header, Control::TapCounters);
    ui.horizontal(|ui| {
        if hint(
            ui.button(label(Control::RefreshSources)),
            Control::RefreshSources,
        )
        .clicked()
        {
            edit.refresh_sources = true;
        }
        hint(ui.label(label(Control::Source)), Control::Source);
        let selected = bar.source;
        hint(
            egui::ComboBox::from_id_salt("source-picker")
                .selected_text(bar.source_caption)
                .show_ui(ui, |ui| {
                    if ui
                        .selectable_label(selected == BarSource::Default, "Default source")
                        .clicked()
                    {
                        edit.source = BarSource::Default;
                    }
                    for (index, caption) in bar.source_labels.iter().enumerate() {
                        if ui
                            .selectable_label(
                                selected == BarSource::Listed(index),
                                caption.as_str(),
                            )
                            .clicked()
                        {
                            edit.source = BarSource::Listed(index);
                        }
                    }
                    if ui
                        .selectable_label(selected == BarSource::Other, "other desktop")
                        .clicked()
                    {
                        edit.source = BarSource::Other;
                    }
                })
                .response,
            Control::Source,
        );
        if hint(ui.button(label(Control::AddStrip)), Control::AddStrip).clicked() {
            edit.add_strip = true;
        }
    });
    edit
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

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
                    show_duck_tooltip: false,
                    auto_route: false,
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
        assert!(app_text.contains("Leave out of Mix Minus"));
        assert!(app_text.contains("Leave out of Listen"));
        assert!(app_text.contains("Don't duck"));
        let device = omamix_core::Strip::new(
            2,
            "mic",
            SourceKind::CaptureDevice {
                node_name: "mic-node".into(),
            },
        );
        assert!(paint_strip(&device, None, true).contains("Leave out of Mix Minus"));
        assert!(paint_strip(&device, None, true).contains("Leave out of Listen"));
        let mut excluded = app.clone();
        excluded.listen_exclude = true;
        let status = paint_master(true, "", &[], &[excluded], &[], None);
        assert!(status.contains("Not in Listen: call"));
        let hidden = paint_master(false, "", &[], std::slice::from_ref(&app), &[], None);
        assert!(!hidden.contains("Not in Listen"));
        let off = paint_master(true, "", &[], &[], &[], None);
        assert!(off.contains("Mix Minus for calls"));
        assert!(!off.contains("Calls"));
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
                    listen_rate_fault: false,
                    listen_trim_db: 0.0,
                    null_cycles: 0,
                    short_cycles: 0,
                    nonfinite: 0,
                    quantum_changes: 0,
                    quantum: 0,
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
                    show_spectrum: false,
                    spectrum: &[],
                    loudness: omamix_core::loudness::LoudnessReading::silence(),
                    scope: &scope,
                    strips: &[],
                    catalog: &[],
                    default_source: None,
                    publish_mix_minus: true,
                    record: RecordView::idle(),
                },
            );
        });
        let on = painted(&output);
        output.textures_delta.clear();
        assert!(on.contains("Mix Minus for calls"));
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

    fn paint_record(record: RecordView<'_>) -> String {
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
                    listen_rate_fault: false,
                    listen_trim_db: 0.0,
                    null_cycles: 0,
                    short_cycles: 0,
                    nonfinite: 0,
                    quantum_changes: 0,
                    quantum: 0,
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
                    show_spectrum: false,
                    spectrum: &[],
                    loudness: omamix_core::loudness::LoudnessReading::silence(),
                    scope: &scope,
                    strips: &[],
                    catalog: &[],
                    default_source: None,
                    publish_mix_minus: false,
                    record,
                },
            );
        });
        let text = painted(&output);
        output.textures_delta.clear();
        text
    }

    #[test]
    fn record_row_states() {
        use omamix_core::record::RecordState;
        let idle = paint_record(RecordView::idle());
        assert!(idle.contains("Record"));
        assert!(!idle.contains("Stop"));
        assert!(!idle.contains("Saving"));
        let path = "omamix-19700101-000000.wav";
        let recording = paint_record(RecordView {
            state: RecordState::Recording,
            seconds: 7,
            path,
            dropped: 0,
            message: "",
        });
        assert!(recording.contains("Stop"));
        assert!(recording.contains("00:07"));
        assert!(recording.contains(path));
        let finishing = paint_record(RecordView {
            state: RecordState::Finishing,
            seconds: 7,
            path,
            dropped: 0,
            message: "",
        });
        assert!(finishing.contains("Saving..."));
        let failed = paint_record(RecordView {
            state: RecordState::Failed,
            seconds: 0,
            path: "",
            dropped: 0,
            message: "no audio yet",
        });
        assert!(failed.contains("no audio yet"));
        let dropped = paint_record(RecordView {
            state: RecordState::Recording,
            seconds: 1,
            path,
            dropped: 3,
            message: "",
        });
        assert!(dropped.contains("dropped 3 frames"));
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
                    listen_rate_fault: false,
                    listen_trim_db: 6.0,
                    null_cycles: 0,
                    short_cycles: 0,
                    nonfinite: 0,
                    quantum_changes: 0,
                    quantum: 0,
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
                    show_spectrum: false,
                    spectrum: &[],
                    loudness: omamix_core::loudness::LoudnessReading::silence(),
                    scope: &scope,
                    strips,
                    catalog,
                    default_source,
                    publish_mix_minus: false,
                    record: RecordView::idle(),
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
        assert!(combo.contains("Listen volume"));
        assert!(combo.contains("Listen on"));
        assert!(!combo.contains("listen underruns"));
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
        assert!(idle.nobody.unwrap().contains("Nobody is using Mix Mic yet"));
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

    #[test]
    fn header_normal_state_hides_verbose_copy() {
        let header = paint_header_bar();
        assert!(!header.contains("listen underruns"));
        assert!(!header.contains("quantum changes"));
        assert!(!header.contains("Hover over any control"));
        assert!(!header.contains("Faders shape Mix Mic"));
        assert!(header.contains("Nobody is using Mix Mic yet."));
        assert!(header.contains("Double capture: Recorder. Record Mix Mic only."));
        assert!(header.contains("Diagnostics"));
        assert!(!header.contains("Mix Mic published"));
        assert!(!header.contains("Routed apps are heard only through Listen."));
    }

    #[test]
    fn hint_above_paints_strip_and_master() {
        let _ = paint_app_strip(true);
        let _ = paint_device_strip();
        let _ = paint_full_master();
        let (align, alternatives) = crate::help::tooltip_aligns_above();
        assert_eq!(align, egui::RectAlign::TOP_START);
        assert!(
            alternatives
                .iter()
                .all(|align| *align != egui::RectAlign::BOTTOM
                    && *align != egui::RectAlign::BOTTOM_START
                    && *align != egui::RectAlign::BOTTOM_END)
        );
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

    fn wide_raw(time: f64, pointer: Option<egui::Pos2>) -> egui::RawInput {
        let mut events = Vec::new();
        if let Some(pos) = pointer {
            events.push(egui::Event::PointerMoved(pos));
        }
        egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::pos2(0.0, 0.0),
                egui::vec2(1600.0, 2400.0),
            )),
            time: Some(time),
            events,
            viewport_id: egui::ViewportId::ROOT,
            ..Default::default()
        }
    }

    fn finish(mut output: egui::FullOutput) -> String {
        let text = painted(&output);
        output.textures_delta.clear();
        text
    }

    fn text_center(output: &egui::FullOutput, needle: &str) -> Option<egui::Pos2> {
        fn walk(shape: &egui::epaint::Shape, needle: &str) -> Option<egui::Pos2> {
            match shape {
                egui::epaint::Shape::Text(text) if text.galley.text().contains(needle) => {
                    Some(text.galley.rect.translate(text.pos.to_vec2()).center())
                }
                egui::epaint::Shape::Vec(shapes) => {
                    shapes.iter().find_map(|shape| walk(shape, needle))
                }
                _ => None,
            }
        }
        output
            .shapes
            .iter()
            .find_map(|clipped| walk(&clipped.shape, needle))
    }

    fn assert_controls(got: &BTreeSet<Control>, expected: &[Control]) {
        let want: BTreeSet<Control> = expected.iter().copied().collect();
        let missing: Vec<Control> = want.difference(got).copied().collect();
        let extra: Vec<Control> = got.difference(&want).copied().collect();
        assert!(
            missing.is_empty() && extra.is_empty(),
            "missing {missing:?}\nextra {extra:?}"
        );
    }

    fn near(left: f32, right: f32) {
        assert!((left - right).abs() < 0.001, "{left} vs {right}");
    }

    const APP_OFFER_CONTROLS: &[Control] = &[
        Control::AppOffer,
        Control::AppOfferAdd,
        Control::AppOfferAddRoute,
        Control::AppOfferDismiss,
    ];

    const HEADER_CONTROLS: &[Control] = &[
        Control::HeaderMic,
        Control::HeaderMicPick,
        Control::PresetName,
        Control::SavePreset,
        Control::PresetList,
        Control::LoadPreset,
        Control::RefreshPresets,
        Control::RefreshSources,
        Control::Source,
        Control::AddStrip,
        Control::Engine,
        Control::Attached,
        Control::MixMicClients,
        Control::Xruns,
        Control::ListenCounters,
        Control::TapCounters,
        Control::DoubleCapture,
        Control::NobodyListening,
        Control::RoutedApps,
    ];

    const APP_CONTROLS: &[Control] = &[
        Control::StripLevel,
        Control::StripTrim,
        Control::DbReadout,
        Control::Pan,
        Control::Mute,
        Control::Solo,
        Control::RemoveStrip,
        Control::RouteToOmamix,
        Control::AutoRoute,
        Control::DuckExclude,
        Control::MixMinusExclude,
        Control::ListenExclude,
        Control::Effects,
        Control::NoiseReduction,
        Control::NrAmount,
        Control::StripGainReduction,
        Control::Eq,
        Control::Flat,
        Control::HighPass,
        Control::HighPassCutoff,
        Control::EqBand,
        Control::Compressor,
        Control::CompThreshold,
        Control::CompRatio,
        Control::CompAttack,
        Control::CompRelease,
        Control::CompMakeup,
        Control::StripMeter,
        Control::StripClip,
        Control::SourceMuted,
        Control::RouteStatus,
        Control::PeerRate,
        Control::RouteSilent,
        Control::StripWave,
    ];

    const DEVICE_CONTROLS: &[Control] = &[
        Control::StripMeter,
        Control::StripClip,
        Control::SourceMuted,
        Control::StripLevel,
        Control::StripTrim,
        Control::DbReadout,
        Control::Pan,
        Control::Mute,
        Control::Solo,
        Control::RemoveStrip,
        Control::DuckExclude,
        Control::MixMinusExclude,
        Control::ListenExclude,
        Control::Effects,
    ];

    const MASTER_CONTROLS: &[Control] = &[
        Control::Lufs,
        Control::Scope,
        Control::Spectrum,
        Control::Listen,
        Control::ListenOn,
        Control::ListenVolume,
        Control::MixMinus,
        Control::Record,
        Control::Ducking,
        Control::DuckTrigger,
        Control::DuckThreshold,
        Control::DuckDepth,
        Control::DuckAttack,
        Control::DuckRelease,
        Control::DuckHold,
        Control::MasterLevel,
        Control::ResetIntegrated,
        Control::MasterEq,
        Control::ChainBypass,
        Control::ChainUp,
        Control::ChainDown,
        Control::LimitCeiling,
        Control::LimitLookahead,
        Control::ResetCeiling,
        Control::ResetLookahead,
        Control::DbReadout,
        Control::TapCounters,
        Control::DoubleCapture,
        Control::ListenRateFault,
        Control::MasterMeter,
        Control::MasterClip,
        Control::LufsReading,
        Control::MasterGainReduction,
        Control::Latency,
        Control::MasterWave,
        Control::MasterSpectrum,
        Control::LimiterHeading,
        Control::ChainHeading,
        Control::ListenPick,
        Control::ListeningOn,
        Control::ListenHardware,
        Control::ListenSpeaker,
        Control::ListenBluetooth,
        Control::Eq,
        Control::Flat,
        Control::HighPass,
        Control::HighPassCutoff,
        Control::EqBand,
        Control::Compressor,
        Control::CompThreshold,
        Control::CompRatio,
        Control::CompAttack,
        Control::CompRelease,
        Control::CompMakeup,
    ];

    const POPUP_CONTROLS: &[Control] = &[Control::TypeDb, Control::TypeOk, Control::TypeCancel];

    const SETUP_CONTROLS: &[Control] = &[
        Control::SetupMic,
        Control::SetupListen,
        Control::SetupListenOn,
        Control::SetupOther,
        Control::SetupHighpass,
        Control::SetupConfirm,
        Control::SetupSkip,
    ];

    fn paint_app_offer_banner() {
        let ctx = egui::Context::default();
        let offer = AppOffer {
            key: ("player".into(), "player-bin".into()),
            application_name: "Player".into(),
            binary: "player-bin".into(),
        };
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            let _ = app_offer_banner(ui, std::slice::from_ref(&offer), false);
        });
        output.textures_delta.clear();
    }

    fn paint_header_bar() -> String {
        let mut name = String::from("desk");
        let names = vec!["desk".to_string()];
        let labels = vec!["Mic node".to_string()];
        let apps = vec!["Recorder".to_string()];
        let mic = HeaderMic {
            mute: false,
            note: HEADER_MIC_PICK.to_string(),
        };
        let ctx = egui::Context::default();
        let output = ctx.run_ui(wide_raw(0.0, None), |ui| {
            window_bar(
                ui,
                WindowBar {
                    engine: "null",
                    attached: true,
                    mic: &mic,
                    xruns: 1,
                    detail: "Mix Mic published",
                    mix_count: "Mix Mic: 0 listening",
                    listen_underruns: 0,
                    listen_overruns: 0,
                    listen_fill: 0,
                    null_cycles: 1,
                    short_cycles: 2,
                    nonfinite: 3,
                    quantum_changes: 4,
                    quantum: 1024,
                    double_capture: &apps,
                    nobody: Some(NOBODY_LISTENING),
                    routed: Some(ROUTED_THROUGH_LISTEN),
                    retarget_note: "",
                    save_note: "",
                    preset_name: &mut name,
                    preset_names: &names,
                    preset_pick: 0,
                    preset_note: "",
                    source_caption: "Default source",
                    source_labels: &labels,
                    source: BarSource::Default,
                },
            );
        });
        finish(output)
    }

    fn paint_app_strip(expand: bool) -> String {
        use omamix_core::route::RouteKey;
        let strip = omamix_core::Strip::new(
            11,
            "browser",
            SourceKind::Application(RouteKey::new("browser", "browser")),
        );
        let wave = Waveform::new();
        let ctx = egui::Context::default();
        let output = ctx.run_ui(wide_raw(0.0, None), |ui| {
            strip_panel(
                ui,
                &strip,
                &StripMeters::silent(),
                1.5,
                48_000,
                expand,
                StripFace {
                    source_muted: true,
                    scope: Some(&wave),
                    route: Some(RouteState::Routed),
                    monitor_mix: false,
                    peer_rate: 48_000,
                    graph_rate: 48_000,
                    show_duck_tooltip: false,
                    auto_route: false,
                },
            );
        });
        finish(output)
    }

    fn paint_device_strip() -> String {
        let strip = capture_strip("mic-node");
        let ctx = egui::Context::default();
        let output = ctx.run_ui(wide_raw(0.0, None), |ui| {
            strip_panel(
                ui,
                &strip,
                &StripMeters::silent(),
                0.0,
                48_000,
                false,
                StripFace {
                    source_muted: true,
                    scope: None,
                    route: None,
                    monitor_mix: true,
                    peer_rate: 0,
                    graph_rate: 48_000,
                    show_duck_tooltip: false,
                    auto_route: false,
                },
            );
        });
        finish(output)
    }

    fn paint_full_master() -> String {
        let meters = StripMeters::silent();
        let comp = omamix_core::comp::CompSettings::bypass(48_000);
        let chain_comp = omamix_core::comp::CompSettings::bypass(48_000);
        let limit = omamix_core::limit::LimitSettings::master(48_000);
        let (chain, warnings) = omamix_core::effect::MasterChain::from_blocks(&[
            omamix_core::effect::EffectBlock::compressor(chain_comp),
            omamix_core::effect::EffectBlock::gain(0.0),
            omamix_core::effect::EffectBlock::limiter(limit),
        ]);
        assert!(warnings.is_empty(), "{warnings:?}");
        let duck = omamix_core::duck::Ducking::off();
        let scope = Waveform::new();
        let choices = duck_sidechain_choices(&[]);
        let apps = vec!["Recorder".to_string()];
        let ctx = egui::Context::default();
        let output = ctx.run_ui(wide_raw(0.0, None), |ui| {
            master_panel(
                ui,
                MasterView {
                    fader_db: 0.0,
                    meters: &meters,
                    eq_enabled: false,
                    eq: omamix_core::eq::EqSettings::flat(48_000),
                    comp,
                    chain: &chain,
                    comp_reduction_db: 0.0,
                    limit_reduction_db: 0.0,
                    limit_ceiling_db: -1.0,
                    limit_lookahead_ms: 5.0,
                    listen_rate_fault: true,
                    listen_trim_db: 0.0,
                    null_cycles: 0,
                    short_cycles: 0,
                    nonfinite: 0,
                    quantum_changes: 0,
                    quantum: 0,
                    double_capture: &apps,
                    latency_ms: 1.5,
                    sample_rate: 48_000,
                    monitor_mix: true,
                    monitor_sink: "",
                    sinks: &[],
                    ducking: &duck,
                    sidechains: &choices,
                    show_lufs: true,
                    show_scope: true,
                    show_spectrum: true,
                    loudness: omamix_core::loudness::LoudnessReading::silence(),
                    scope: &scope,
                    spectrum: &[0.0, -20.0, -40.0],
                    strips: &[],
                    catalog: &[],
                    default_source: None,
                    publish_mix_minus: true,
                    record: RecordView::idle(),
                },
            );
        });
        finish(output)
    }

    fn paint_type_popup() {
        let ctx = egui::Context::default();
        let output = ctx.run_ui(wide_raw(0.0, None), |ui| {
            let response = ui.label("anchor");
            let open_id = response.id.with("db_type");
            ui.ctx().data_mut(|data| {
                *data.get_temp_mut_or_default::<bool>(open_id) = true;
            });
            let mut db = -6.0f32;
            db_type_popup(
                ui,
                &mut db,
                &response,
                FaderInputKind::Channel,
                response.rect,
            );
        });
        let _ = finish(output);
    }

    fn paint_first_run() {
        let mut state = SetupState::new();
        let ctx = egui::Context::default();
        let output = ctx.run_ui(wide_raw(0.0, None), |ui| {
            setup_panel(
                ui,
                SetupView {
                    captures: &[],
                    sinks: &[],
                    default_source: None,
                    state: &mut state,
                },
            );
        });
        let _ = finish(output);
    }

    fn paint_listen_warnings() {
        let mic = capture_strip("combo-source");
        let _ = paint_master(
            true,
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
        let _ = paint_master(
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
        let _ = paint_master(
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
    }

    #[test]
    fn every_surface_registers_its_controls() {
        let mut union = BTreeSet::new();
        for control in HEADER_CONTROLS
            .iter()
            .chain(APP_OFFER_CONTROLS)
            .chain(APP_CONTROLS)
            .chain(DEVICE_CONTROLS)
            .chain(MASTER_CONTROLS)
            .chain(POPUP_CONTROLS)
            .chain(SETUP_CONTROLS)
        {
            union.insert(*control);
        }
        let all: BTreeSet<Control> = Control::ALL.iter().copied().collect();
        let missing: Vec<Control> = all.difference(&union).copied().collect();
        let extra: Vec<Control> = union.difference(&all).copied().collect();
        assert!(
            missing.is_empty() && extra.is_empty(),
            "table missing {missing:?}\nextra {extra:?}"
        );

        crate::help::clear_registered();
        let header = paint_header_bar();
        assert!(!header.contains("Hover over any control"));
        assert!(header.contains("Refresh sources"));
        assert!(header.contains("Source"));
        assert!(!header.contains("Drag a fader"));
        assert_controls(&crate::help::take_registered(), HEADER_CONTROLS);

        crate::help::clear_registered();
        paint_app_offer_banner();
        assert_controls(&crate::help::take_registered(), APP_OFFER_CONTROLS);

        crate::help::clear_registered();
        let app = paint_app_strip(true);
        assert!(app.contains("Don't duck"));
        assert!(app.contains("Leave out of Mix Minus"));
        assert!(app.contains("Amount"));
        assert!(app.contains("Makeup gain"));
        assert_controls(&crate::help::take_registered(), APP_CONTROLS);

        crate::help::clear_registered();
        let device = paint_device_strip();
        assert!(device.contains("Don't duck"));
        assert!(device.contains("Leave out of Mix Minus"));
        assert!(!device.contains("Route to omamix"));
        assert_controls(&crate::help::take_registered(), DEVICE_CONTROLS);

        crate::help::clear_registered();
        let _ = paint_full_master();
        paint_listen_warnings();
        assert_controls(&crate::help::take_registered(), MASTER_CONTROLS);

        crate::help::clear_registered();
        paint_type_popup();
        assert_controls(&crate::help::take_registered(), POPUP_CONTROLS);

        crate::help::clear_registered();
        paint_first_run();
        assert_controls(&crate::help::take_registered(), SETUP_CONTROLS);
    }

    #[test]
    fn dont_duck_tooltip_is_painted() {
        use omamix_core::route::RouteKey;
        let strip = omamix_core::Strip::new(
            12,
            "browser",
            SourceKind::Application(RouteKey::new("browser", "browser")),
        );
        let ctx = egui::Context::default();
        ctx.all_styles_mut(|style| {
            style.interaction.tooltip_delay = 0.0;
            style.interaction.show_tooltips_only_when_still = false;
        });
        let mut pointer = egui::pos2(48.0, 520.0);
        let mut saw = false;
        let sentence = "It only applies while Ducking is on.";
        for frame in 0..5 {
            let output = ctx.run_ui(wide_raw(frame as f64 * 0.25, Some(pointer)), |ui| {
                strip_panel(
                    ui,
                    &strip,
                    &StripMeters::silent(),
                    0.0,
                    48_000,
                    false,
                    StripFace {
                        source_muted: false,
                        scope: None,
                        route: None,
                        monitor_mix: true,
                        peer_rate: 0,
                        graph_rate: 0,
                        show_duck_tooltip: false,
                        auto_route: false,
                    },
                );
            });
            if let Some(pos) = text_center(&output, "Don't duck") {
                pointer = pos;
            }
            if painted(&output).contains(sentence) {
                saw = true;
            }
            drop(finish(output));
        }
        assert!(saw, "tooltip was not painted");
    }

    #[test]
    fn feature_controls_stay_visible_when_switches_are_off() {
        let open = paint_app_strip(true);
        assert!(open.contains("Don't duck"));
        assert!(open.contains("Leave out of Mix Minus"));
        assert!(open.contains("Amount"));
        assert!(open.contains("Makeup gain"));
        assert!(open.contains("ratio"));
        assert!(!open.contains("Loudness"));
        assert!(!open.contains("Waveform"));
        let master = paint_full_master();
        assert!(master.contains("Ducking"));
        assert!(master.contains("Triggered by"));
        assert!(master.contains("threshold"));
        assert!(master.contains("depth"));
        assert!(master.contains("attack"));
        assert!(master.contains("release"));
        assert!(master.contains("hold"));
        assert!(master.contains("Makeup gain"));
        assert!(master.contains("Mix Minus for calls"));
        assert!(master.contains("Listen volume"));
        assert!(master.contains("Listen on"));
        assert!(master.contains("LUFS"));
        assert!(master.contains("Scope"));
        assert!(!master.contains("Calls"));
        assert!(!master.contains("Timing"));
        assert!(!master.contains("Loudness"));
        assert!(!master.contains("Waveform"));
        assert!(!master.contains("listen underruns"));
    }

    #[test]
    fn exclude_flags_survive_a_render_with_both_features_off() {
        use omamix_core::route::RouteKey;
        let mut strip = omamix_core::Strip::new(
            9,
            "call",
            SourceKind::Application(RouteKey::new("call", "call")),
        );
        strip.duck_exclude = true;
        strip.mix_minus_exclude = true;
        strip.listen_exclude = true;
        let ctx = egui::Context::default();
        let output = ctx.run_ui(wide_raw(0.0, None), |ui| {
            let edit = strip_panel(
                ui,
                &strip,
                &StripMeters::silent(),
                0.0,
                48_000,
                false,
                StripFace {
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
            assert!(edit.duck_exclude);
            assert!(edit.mix_minus_exclude);
            assert!(edit.listen_exclude);
            strip.duck_exclude = edit.duck_exclude;
            strip.mix_minus_exclude = edit.mix_minus_exclude;
            strip.listen_exclude = edit.listen_exclude;
        });
        let _ = finish(output);
        let mut scene = omamix_core::Scene::empty("kept");
        scene.master.publish_mix_minus = false;
        assert!(!scene.ducking.enabled());
        scene.strips.push(strip);
        let dir = omamix_core::test_temp_dir("slice38-kept");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("scene.toml");
        omamix_core::scene_file::save_scene_file(&path, &scene).unwrap();
        let loaded = omamix_core::scene_file::load_scene_file(&path).unwrap();
        assert!(loaded.strips[0].duck_exclude);
        assert!(loaded.strips[0].mix_minus_exclude);
        assert!(loaded.strips[0].listen_exclude);
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("duck_exclude = true"));
        assert!(text.contains("mix_minus_exclude = true"));
        assert!(text.contains("listen_exclude = true"));
    }

    #[test]
    fn a_scene_from_7accd58_loads_with_the_same_values() {
        let text = r#"
version = 1
name = "voice"
setup_done = true

[[strips]]
role = "app:call:call"
name = "call"
id = 7
fader_db = -4.0
trim_db = 2.5
mute = true
solo = false
pan = -0.25
enabled = true
route_to_omamix = true
duck_exclude = true
mix_minus_exclude = true
eq_enabled = true
nr_enabled = true
nr_mix = 0.4
monitor_headphones = true

[strips.eq]
sample_rate = 48000
hpf_enabled = true
hpf_hz = 100.0
bands = [0.0, 3.5, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]

[strips.compressor]
sample_rate = 48000
enabled = true
threshold_db = -12.0
ratio = 3.0
attack_ms = 12.0
release_ms = 80.0
makeup_db = 1.5

[master]
fader_db = -3.0
listen_trim_db = -6.0
eq_enabled = false
compressor_enabled = false
limiter_enabled = true
limiter_ceiling_dbtp = -2.0
monitor_mix = true
monitor_sink = "desk"
show_lufs = true
show_scope = false
publish_mix_minus = true

[ducking]
enabled = true
threshold_db = -18.0
depth_db = 6.0
attack_ms = 15.0
release_ms = 220.0
hold_ms = 100.0
sidechain = "default"
"#;
        let dir = omamix_core::test_temp_dir("slice38-old-scene");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("scene.toml");
        std::fs::write(&path, text).unwrap();
        let scene = omamix_core::scene_file::load_scene_file(&path).unwrap();
        let strip = &scene.strips[0];
        near(strip.fader_db, -4.0);
        near(strip.input_gain_db, 2.5);
        assert!(strip.mute);
        assert!(!strip.solo);
        near(strip.pan, -0.25);
        assert!(strip.route_to_omamix);
        assert!(strip.duck_exclude);
        assert!(strip.mix_minus_exclude);
        assert!(!strip.listen_exclude);
        assert!(strip.eq_enabled);
        assert!(strip.nr_enabled);
        near(strip.nr_mix, 0.4);
        assert!(strip.eq.hpf_enabled());
        near(strip.eq.hpf_hz(), 100.0);
        near(strip.eq.band_db()[1], 3.5);
        assert!(strip.comp.enabled());
        near(strip.comp.threshold_db(), -12.0);
        near(strip.comp.ratio(), 3.0);
        near(strip.comp.attack_ms(), 12.0);
        near(strip.comp.release_ms(), 80.0);
        near(strip.comp.makeup_db(), 1.5);
        near(scene.master.fader_db(), -3.0);
        near(scene.master.listen_trim_db(), -6.0);
        assert!(scene.master.monitor_mix);
        assert_eq!(scene.master.monitor_sink, "desk");
        assert!(scene.master.show_lufs);
        assert!(!scene.master.show_scope);
        assert!(scene.master.publish_mix_minus);
        near(scene.master.limiter_ceiling_dbtp, -2.0);
        assert!(scene.ducking.enabled());
        near(scene.ducking.threshold_db(), -18.0);
        near(scene.ducking.depth_db(), 6.0);
        near(scene.ducking.attack_ms(), 15.0);
        near(scene.ducking.release_ms(), 220.0);
        near(scene.ducking.hold_ms(), 100.0);
        assert_eq!(scene.ducking.sidechain(), "default");
        omamix_core::scene_file::save_scene_file(&path, &scene).unwrap();
        let saved = std::fs::read_to_string(&path).unwrap();
        assert!(!saved.contains("monitor_headphones"));
        let again = omamix_core::scene_file::load_scene_file(&path).unwrap();
        assert!(again.strips[0].duck_exclude);
        assert!(again.strips[0].mix_minus_exclude);
        near(again.strips[0].fader_db, -4.0);
        assert!(again.master.publish_mix_minus);
        assert_eq!(again.ducking.sidechain(), "default");
    }

    fn press_at(time: f64, pos: egui::Pos2, pressed: bool) -> egui::RawInput {
        let mut raw = wide_raw(time, Some(pos));
        raw.events.push(egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::default(),
        });
        raw
    }

    fn drop_frame(mut output: egui::FullOutput) {
        output.textures_delta.clear();
    }

    #[test]
    fn high_pass_cutoff_edits_while_the_filter_is_off() {
        let ctx = egui::Context::default();
        let mut edit = eq_edit(false, omamix_core::eq::EqSettings::flat(48_000));
        assert!(!edit.hpf_enabled);
        let start = edit.hpf_hz;
        let laid = ctx.run_ui(wide_raw(0.0, None), |ui| {
            eq_controls(ui, 1, &mut edit, 48_000, EqLayout::Strip);
        });
        let value = text_center(&laid, " Hz").expect("cutoff readout");
        drop_frame(laid);
        drop_frame(ctx.run_ui(press_at(0.1, value, true), |ui| {
            eq_controls(ui, 1, &mut edit, 48_000, EqLayout::Strip);
        }));
        let dragged = value + egui::vec2(160.0, 0.0);
        drop_frame(ctx.run_ui(wide_raw(0.2, Some(dragged)), |ui| {
            eq_controls(ui, 1, &mut edit, 48_000, EqLayout::Strip);
        }));
        assert!(
            (edit.hpf_hz - start).abs() > 1.0,
            "cutoff stayed {start}, got {}",
            edit.hpf_hz
        );
        assert!(!edit.hpf_enabled);
    }
}
