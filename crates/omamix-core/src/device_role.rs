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
}
