use crate::device_role::{self, RoleInput, SinkInput};
use crate::eq::HPF_DEFAULT_HZ;
use crate::graph::{Scene, Strip};
use crate::route::SourceKind;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MicChoice {
    Default,
    Device(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SetupState {
    pub mic: MicChoice,
    pub sink: Option<String>,
    pub sink_chosen: bool,
    pub listen: bool,
    pub other_desktop: bool,
    pub highpass: bool,
}

impl SetupState {
    pub fn new() -> Self {
        Self {
            mic: MicChoice::Default,
            sink: None,
            sink_chosen: false,
            listen: false,
            other_desktop: false,
            highpass: false,
        }
    }
}

impl Default for SetupState {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SetupDevice {
    pub node_name: String,
    pub description: String,
    pub form_factor: String,
    pub device_id: String,
    pub bus: String,
    pub bluez_profile: String,
}

impl SetupDevice {
    pub fn new(
        node_name: impl Into<String>,
        description: impl Into<String>,
        form_factor: impl Into<String>,
        device_id: impl Into<String>,
        bus: impl Into<String>,
        bluez_profile: impl Into<String>,
    ) -> Self {
        Self {
            node_name: node_name.into(),
            description: description.into(),
            form_factor: form_factor.into(),
            device_id: device_id.into(),
            bus: bus.into(),
            bluez_profile: bluez_profile.into(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SetupNotice {
    pub combo: bool,
    pub speaker: bool,
    pub hfp: bool,
}

pub fn first_run_open(attached: bool, scene_file_exists: bool, setup_done: bool) -> bool {
    !attached && !scene_file_exists && !setup_done
}

pub fn entry_label(role: &str, description: &str, node_name: &str) -> String {
    if description.is_empty() {
        format!("{role} ({node_name})")
    } else {
        format!("{role}: {description} ({node_name})")
    }
}

pub fn device_role_label(device: &SetupDevice, capture: bool, shares_device: bool) -> &'static str {
    let flags = device_role::classify(RoleInput {
        form_factor: &device.form_factor,
        bus: &device.bus,
        bluez_profile: &device.bluez_profile,
        shares_device,
    });
    device_role::role_label(flags, &device.form_factor, &device.bus, capture)
}

pub fn refresh_setup(
    state: &mut SetupState,
    captures: &[SetupDevice],
    sinks: &[SetupDevice],
    default_source: Option<&str>,
) {
    if let MicChoice::Device(name) = &state.mic
        && !captures.iter().any(|device| device.node_name == *name)
    {
        state.mic = MicChoice::Default;
    }
    if let Some(name) = state.sink.clone()
        && name != "default"
        && !sinks.iter().any(|device| device.node_name == name)
    {
        state.sink = None;
        state.sink_chosen = false;
        state.listen = false;
    }
    if state.sink_chosen {
        return;
    }
    let ids = selected_ids(state, captures, default_source);
    let inputs: Vec<SinkInput<'_>> = sinks
        .iter()
        .map(|device| SinkInput {
            form_factor: &device.form_factor,
            device_id: &device.device_id,
            bus: &device.bus,
            bluez_profile: &device.bluez_profile,
        })
        .collect();
    let next =
        device_role::suggest_listen_sink(&inputs, &ids).map(|index| sinks[index].node_name.clone());
    if state.sink != next {
        state.sink = next;
        if state.sink.is_none() {
            state.listen = false;
        }
    }
}

pub fn setup_notice(
    state: &SetupState,
    captures: &[SetupDevice],
    sinks: &[SetupDevice],
    default_source: Option<&str>,
) -> SetupNotice {
    let capture = selected_capture(state, captures, default_source);
    let mut notice = SetupNotice {
        combo: false,
        speaker: false,
        hfp: capture.is_some_and(|device| {
            device_role::classify(RoleInput {
                form_factor: &device.form_factor,
                bus: &device.bus,
                bluez_profile: &device.bluez_profile,
                shares_device: false,
            })
            .bluetooth_hfp
        }),
    };
    let Some(name) = state.sink.as_deref() else {
        return notice;
    };
    if name == "default" {
        return notice;
    }
    let Some(sink) = sinks.iter().find(|device| device.node_name == name) else {
        return notice;
    };
    let shares = capture.is_some_and(|device| {
        device_role::shares_device_id(&sink.device_id, [device.device_id.as_str()])
    });
    let flags = device_role::classify(RoleInput {
        form_factor: &sink.form_factor,
        bus: &sink.bus,
        bluez_profile: &sink.bluez_profile,
        shares_device: shares,
    });
    notice.combo = flags.combo;
    notice.speaker = flags.speaker_like;
    notice.hfp = notice.hfp || flags.bluetooth_hfp;
    notice
}

pub fn scene_from_confirm(state: &SetupState) -> Scene {
    let mut scene = Scene::empty("window");
    match &state.mic {
        MicChoice::Default => {
            scene
                .strips
                .push(Strip::new(1, "default", SourceKind::DefaultSource));
        }
        MicChoice::Device(name) => {
            scene.strips.push(Strip::new(
                1,
                name.clone(),
                SourceKind::CaptureDevice {
                    node_name: name.clone(),
                },
            ));
        }
    }
    if state.highpass
        && let Some(strip) = scene.strips.first_mut()
    {
        strip.eq_enabled = true;
        strip.eq.set_hpf_enabled(true);
        strip.eq.set_hpf_hz(HPF_DEFAULT_HZ);
    }
    if state.other_desktop {
        let id = scene
            .strips
            .iter()
            .map(|strip| strip.id.0)
            .max()
            .unwrap_or(0)
            .saturating_add(1);
        scene
            .strips
            .push(Strip::new(id, "other", SourceKind::OtherDesktopAudio));
    }
    if state.listen
        && let Some(sink) = state.sink.as_deref().filter(|sink| !sink.is_empty())
    {
        scene.master.monitor_mix = true;
        scene.master.monitor_sink = sink.to_string();
    }
    scene
}

pub fn scene_after_skip(scene: &mut Scene) {
    scene.ensure_default_capture_strip();
}

fn selected_capture<'a>(
    state: &SetupState,
    captures: &'a [SetupDevice],
    default_source: Option<&str>,
) -> Option<&'a SetupDevice> {
    let name = match &state.mic {
        MicChoice::Default => default_source?,
        MicChoice::Device(name) => name.as_str(),
    };
    captures.iter().find(|device| device.node_name == name)
}

fn selected_ids<'a>(
    state: &SetupState,
    captures: &'a [SetupDevice],
    default_source: Option<&str>,
) -> Vec<&'a str> {
    selected_capture(state, captures, default_source)
        .map(|device| device.device_id.as_str())
        .filter(|id| !id.is_empty())
        .into_iter()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::eq::HPF_DEFAULT_HZ;
    use crate::scene_file::{load_scene_file, save_scene_file, scene_to_toml};
    use crate::test_temp_dir;

    fn dev(
        name: &str,
        description: &str,
        form: &str,
        id: &str,
        bus: &str,
        profile: &str,
    ) -> SetupDevice {
        SetupDevice::new(name, description, form, id, bus, profile)
    }

    #[test]
    fn first_run_opens_only_when_the_scene_file_is_absent() {
        assert!(first_run_open(false, false, false));
        assert!(!first_run_open(false, true, false));
        assert!(!first_run_open(false, true, true));
        assert!(!first_run_open(true, false, false));
        assert!(!first_run_open(false, false, true));
    }

    #[test]
    fn refresh_suggests_one_combo_and_drops_it_when_the_sink_leaves() {
        let captures = vec![
            dev(
                "combo-source",
                "Headset microphone",
                "",
                "shared-1",
                "usb",
                "",
            ),
            dev(
                "usb-mic",
                "Analog microphone",
                "microphone",
                "in-1",
                "usb",
                "",
            ),
        ];
        let combo = vec![
            dev("combo-sink", "Headset output", "", "shared-1", "usb", ""),
            dev("speaker-sink", "Room output", "speaker", "out-1", "", ""),
        ];
        let mut state = SetupState::new();
        refresh_setup(&mut state, &captures, &combo, Some("combo-source"));
        assert_eq!(state.sink.as_deref(), Some("combo-sink"));
        assert!(!state.listen);
        assert!(!state.sink_chosen);
        let notice = setup_notice(&state, &captures, &combo, Some("combo-source"));
        assert!(notice.combo);
        assert!(!notice.speaker);
        assert!(!notice.hfp);
        let speakers = vec![dev(
            "speaker-sink",
            "Room output",
            "speaker",
            "out-1",
            "",
            "",
        )];
        refresh_setup(&mut state, &captures, &speakers, Some("combo-source"));
        assert!(state.sink.is_none());
        let gone = setup_notice(&state, &captures, &speakers, Some("combo-source"));
        assert!(!gone.combo);
        assert!(!gone.speaker);
        assert!(!gone.hfp);
        let added = vec![
            dev("speaker-sink", "Room output", "speaker", "out-1", "", ""),
            dev(
                "phone-sink",
                "Headphone output",
                "headphone",
                "out-9",
                "usb",
                "",
            ),
        ];
        refresh_setup(&mut state, &captures, &added, Some("combo-source"));
        assert_eq!(state.sink.as_deref(), Some("phone-sink"));
        let mut tied = added.clone();
        tied.push(dev(
            "bt-hfp-sink",
            "Headset output",
            "headset",
            "bt-h",
            "bluetooth",
            "hfp-hf",
        ));
        refresh_setup(&mut state, &captures, &tied, Some("combo-source"));
        assert!(state.sink.is_none());
    }

    #[test]
    fn a_chosen_speaker_warns_and_an_unknown_sink_stays_quiet() {
        let captures = vec![dev(
            "usb-mic",
            "Analog microphone",
            "microphone",
            "in-1",
            "usb",
            "",
        )];
        let sinks = vec![
            dev("speaker-sink", "Room output", "speaker", "out-1", "", ""),
            dev(
                "internal-sink",
                "Built-in output",
                "internal",
                "out-2",
                "pci",
                "",
            ),
            dev("plain-sink", "Output", "", "", "", ""),
            dev(
                "bt-hfp-sink",
                "Headset output",
                "headset",
                "bt-h",
                "bluetooth",
                "headset-head-unit",
            ),
            dev(
                "bt-a2dp-sink",
                "Headphone output",
                "headphone",
                "bt-a",
                "bluetooth",
                "a2dp-sink",
            ),
        ];
        let mut state = SetupState::new();
        state.mic = MicChoice::Device("usb-mic".to_string());
        state.sink = Some("speaker-sink".to_string());
        state.sink_chosen = true;
        let speaker = setup_notice(&state, &captures, &sinks, None);
        assert!(speaker.speaker);
        assert!(!speaker.combo);
        assert!(!speaker.hfp);
        state.sink = Some("internal-sink".to_string());
        assert!(setup_notice(&state, &captures, &sinks, None).speaker);
        state.sink = Some("plain-sink".to_string());
        let unknown = setup_notice(&state, &captures, &sinks, None);
        assert!(!unknown.speaker);
        assert!(!unknown.combo);
        assert!(!unknown.hfp);
        state.sink = Some("bt-hfp-sink".to_string());
        let hfp = setup_notice(&state, &captures, &sinks, None);
        assert!(hfp.hfp);
        assert!(!hfp.speaker);
        state.sink = Some("bt-a2dp-sink".to_string());
        let a2dp = setup_notice(&state, &captures, &sinks, None);
        assert!(!a2dp.hfp);
        assert!(!a2dp.speaker);
        state.sink = Some("default".to_string());
        let token = setup_notice(&state, &captures, &sinks, None);
        assert!(!token.combo);
        assert!(!token.speaker);
        assert!(!token.hfp);
    }

    #[test]
    fn confirm_writes_the_chosen_capture_listen_sink_hpf_and_other_desktop() {
        let dir = test_temp_dir("setup-confirm");
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("scene.toml");
        let mut state = SetupState::new();
        state.mic = MicChoice::Device("usb-mic".to_string());
        state.sink = Some("combo-sink".to_string());
        state.listen = true;
        state.other_desktop = true;
        state.highpass = true;
        let scene = scene_from_confirm(&state);
        save_scene_file(&path, &scene).unwrap();
        let loaded = load_scene_file(&path).unwrap();
        assert_eq!(loaded.strips.len(), 2);
        assert!(matches!(
            &loaded.strips[0].source,
            SourceKind::CaptureDevice { node_name } if node_name == "usb-mic"
        ));
        assert!(
            !loaded
                .strips
                .iter()
                .any(|strip| matches!(strip.source, SourceKind::DefaultSource))
        );
        assert!(loaded.strips[0].eq_enabled);
        assert!(loaded.strips[0].eq.hpf_enabled());
        assert_eq!(loaded.strips[0].eq.hpf_hz(), HPF_DEFAULT_HZ);
        assert_eq!(loaded.strips[0].fader_db, 0.0);
        assert!(matches!(
            loaded.strips[1].source,
            SourceKind::OtherDesktopAudio
        ));
        assert!(!loaded.strips[1].eq_enabled);
        assert_eq!(loaded.strips[1].fader_db, 0.0);
        assert!(loaded.master.monitor_mix);
        assert_eq!(loaded.master.monitor_sink, "combo-sink");
        assert_eq!(loaded.master.fader_db(), 0.0);
        let text = scene_to_toml(&loaded).unwrap();
        assert!(text.contains("setup_done = true"));
        assert!(text.contains("role = \"device:usb-mic\""));
        assert!(text.contains("role = \"other\""));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn confirm_with_the_boxes_off_keeps_listen_off_and_the_default_sink_token_locks() {
        let mut plain = SetupState::new();
        plain.mic = MicChoice::Default;
        let scene = scene_from_confirm(&plain);
        assert_eq!(scene.strips.len(), 1);
        assert!(matches!(scene.strips[0].source, SourceKind::DefaultSource));
        assert!(!scene.master.monitor_mix);
        assert!(scene.master.monitor_sink.is_empty());
        assert!(!scene.strips[0].eq_enabled);
        assert!(!scene.strips[0].eq.hpf_enabled());
        assert_eq!(scene.strips[0].fader_db, 0.0);
        let mut locked = SetupState::new();
        locked.sink = Some("default".to_string());
        locked.listen = true;
        let scene = scene_from_confirm(&locked);
        assert!(scene.master.monitor_mix);
        assert_eq!(scene.master.monitor_sink, "default");
    }

    #[test]
    fn skip_leaves_listen_off_and_does_not_write_a_scene_file() {
        let dir = test_temp_dir("setup-skip");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("scene.toml");
        let mut scene = Scene::empty("window");
        scene_after_skip(&mut scene);
        assert_eq!(scene.strips.len(), 1);
        assert!(matches!(scene.strips[0].source, SourceKind::DefaultSource));
        assert!(!scene.master.monitor_mix);
        assert!(scene.master.monitor_sink.is_empty());
        assert_eq!(scene.strips[0].fader_db, 0.0);
        assert!(!path.exists());
        scene_after_skip(&mut scene);
        assert_eq!(scene.strips.len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
