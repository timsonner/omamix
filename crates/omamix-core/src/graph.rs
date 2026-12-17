//! Scene graph: strips, solo/mute, and the master bus.
//!
//! This is the data the UI edits and the audio engine will apply. It has no
//! PipeWire types.

use crate::auto_route::AutoRouteRule;
use crate::comp::CompSettings;
use crate::db::{self, BelowMin};
use crate::duck::{self, DuckBlock, Ducking};
use crate::effect::MasterChain;
use crate::eq::EqSettings;
use crate::fader;
use crate::limit::LimitSettings;
use crate::route::{self, OwnClient, PlaybackStream, SourceKind};

/// Input trim range from the v1 spec. Independent of any measured mic level.
pub const INPUT_GAIN_MIN_DB: f32 = -24.0;
pub const INPUT_GAIN_MAX_DB: f32 = 24.0;

/// Master limiter ceiling from the v1 spec.
pub const LIMITER_CEILING_DBTP: f32 = -1.0;
pub const LISTEN_TRIM_MIN_DB: f32 = -24.0;
pub const LISTEN_TRIM_MAX_DB: f32 = 12.0;
pub const FADE_FRAMES: usize = 64;

pub fn sanitize_listen_trim_db(db: f32) -> f32 {
    if !db.is_finite() {
        return 0.0;
    }
    db.clamp(LISTEN_TRIM_MIN_DB, LISTEN_TRIM_MAX_DB)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct StripId(pub u64);

#[derive(Clone, Debug, PartialEq)]
pub struct Strip {
    pub id: StripId,
    pub name: String,
    pub source: SourceKind,
    pub fader_db: f32,
    pub mute: bool,
    pub solo: bool,
    pub pan: f32,
    pub input_gain_db: f32,
    /// False makes the strip silent. A silent strip's solo flag does not
    /// silence the other strips.
    pub enabled: bool,
    pub route_to_omamix: bool,
    /// Off publishes a flat EQ and leaves `eq` stored for the next time it is on.
    pub eq_enabled: bool,
    pub eq: EqSettings,
    pub comp: CompSettings,
    pub duck_exclude: bool,
    pub mix_minus_exclude: bool,
    pub listen_exclude: bool,
    pub nr_enabled: bool,
    pub nr_mix: f32,
}

impl Strip {
    pub fn new(id: u64, name: impl Into<String>, source: SourceKind) -> Self {
        Self {
            id: StripId(id),
            name: name.into(),
            source,
            fader_db: 0.0,
            mute: false,
            solo: false,
            pan: 0.0,
            input_gain_db: 0.0,
            enabled: true,
            route_to_omamix: false,
            eq_enabled: false,
            eq: EqSettings::flat(48_000),
            comp: CompSettings::bypass(48_000),
            duck_exclude: false,
            mix_minus_exclude: false,
            listen_exclude: false,
            nr_enabled: false,
            nr_mix: 1.0,
        }
    }

    pub fn set_nr_mix(&mut self, mix: f32) {
        self.nr_mix = if mix.is_finite() {
            mix.clamp(0.0, 1.0)
        } else {
            1.0
        };
    }

    pub fn set_input_gain_db(&mut self, db: f32) {
        self.input_gain_db =
            db::sanitize_db(db, INPUT_GAIN_MIN_DB, INPUT_GAIN_MAX_DB, BelowMin::Clamp);
    }

    pub fn audible(&self, any_solo: bool) -> bool {
        if !self.enabled || self.mute {
            return false;
        }
        if any_solo { self.solo } else { true }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct MasterBus {
    fader_db: f32,
    listen_trim_db: f32,
    pub eq_enabled: bool,
    pub compressor_enabled: bool,
    /// On by default. Ceiling is [`LIMITER_CEILING_DBTP`].
    pub limiter_enabled: bool,
    pub limiter_ceiling_dbtp: f32,
    pub monitor_mix: bool,
    pub monitor_sink: String,
    pub show_lufs: bool,
    pub show_scope: bool,
    pub show_spectrum: bool,
    pub publish_mix_minus: bool,
    pub eq: EqSettings,
    pub comp: CompSettings,
    pub limit: LimitSettings,
    /// Master effect order. The default is the compressor, then the limiter.
    pub chain: MasterChain,
}

impl MasterBus {
    pub fn fader_db(&self) -> f32 {
        self.fader_db
    }

    /// Same finite range as a channel fader. NaN mutes. +∞ clamps to the max boost.
    pub fn set_fader_db(&mut self, db: f32) {
        self.fader_db = fader::sanitize_fader_db(db);
    }

    pub fn listen_trim_db(&self) -> f32 {
        self.listen_trim_db
    }

    pub fn set_listen_trim_db(&mut self, db: f32) {
        self.listen_trim_db = sanitize_listen_trim_db(db);
    }

    /// Copy `comp` and `limit` onto the matching chain blocks.
    ///
    /// Order, bypass, and any gain blocks stay as they are.
    pub fn sync_chain_params(&mut self) {
        self.chain.mirror_settings(self.comp, self.limit);
    }
}

impl Default for MasterBus {
    fn default() -> Self {
        Self {
            fader_db: 0.0,
            listen_trim_db: 0.0,
            eq_enabled: false,
            compressor_enabled: false,
            limiter_enabled: true,
            limiter_ceiling_dbtp: LIMITER_CEILING_DBTP,
            monitor_mix: false,
            monitor_sink: String::new(),
            show_lufs: false,
            show_scope: false,
            show_spectrum: false,
            publish_mix_minus: false,
            eq: EqSettings::flat(48_000),
            comp: CompSettings::bypass(48_000),
            limit: LimitSettings::master(48_000),
            chain: MasterChain::standard(),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Scene {
    pub name: String,
    pub strips: Vec<Strip>,
    pub master: MasterBus,
    pub ducking: Ducking,
    pub auto_route: Vec<AutoRouteRule>,
}

impl Scene {
    pub fn empty(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            strips: Vec::new(),
            master: MasterBus::default(),
            ducking: Ducking::off(),
            auto_route: Vec::new(),
        }
    }

    pub fn duck_block(&self, slots: &[(u64, u32)]) -> DuckBlock {
        let side_id = resolve_sidechain_id(&self.ducking, &self.strips);
        let side_slot = side_id
            .and_then(|id| slot_for(slots, id))
            .unwrap_or(duck::DUCK_SIDECHAIN_NONE);
        let mut mask = 0u64;
        for strip in &self.strips {
            if !strip.duck_exclude {
                continue;
            }
            let Some(slot) = slot_for(slots, strip.id.0) else {
                continue;
            };
            if slot < 64 {
                mask |= 1_u64 << slot;
            }
        }
        self.ducking.to_block(side_slot, mask)
    }

    pub fn ensure_default_capture_strip(&mut self) -> bool {
        if self
            .strips
            .iter()
            .any(|strip| matches!(strip.source, SourceKind::DefaultSource))
        {
            return false;
        }
        let id = self
            .strips
            .iter()
            .map(|strip| strip.id.0)
            .max()
            .unwrap_or(0)
            .saturating_add(1);
        self.strips
            .push(Strip::new(id, "default", SourceKind::DefaultSource));
        true
    }

    /// One strip so the UI shell has something to draw. Not a saved preset.
    pub fn placeholder() -> Self {
        let mut scene = Self::empty("Untitled");
        scene.strips.push(Strip::new(
            1,
            "Strip",
            SourceKind::CaptureDevice {
                node_name: String::new(),
            },
        ));
        scene.strips[0].fader_db = -12.0;
        scene
    }

    pub fn any_solo(&self) -> bool {
        self.strips.iter().any(|strip| strip.enabled && strip.solo)
    }

    pub fn audible_strips(&self) -> Vec<&Strip> {
        let any_solo = self.any_solo();
        self.strips
            .iter()
            .filter(|strip| strip.audible(any_solo))
            .collect()
    }

    fn has_other_desktop(&self) -> bool {
        self.strips
            .iter()
            .any(|strip| matches!(strip.source, SourceKind::OtherDesktopAudio))
    }

    /// Playback streams the "other desktop audio" strip taps, one capture each.
    ///
    /// A stream that already has an [`SourceKind::Application`] strip is omitted,
    /// so it is not mixed twice. Nodes with `omamix.owned` set are omitted too,
    /// which keeps headphone sends and the monitor of the final mix out of Mix Mic.
    pub fn other_desktop_streams<'a>(
        &self,
        streams: &'a [PlaybackStream],
        own: Option<&OwnClient>,
        graph: Option<&route::LoopGraph<'_>>,
    ) -> Vec<&'a PlaybackStream> {
        streams
            .iter()
            .filter(|stream| self.is_in_other_desktop(stream, own, graph))
            .collect()
    }

    pub fn is_in_other_desktop(
        &self,
        stream: &PlaybackStream,
        own: Option<&OwnClient>,
        graph: Option<&route::LoopGraph<'_>>,
    ) -> bool {
        if !self.has_other_desktop()
            || !route::tap_allowed(stream, own, graph, route::TapScope::SharedClient)
        {
            return false;
        }
        !self.strips.iter().any(|strip| {
            matches!(&strip.source, SourceKind::Application(key) if key.matches_stream(stream))
        })
    }

    /// Nodes this scene will create. Each one carries [`OMAMIX_OWNED_KEY`].
    ///
    /// Mix Mic is the public adapter. The mix engine is a separate filter.
    pub fn owned_outputs(&self) -> Vec<OwnedOutput> {
        let mut outputs = vec![OwnedOutput {
            role: OwnedRole::MixMic,
        }];
        if self.master.monitor_mix {
            outputs.push(OwnedOutput {
                role: OwnedRole::MonitorFinalMix,
            });
        }
        if self.strips.iter().any(|strip| strip.route_to_omamix) {
            outputs.push(OwnedOutput {
                role: OwnedRole::DesktopSink,
            });
        }
        if self.master.publish_mix_minus {
            outputs.push(OwnedOutput {
                role: OwnedRole::MixMinus,
            });
        }
        outputs
    }
}

/// A node the process itself publishes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OwnedOutput {
    pub role: OwnedRole,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OwnedRole {
    /// The public Mix Mic source: `media.class` Audio/Source/Virtual,
    /// `node.name` [`route::MIX_MIC_NODE_NAME`]. The mix engine is a separate
    /// filter node. Strip taps are input ports on that filter.
    MixMic,
    MonitorFinalMix,
    DesktopSink,
    MixMinus,
}

/// Property key stamped on nodes this process creates, after they are bound.
/// Registry globals do not carry it. The loop guard uses [`OwnClient`] first.
pub const OMAMIX_OWNED_KEY: &str = "omamix.owned";

/// `omamix.owned` plus `object.linger=false` for every node we publish.
pub fn owned_output_properties(output: &OwnedOutput) -> Vec<(&'static str, &'static str)> {
    let mut props = vec![(OMAMIX_OWNED_KEY, "true"), ("object.linger", "false")];
    match output.role {
        OwnedRole::MixMic => {
            props.push(("node.name", route::MIX_MIC_NODE_NAME));
            props.push(("node.description", "Mix Mic"));
            props.push(("media.class", "Audio/Source/Virtual"));
            props.push(("node.virtual", "true"));
        }
        OwnedRole::MonitorFinalMix => {
            props.push(("node.description", "omamix monitor"));
            props.push(("media.class", "Stream/Output/Audio"));
        }
        OwnedRole::DesktopSink => {
            props.push(("node.name", crate::desktop_route::DESKTOP_NODE_NAME));
            props.push(("node.description", "omamix Desktop"));
            props.push(("media.class", "Audio/Sink/Virtual"));
            props.push(("node.virtual", "true"));
        }
        OwnedRole::MixMinus => {
            props.push(("node.name", route::MIX_MINUS_NODE_NAME));
            props.push(("node.description", "Mix Minus"));
            props.push(("media.class", "Audio/Source/Virtual"));
            props.push(("node.virtual", "true"));
        }
    }
    props
}

/// True only when the output's property bag lacks [`OMAMIX_OWNED_KEY`].
/// Every role we publish sets that key, so this returns false for them.
/// Dropping the key makes the test fail.
pub fn owned_output_feeds_mix_mic(output: &OwnedOutput) -> bool {
    !owned_output_properties(output)
        .iter()
        .any(|(key, value)| *key == OMAMIX_OWNED_KEY && *value == "true")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MicResolveError {
    None,
    Ambiguous,
    Missing,
}

pub fn strip_role_label(source: &SourceKind) -> &'static str {
    match source {
        SourceKind::DefaultSource => "DefaultSource",
        SourceKind::CaptureDevice { .. } => "CaptureDevice",
        SourceKind::Application(_) => "Application",
        SourceKind::OtherDesktopAudio => "OtherDesktop",
    }
}

pub fn resolve_mic_strip(
    strips: &[Strip],
    selector: Option<&str>,
) -> Result<usize, MicResolveError> {
    if let Some(selector) = selector {
        return resolve_named_strip(strips, selector);
    }
    let defaults = strip_indexes(strips, |strip| {
        matches!(strip.source, SourceKind::DefaultSource)
    });
    if defaults.len() == 1 {
        return Ok(defaults[0]);
    }
    let captures = strip_indexes(strips, |strip| {
        matches!(strip.source, SourceKind::CaptureDevice { .. })
    });
    if captures.len() == 1 {
        return Ok(captures[0]);
    }
    if defaults.is_empty() && captures.is_empty() {
        Err(MicResolveError::None)
    } else {
        Err(MicResolveError::Ambiguous)
    }
}

fn strip_indexes(strips: &[Strip], keep: impl Fn(&Strip) -> bool) -> Vec<usize> {
    strips
        .iter()
        .enumerate()
        .filter(|(_, strip)| keep(strip))
        .map(|(index, _)| index)
        .collect()
}

fn resolve_named_strip(strips: &[Strip], selector: &str) -> Result<usize, MicResolveError> {
    let selector = selector.trim();
    if selector.is_empty() {
        return Err(MicResolveError::Missing);
    }
    if let Ok(id) = selector.parse::<u64>() {
        let matches = strip_indexes(strips, |strip| strip.id.0 == id);
        if matches.len() == 1 {
            return Ok(matches[0]);
        }
        if matches.len() > 1 {
            return Err(MicResolveError::Ambiguous);
        }
    }
    let matches = strip_indexes(strips, |strip| strip.name == selector);
    match matches.len() {
        1 => Ok(matches[0]),
        0 => Err(MicResolveError::Missing),
        _ => Err(MicResolveError::Ambiguous),
    }
}

pub fn capture_sidechain_role(source: &SourceKind) -> Option<String> {
    match source {
        SourceKind::DefaultSource => Some("default".to_string()),
        SourceKind::CaptureDevice { node_name } => Some(format!("device:{node_name}")),
        _ => None,
    }
}

fn resolve_sidechain_id(ducking: &Ducking, strips: &[Strip]) -> Option<u64> {
    let wanted = ducking.sidechain();
    if !wanted.is_empty()
        && let Some(strip) = strips
            .iter()
            .find(|strip| capture_sidechain_role(&strip.source).as_deref() == Some(wanted))
    {
        return Some(strip.id.0);
    }
    strips
        .iter()
        .find(|strip| matches!(strip.source, SourceKind::DefaultSource))
        .or_else(|| {
            strips
                .iter()
                .find(|strip| matches!(strip.source, SourceKind::CaptureDevice { .. }))
        })
        .map(|strip| strip.id.0)
}

fn slot_for(slots: &[(u64, u32)], id: u64) -> Option<u32> {
    slots
        .iter()
        .filter(|(strip_id, _)| *strip_id == id)
        .map(|(_, slot)| *slot)
        .min()
}

pub const MONITOR_SINK_DEFAULT: &str = "default";

pub const MONITOR_NODE_NAME: &str = "omamix.monitor";

pub fn headphone_node_name(id: u64) -> String {
    format!("omamix.headphone.{id}")
}

pub fn monitor_sink_is_empty(sink: &str) -> bool {
    sink.trim().is_empty()
}

pub fn assign_monitor_sink_on_enable(master: &mut MasterBus) {
    if monitor_sink_is_empty(&master.monitor_sink) {
        master.monitor_sink = MONITOR_SINK_DEFAULT.to_string();
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MonitorLink {
    None,
    Node(String),
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MonitorSinkLock {
    setting: String,
    locked: Option<String>,
}

impl MonitorSinkLock {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn locked_name(&self) -> Option<&str> {
        self.locked.as_deref()
    }

    pub fn target(&mut self, setting: &str, default_sink: Option<&str>) -> MonitorLink {
        let setting = setting.trim();
        if setting != self.setting {
            self.setting = setting.to_string();
            self.locked = None;
        }
        if setting.is_empty() {
            self.locked = None;
            return MonitorLink::None;
        }
        if setting == MONITOR_SINK_DEFAULT {
            if self.locked.is_none()
                && let Some(name) = default_sink.map(str::trim).filter(|name| !name.is_empty())
                && !cue_node_is_ours(name)
            {
                self.locked = Some(name.to_string());
            }
            return match &self.locked {
                Some(name) => MonitorLink::Node(name.clone()),
                None => MonitorLink::None,
            };
        }
        if cue_node_is_ours(setting) {
            self.locked = None;
            return MonitorLink::None;
        }
        self.locked = Some(setting.to_string());
        MonitorLink::Node(setting.to_string())
    }
}

pub fn cue_node_is_ours(name: &str) -> bool {
    name == route::MIX_MIC_NODE_NAME
        || name == route::MIX_MINUS_NODE_NAME
        || name == "omamix.mix-engine"
        || name == MONITOR_NODE_NAME
        || name == crate::desktop_route::DESKTOP_NODE_NAME
        || name.starts_with("omamix.headphone.")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db;
    use crate::fader;
    use crate::route::{self, PlaybackStream, RouteKey};

    fn app_strip(id: u64, name: &str, solo: bool, mute: bool) -> Strip {
        let mut strip = Strip::new(id, name, SourceKind::Application(RouteKey::new(name, name)));
        strip.solo = solo;
        strip.mute = mute;
        strip
    }

    #[test]
    fn route_on_does_not_spawn_a_headphone_send() {
        let mut scene = Scene::empty("t");
        scene.strips.push(app_strip(1, "player", false, false));
        scene.strips[0].route_to_omamix = true;
        let values: Vec<&str> = scene
            .owned_outputs()
            .iter()
            .flat_map(|output| owned_output_properties(output))
            .map(|(_, value)| value)
            .collect();
        assert!(values.contains(&crate::desktop_route::DESKTOP_NODE_NAME));
        assert!(values.iter().all(|value| !value.contains("headphone")));
    }

    #[test]
    fn no_solo_plays_every_unmuted_strip() {
        let mut scene = Scene::empty("t");
        scene.strips.push(app_strip(1, "mic", false, false));
        scene.strips.push(app_strip(2, "mpv", false, true));
        scene.strips.push(app_strip(3, "chrome", false, false));
        let names: Vec<_> = scene
            .audible_strips()
            .iter()
            .map(|s| s.name.as_str())
            .collect();
        assert_eq!(names, ["mic", "chrome"]);
    }

    #[test]
    fn solo_wins_and_mute_still_silences() {
        let mut scene = Scene::empty("t");
        scene.strips.push(app_strip(1, "mic", true, false));
        scene.strips.push(app_strip(2, "mpv", false, false));
        scene.strips.push(app_strip(3, "chrome", true, true));
        let names: Vec<_> = scene
            .audible_strips()
            .iter()
            .map(|s| s.name.as_str())
            .collect();
        assert_eq!(names, ["mic"]);
    }

    #[test]
    fn a_disabled_solo_does_not_silence_other_strips() {
        let mut scene = Scene::empty("t");
        let mut disabled = app_strip(1, "mic", true, false);
        disabled.enabled = false;
        scene.strips.push(disabled);
        scene.strips.push(app_strip(2, "mpv", false, false));
        assert!(!scene.any_solo());
        let names: Vec<_> = scene
            .audible_strips()
            .iter()
            .map(|s| s.name.as_str())
            .collect();
        assert_eq!(names, ["mpv"]);
        assert!(
            Strip::new(
                1,
                "Strip",
                SourceKind::CaptureDevice {
                    node_name: String::new(),
                },
            )
            .enabled
        );
    }

    #[test]
    fn input_gain_clamps_to_spec_range() {
        let mut strip = Strip::new(
            1,
            "mic",
            SourceKind::CaptureDevice {
                node_name: "ExampleMic".into(),
            },
        );
        strip.set_input_gain_db(48.0);
        assert_eq!(strip.input_gain_db, INPUT_GAIN_MAX_DB);
        strip.set_input_gain_db(-48.0);
        assert_eq!(strip.input_gain_db, INPUT_GAIN_MIN_DB);
    }

    #[test]
    fn input_gain_nan_mutes_and_positive_inf_clamps() {
        let mut strip = Strip::new(
            1,
            "mic",
            SourceKind::CaptureDevice {
                node_name: "ExampleMic".into(),
            },
        );
        strip.set_input_gain_db(f32::NAN);
        assert!(strip.input_gain_db.is_infinite() && strip.input_gain_db.is_sign_negative());
        assert_eq!(db::db_to_linear(strip.input_gain_db), 0.0);
        strip.set_input_gain_db(f32::INFINITY);
        assert_eq!(strip.input_gain_db, INPUT_GAIN_MAX_DB);
        assert!(db::db_to_linear(strip.input_gain_db).is_finite());
        strip.set_input_gain_db(f32::NEG_INFINITY);
        assert_eq!(strip.input_gain_db, f32::NEG_INFINITY);
        assert_eq!(db::db_to_linear(strip.input_gain_db), 0.0);
    }

    fn scene_with_other() -> Scene {
        let mut scene = Scene::empty("t");
        scene.strips.push(Strip::new(
            1,
            "OST",
            SourceKind::Application(RouteKey::new("mpv", "mpv")),
        ));
        scene
            .strips
            .push(Strip::new(2, "Desktop", SourceKind::OtherDesktopAudio));
        scene.master.monitor_mix = true;
        scene
    }

    #[test]
    fn a_stream_with_its_own_strip_is_not_in_other() {
        let scene = scene_with_other();
        let streams = [
            PlaybackStream::app("mpv", "mpv"),
            PlaybackStream::app("firefox", "firefox"),
        ];
        let other = scene.other_desktop_streams(&streams, None, None);
        assert_eq!(other.len(), 1);
        assert_eq!(other[0].application_name, "firefox");
        assert!(!scene.is_in_other_desktop(&streams[0], None, None));
        assert!(route::feeds_mix_mic(&streams[0], None, None));
    }

    #[test]
    fn omamix_owned_nodes_never_feed_mix_mic() {
        let scene = scene_with_other();
        let mut headphone = PlaybackStream::app("firefox", "firefox");
        headphone.omamix_owned = true;
        let mut monitor = PlaybackStream::app("monitor-final-mix", "some-binary");
        monitor.omamix_owned = true;
        let mut named_like_us = PlaybackStream::app("omamix", "omamix");
        named_like_us.omamix_owned = false;
        let streams = [headphone, monitor, named_like_us];
        let other = scene.other_desktop_streams(&streams, None, None);
        assert_eq!(other.len(), 1);
        assert_eq!(other[0].application_name, "omamix");
        assert!(!route::feeds_mix_mic(&streams[0], None, None));
        assert!(!route::feeds_mix_mic(&streams[1], None, None));
        assert!(
            scene
                .owned_outputs()
                .iter()
                .any(|output| output.role == OwnedRole::MixMic)
        );
        assert_eq!(
            scene
                .owned_outputs()
                .iter()
                .filter(|output| output.role == OwnedRole::MixMic)
                .count(),
            1
        );
        for output in scene.owned_outputs() {
            let props = owned_output_properties(&output);
            assert!(
                props
                    .iter()
                    .any(|(key, value)| *key == OMAMIX_OWNED_KEY && *value == "true"),
                "{:?}",
                output.role
            );
            assert!(!owned_output_feeds_mix_mic(&output));
        }
        assert!(
            scene
                .owned_outputs()
                .iter()
                .any(|output| output.role == OwnedRole::MonitorFinalMix)
        );
        assert!(scene.owned_outputs().iter().all(|output| {
            owned_output_properties(output)
                .iter()
                .all(|(_, value)| !value.contains("headphone"))
        }));
    }

    #[test]
    fn our_client_is_not_routed_back_into_mix_mic() {
        let scene = scene_with_other();
        let own = route::OwnClient {
            client_id: 4,
            pid: 80,
        };
        let mut headphone = PlaybackStream::app("firefox", "firefox");
        headphone.client_id = Some(own.client_id);
        assert!(!route::feeds_mix_mic(&headphone, Some(&own), None));
        assert!(
            scene
                .other_desktop_streams(&[headphone], Some(&own), None)
                .is_empty()
        );
    }

    #[test]
    fn master_fader_sanitizes_non_finite_values() {
        let mut master = MasterBus::default();
        master.set_fader_db(f32::NAN);
        assert!(master.fader_db().is_infinite() && master.fader_db().is_sign_negative());
        assert_eq!(db::db_to_linear(master.fader_db()), 0.0);
        master.set_fader_db(f32::INFINITY);
        assert_eq!(master.fader_db(), fader::FADER_MAX_DB);
        assert!(db::db_to_linear(master.fader_db()).is_finite());
        master.set_fader_db(f32::NEG_INFINITY);
        assert_eq!(master.fader_db(), f32::NEG_INFINITY);
        assert_eq!(db::db_to_linear(master.fader_db()), 0.0);
    }

    #[test]
    fn a_startup_scene_gains_one_default_capture_strip() {
        let mut scene = Scene::empty("window");
        assert!(scene.ensure_default_capture_strip());
        assert!(!scene.ensure_default_capture_strip());
        assert_eq!(scene.strips.len(), 1);
        assert_eq!(scene.strips[0].id.0, 1);
        assert!(matches!(scene.strips[0].source, SourceKind::DefaultSource));

        let mut picked = Scene::empty("picked");
        picked.strips.push(Strip::new(
            7,
            "mic",
            SourceKind::CaptureDevice {
                node_name: "node-a".into(),
            },
        ));
        assert!(picked.ensure_default_capture_strip());
        assert_eq!(picked.strips.len(), 2);
        assert!(matches!(
            picked.strips[0].source,
            SourceKind::CaptureDevice { ref node_name } if node_name == "node-a"
        ));
        assert_eq!(picked.strips[1].id.0, 8);
        assert!(matches!(picked.strips[1].source, SourceKind::DefaultSource));
        assert!(!picked.ensure_default_capture_strip());
    }

    #[test]
    fn master_limiter_defaults_on_at_minus_one() {
        let master = MasterBus::default();
        assert!(master.limiter_enabled);
        assert_eq!(master.limiter_ceiling_dbtp, -1.0);
        assert!(master.monitor_sink.is_empty());
        assert!(!master.monitor_mix);
    }

    #[test]
    fn an_empty_monitor_sink_does_not_link_and_default_locks_once() {
        let mut lock = MonitorSinkLock::new();
        assert_eq!(lock.target("", Some("speakers")), MonitorLink::None);
        assert!(lock.locked_name().is_none());

        assert_eq!(lock.target("default", None), MonitorLink::None);
        assert_eq!(
            lock.target("default", Some("speakers")),
            MonitorLink::Node("speakers".into())
        );
        assert_eq!(lock.locked_name(), Some("speakers"));
        assert_eq!(
            lock.target("default", Some("other-speakers")),
            MonitorLink::Node("speakers".into())
        );

        assert_eq!(
            lock.target("desk", Some("other-speakers")),
            MonitorLink::Node("desk".into())
        );
        assert_eq!(
            lock.target("default", Some("other-speakers")),
            MonitorLink::Node("other-speakers".into())
        );
        assert_eq!(lock.target("", Some("speakers")), MonitorLink::None);
        assert!(lock.locked_name().is_none());

        assert_eq!(
            lock.target("default", Some("omamix.mix-mic")),
            MonitorLink::None
        );
        assert_eq!(
            lock.target("omamix.monitor", Some("speakers")),
            MonitorLink::None
        );
        assert_eq!(
            lock.target("omamix.headphone.4", Some("speakers")),
            MonitorLink::None
        );
        assert!(cue_node_is_ours(crate::desktop_route::DESKTOP_NODE_NAME));
        assert!(cue_node_is_ours(route::MIX_MINUS_NODE_NAME));
        assert_eq!(
            lock.target(crate::desktop_route::DESKTOP_NODE_NAME, Some("speakers")),
            MonitorLink::None
        );
        assert_eq!(headphone_node_name(4), "omamix.headphone.4");

        let listen = MasterBus {
            monitor_mix: true,
            ..MasterBus::default()
        };
        assert!(monitor_sink_is_empty(&listen.monitor_sink));
        assert_eq!(
            MonitorSinkLock::new().target(&listen.monitor_sink, Some("speakers")),
            MonitorLink::None
        );
        let mut master = MasterBus::default();
        assign_monitor_sink_on_enable(&mut master);
        assert_eq!(master.monitor_sink, MONITOR_SINK_DEFAULT);
        master.monitor_sink = "desk".into();
        assign_monitor_sink_on_enable(&mut master);
        assert_eq!(master.monitor_sink, "desk");
    }

    #[test]
    fn route_flag_lists_the_desktop_sink() {
        let mut scene = Scene::empty("t");
        assert!(
            !scene
                .owned_outputs()
                .iter()
                .any(|output| output.role == OwnedRole::DesktopSink)
        );
        let mut strip = app_strip(1, "browser", false, false);
        strip.route_to_omamix = true;
        scene.strips.push(strip);
        let output = scene
            .owned_outputs()
            .into_iter()
            .find(|output| output.role == OwnedRole::DesktopSink)
            .expect("desktop");
        let props = owned_output_properties(&output);
        assert!(props.iter().any(|(key, value)| {
            *key == "node.name" && *value == crate::desktop_route::DESKTOP_NODE_NAME
        }));
        assert!(
            props
                .iter()
                .any(|(key, value)| { *key == "media.class" && *value == "Audio/Sink/Virtual" })
        );
    }

    #[test]
    fn mix_minus_is_listed_only_while_publish_is_on() {
        let mut scene = Scene::empty("t");
        assert!(
            !scene
                .owned_outputs()
                .iter()
                .any(|output| output.role == OwnedRole::MixMinus)
        );
        scene.master.publish_mix_minus = true;
        let output = scene
            .owned_outputs()
            .into_iter()
            .find(|output| output.role == OwnedRole::MixMinus)
            .expect("mix minus");
        let props = owned_output_properties(&output);
        assert!(
            props.iter().any(|(key, value)| {
                *key == "node.name" && *value == route::MIX_MINUS_NODE_NAME
            })
        );
        assert!(
            props
                .iter()
                .any(|(key, value)| *key == "media.class" && *value == "Audio/Source/Virtual")
        );
    }

    #[test]
    fn mic_strip_prefers_one_default_then_one_capture() {
        let mut strips = vec![
            Strip::new(
                2,
                "left",
                SourceKind::CaptureDevice {
                    node_name: "node-a".into(),
                },
            ),
            Strip::new(4, "voice", SourceKind::DefaultSource),
            Strip::new(
                6,
                "right",
                SourceKind::CaptureDevice {
                    node_name: "node-b".into(),
                },
            ),
        ];
        assert_eq!(resolve_mic_strip(&strips, None), Ok(1));
        assert_eq!(strip_role_label(&strips[1].source), "DefaultSource");
        assert_eq!(resolve_mic_strip(&strips, Some("6")), Ok(2));
        assert_eq!(resolve_mic_strip(&strips, Some("left")), Ok(0));
        strips.remove(1);
        assert_eq!(
            resolve_mic_strip(&strips, None),
            Err(MicResolveError::Ambiguous)
        );
        strips.pop();
        assert_eq!(resolve_mic_strip(&strips, None), Ok(0));
        assert_eq!(strip_role_label(&strips[0].source), "CaptureDevice");
        strips.clear();
        assert_eq!(resolve_mic_strip(&strips, None), Err(MicResolveError::None));
        assert_eq!(
            resolve_mic_strip(&strips, Some("voice")),
            Err(MicResolveError::Missing)
        );
    }
}
