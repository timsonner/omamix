use crate::graph::Strip;
use crate::route::{ListedKind, ListedNode, SourceKind};

pub fn form_factor_is_loudspeaker(form_factor: &str) -> bool {
    let value = form_factor.trim();
    value.eq_ignore_ascii_case("speaker") || value.eq_ignore_ascii_case("internal")
}

pub fn bluez_profile_is_hfp_hsp(profile: &str) -> bool {
    let value = profile.trim().to_ascii_lowercase();
    if value.is_empty() {
        return false;
    }
    value.contains("hfp")
        || value.contains("hsp")
        || value.contains("headset")
        || value.contains("handsfree")
        || value.contains("hands-free")
        || value.contains("hands_free")
}

pub fn bluetooth_handsfree(bus: &str, profile: &str) -> bool {
    bus.trim().eq_ignore_ascii_case("bluetooth") && bluez_profile_is_hfp_hsp(profile)
}

pub fn shares_device_id<'a>(device_id: &str, others: impl IntoIterator<Item = &'a str>) -> bool {
    if device_id.is_empty() {
        return false;
    }
    others
        .into_iter()
        .any(|other| !other.is_empty() && other == device_id)
}

pub fn is_capture_strip(strip: &Strip) -> bool {
    matches!(
        strip.source,
        SourceKind::CaptureDevice { .. } | SourceKind::DefaultSource
    )
}

pub fn resolved_capture_node<'a>(
    strip: &Strip,
    catalog: &'a [ListedNode],
    default_source: Option<&str>,
) -> Option<&'a ListedNode> {
    let name = match &strip.source {
        SourceKind::CaptureDevice { node_name } => node_name.as_str(),
        SourceKind::DefaultSource => default_source?,
        _ => return None,
    };
    if name.is_empty() {
        return None;
    }
    catalog
        .iter()
        .find(|node| node.kind == ListedKind::Device && node.node_name == name)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RoleInput<'a> {
    pub form_factor: &'a str,
    pub bus: &'a str,
    pub bluez_profile: &'a str,
    pub shares_device: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RoleFlags {
    pub combo: bool,
    pub speaker_like: bool,
    pub headphone_like: bool,
    pub bluetooth_hfp: bool,
    pub bluetooth_a2dp: bool,
    pub unknown: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeviceRole {
    Combo,
    Speaker,
    Headphone,
    BluetoothHfp,
    BluetoothA2dp,
    Microphone,
    Playback,
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SinkInput<'a> {
    pub form_factor: &'a str,
    pub device_id: &'a str,
    pub bus: &'a str,
    pub bluez_profile: &'a str,
}

pub fn classify(input: RoleInput<'_>) -> RoleFlags {
    let form = input.form_factor.trim();
    let bus = input.bus.trim();
    let profile = input.bluez_profile.trim();
    let combo = input.shares_device;
    let headphone_form =
        form.eq_ignore_ascii_case("headset") || form.eq_ignore_ascii_case("headphone");
    let speaker_like = form_factor_is_loudspeaker(form) && !combo;
    let headphone_like = headphone_form || combo;
    let bluetooth_hfp = bluetooth_handsfree(bus, profile);
    let bluetooth_a2dp = bus.eq_ignore_ascii_case("bluetooth")
        && !bluetooth_hfp
        && profile.to_ascii_lowercase().contains("a2dp");
    let unknown = !combo && form.is_empty() && bus.is_empty() && profile.is_empty();
    RoleFlags {
        combo,
        speaker_like,
        headphone_like,
        bluetooth_hfp,
        bluetooth_a2dp,
        unknown,
    }
}

pub fn primary_role(flags: RoleFlags, form_factor: &str) -> DeviceRole {
    if flags.bluetooth_hfp {
        return DeviceRole::BluetoothHfp;
    }
    if flags.combo {
        return DeviceRole::Combo;
    }
    if flags.bluetooth_a2dp {
        return DeviceRole::BluetoothA2dp;
    }
    if flags.speaker_like {
        return DeviceRole::Speaker;
    }
    if flags.headphone_like {
        return DeviceRole::Headphone;
    }
    if form_factor.trim().eq_ignore_ascii_case("microphone") {
        return DeviceRole::Microphone;
    }
    if flags.unknown {
        return DeviceRole::Unknown;
    }
    DeviceRole::Playback
}

pub fn role_label(flags: RoleFlags, form_factor: &str, bus: &str, capture: bool) -> &'static str {
    match primary_role(flags, form_factor) {
        DeviceRole::BluetoothHfp => {
            "Bluetooth headphones, call quality may drop when the mic is on"
        }
        DeviceRole::Combo if bus.trim().eq_ignore_ascii_case("usb") => {
            "USB headset, mic and headphones"
        }
        DeviceRole::Combo => "Headset, mic and headphones",
        DeviceRole::BluetoothA2dp => "Bluetooth headphones",
        DeviceRole::Speaker if form_factor.trim().eq_ignore_ascii_case("internal") => {
            "Laptop speakers, feedback risk"
        }
        DeviceRole::Speaker => "Speakers, feedback risk",
        DeviceRole::Headphone => "Headphones",
        DeviceRole::Microphone if bus.trim().eq_ignore_ascii_case("usb") => "USB microphone",
        DeviceRole::Microphone => "Microphone",
        DeviceRole::Unknown if capture => "Capture device",
        DeviceRole::Playback if capture => "Capture device",
        DeviceRole::Unknown | DeviceRole::Playback => "Playback device",
    }
}

pub fn suggest_listen_sink(sinks: &[SinkInput<'_>], capture_ids: &[&str]) -> Option<usize> {
    let mut hit = None;
    for (index, sink) in sinks.iter().enumerate() {
        let shares = shares_device_id(sink.device_id, capture_ids.iter().copied());
        let flags = classify(RoleInput {
            form_factor: sink.form_factor,
            bus: sink.bus,
            bluez_profile: sink.bluez_profile,
            shares_device: shares,
        });
        if flags.headphone_like {
            if hit.is_some() {
                return None;
            }
            hit = Some(index);
        }
    }
    hit
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handsfree_profiles_are_hfp_or_hsp_and_a2dp_is_not() {
        assert!(bluez_profile_is_hfp_hsp("headset-head-unit"));
        assert!(bluez_profile_is_hfp_hsp("headset-audio-gateway"));
        assert!(bluez_profile_is_hfp_hsp("hfp-hf"));
        assert!(bluez_profile_is_hfp_hsp("hsp-hs"));
        assert!(bluez_profile_is_hfp_hsp("handsfree-head-unit"));
        assert!(bluez_profile_is_hfp_hsp("hands-free"));
        assert!(!bluez_profile_is_hfp_hsp("a2dp-sink"));
        assert!(!bluez_profile_is_hfp_hsp("a2dp-source"));
        assert!(!bluez_profile_is_hfp_hsp(""));
        assert!(!bluez_profile_is_hfp_hsp("off"));
        assert!(bluetooth_handsfree("bluetooth", "hfp-hf"));
        assert!(bluetooth_handsfree("Bluetooth", "HSP-HS"));
        assert!(!bluetooth_handsfree("bluetooth", "a2dp-sink"));
        assert!(!bluetooth_handsfree("bluetooth", ""));
        assert!(!bluetooth_handsfree("", "hfp-hf"));
        assert!(!bluetooth_handsfree("usb", "headset-head-unit"));
    }

    #[test]
    fn loudspeaker_form_factors_are_speaker_and_internal() {
        assert!(form_factor_is_loudspeaker("speaker"));
        assert!(form_factor_is_loudspeaker("internal"));
        assert!(form_factor_is_loudspeaker("Speaker"));
        assert!(!form_factor_is_loudspeaker("headset"));
        assert!(!form_factor_is_loudspeaker("headphone"));
        assert!(!form_factor_is_loudspeaker("microphone"));
        assert!(!form_factor_is_loudspeaker(""));
    }

    fn props<'a>(
        form_factor: &'a str,
        bus: &'a str,
        bluez_profile: &'a str,
        shares_device: bool,
    ) -> RoleInput<'a> {
        RoleInput {
            form_factor,
            bus,
            bluez_profile,
            shares_device,
        }
    }

    fn sink<'a>(
        _node_name: &'a str,
        form_factor: &'a str,
        device_id: &'a str,
        bus: &'a str,
        bluez_profile: &'a str,
    ) -> SinkInput<'a> {
        SinkInput {
            form_factor,
            device_id,
            bus,
            bluez_profile,
        }
    }

    #[test]
    fn shared_device_id_is_combo_and_headphone_like_not_speaker_like() {
        let flags = classify(props("", "usb", "", true));
        assert!(flags.combo);
        assert!(flags.headphone_like);
        assert!(!flags.speaker_like);
        assert!(!flags.bluetooth_hfp);
        assert!(!flags.bluetooth_a2dp);
        assert!(!flags.unknown);
        assert_eq!(primary_role(flags, ""), DeviceRole::Combo);
        assert_eq!(
            role_label(flags, "", "usb", false),
            "USB headset, mic and headphones"
        );
        let separate = classify(props("headset", "usb", "", false));
        assert!(!separate.combo);
        assert!(separate.headphone_like);
    }

    #[test]
    fn speaker_and_internal_are_speaker_like_even_when_a_mic_exists() {
        let speaker = classify(props("speaker", "", "", false));
        assert!(speaker.speaker_like);
        assert!(!speaker.combo);
        assert!(!speaker.headphone_like);
        assert!(!speaker.unknown);
        assert_eq!(
            role_label(speaker, "speaker", "", false),
            "Speakers, feedback risk"
        );
        let internal = classify(props("internal", "pci", "", false));
        assert!(internal.speaker_like);
        assert!(!internal.combo);
        assert!(!internal.headphone_like);
        assert_eq!(
            role_label(internal, "internal", "pci", false),
            "Laptop speakers, feedback risk"
        );
        let named = [
            sink("speaker-sink", "speaker", "out-1", "", ""),
            sink("internal-sink", "internal", "out-2", "", ""),
        ];
        assert_eq!(suggest_listen_sink(&named, &["in-1"]), None);
    }

    #[test]
    fn hfp_and_hsp_on_bluetooth_are_not_a2dp() {
        let hfp = classify(props("headset", "bluetooth", "headset-head-unit", false));
        assert!(hfp.bluetooth_hfp);
        assert!(!hfp.bluetooth_a2dp);
        assert!(hfp.headphone_like);
        assert_eq!(
            role_label(hfp, "headset", "bluetooth", false),
            "Bluetooth headphones, call quality may drop when the mic is on"
        );
        let hsp = classify(props("", "bluetooth", "hsp-hs", false));
        assert!(hsp.bluetooth_hfp);
        assert!(!hsp.bluetooth_a2dp);
        assert!(!hsp.headphone_like);
        let a2dp = classify(props("headphone", "bluetooth", "a2dp-sink", false));
        assert!(a2dp.bluetooth_a2dp);
        assert!(!a2dp.bluetooth_hfp);
        assert!(a2dp.headphone_like);
        assert_eq!(
            role_label(a2dp, "headphone", "bluetooth", false),
            "Bluetooth headphones"
        );
        let a2dp_upper = classify(props("", "Bluetooth", "A2DP-SINK", false));
        assert!(a2dp_upper.bluetooth_a2dp);
        assert!(!a2dp_upper.bluetooth_hfp);
    }

    #[test]
    fn empty_properties_are_unknown_with_no_warning_flags() {
        let flags = classify(props("", "", "", false));
        assert!(flags.unknown);
        assert!(!flags.combo);
        assert!(!flags.speaker_like);
        assert!(!flags.headphone_like);
        assert!(!flags.bluetooth_hfp);
        assert!(!flags.bluetooth_a2dp);
        assert_eq!(primary_role(flags, ""), DeviceRole::Unknown);
        assert_eq!(role_label(flags, "", "", false), "Playback device");
        assert_eq!(role_label(flags, "", "", true), "Capture device");
        assert_eq!(
            suggest_listen_sink(&[sink("plain", "", "", "", "")], &[]),
            None
        );
    }

    #[test]
    fn usb_microphone_label_uses_form_factor_and_bus() {
        let flags = classify(props("microphone", "usb", "", false));
        assert!(!flags.unknown);
        assert!(!flags.combo);
        assert!(!flags.speaker_like);
        assert!(!flags.headphone_like);
        assert!(!flags.bluetooth_hfp);
        assert_eq!(primary_role(flags, "microphone"), DeviceRole::Microphone);
        assert_eq!(
            role_label(flags, "microphone", "usb", true),
            "USB microphone"
        );
    }

    #[test]
    fn suggest_listen_prefers_one_headphone_or_combo_and_ties_stay_open() {
        let combo = [sink("combo-sink", "", "shared-1", "usb", "")];
        assert_eq!(suggest_listen_sink(&combo, &["shared-1"]), Some(0));
        let headphone = [sink("phone-sink", "headphone", "out-9", "usb", "")];
        assert_eq!(suggest_listen_sink(&headphone, &[]), Some(0));
        let speaker = [sink("speaker-sink", "speaker", "out-1", "", "")];
        assert_eq!(suggest_listen_sink(&speaker, &["in-1"]), None);
        let tied = [
            sink("combo-sink", "", "shared-1", "usb", ""),
            sink("phone-sink", "headphone", "out-9", "usb", ""),
        ];
        assert_eq!(suggest_listen_sink(&tied, &["shared-1"]), None);
        let mixed = [
            sink("speaker-sink", "speaker", "out-1", "", ""),
            sink(
                "bt-a2dp-sink",
                "headphone",
                "bt-a",
                "bluetooth",
                "a2dp-sink",
            ),
        ];
        assert_eq!(suggest_listen_sink(&mixed, &["in-1"]), Some(1));
        let named = [
            sink("combo-source", "microphone", "shared-1", "usb", ""),
            sink("combo-sink", "", "shared-1", "usb", ""),
            sink("speaker-sink", "speaker", "out-1", "", ""),
            sink("internal-sink", "internal", "out-2", "pci", ""),
            sink(
                "bt-a2dp-sink",
                "headphone",
                "bt-a",
                "bluetooth",
                "a2dp-sink",
            ),
            sink("bt-hfp-sink", "headset", "bt-h", "bluetooth", "hfp-hf"),
            sink("usb-mic", "microphone", "in-1", "usb", ""),
        ];
        assert_eq!(suggest_listen_sink(&named, &["shared-1"]), None);
    }
}
