//! Metadata writes, and what a default-device observation means.
//!
//! Every metadata write goes through [`allow_metadata_write`]. The allow list
//! is empty, so every key is refused, including `default` and `default.*`.
//! Observing a default is separate: [`observe_default_source`] and
//! [`observe_default_sink`] only classify a name that was read.

use crate::route::MIX_MIC_NODE_NAME;

/// Why a metadata write was refused.
#[derive(Debug, PartialEq, Eq)]
pub struct RefusedDefaultKey {
    pub key: String,
}

/// Keys a metadata write may set. Empty: this process does not write metadata.
const ALLOWED_METADATA_KEYS: &[&str] = &[];

/// `default` and `default.*` are session default-device keys.
pub fn is_default_metadata_key(key: &str) -> bool {
    let key = key.trim();
    key.eq_ignore_ascii_case("default") || key_has_default_prefix(key)
}

fn key_has_default_prefix(key: &str) -> bool {
    let prefix = format!("{}.", "default");
    key.len() >= prefix.len() && key[..prefix.len()].eq_ignore_ascii_case(&prefix)
}

/// The only gate for a metadata write. Matching is trimmed and case-insensitive.
pub fn allow_metadata_write(key: &str) -> Result<(), RefusedDefaultKey> {
    if metadata_key_allowed(key, ALLOWED_METADATA_KEYS) {
        Ok(())
    } else {
        Err(RefusedDefaultKey {
            key: key.to_string(),
        })
    }
}

fn metadata_key_allowed(key: &str, allowed: &[&str]) -> bool {
    let key = key.trim();
    allowed.iter().any(|item| key.eq_ignore_ascii_case(item))
}

pub fn allow_stream_target_write(
    subject: u32,
    key: &str,
    value: Option<&str>,
    prior: Option<&str>,
) -> Result<(), RefusedDefaultKey> {
    let legal = subject != 0
        && key == crate::desktop_route::TARGET_OBJECT_KEY
        && (value.is_none()
            || value == Some(crate::desktop_route::DESKTOP_NODE_NAME)
            || prior.is_some_and(|prior| value == Some(prior)));
    if legal {
        Ok(())
    } else {
        Err(RefusedDefaultKey {
            key: key.to_string(),
        })
    }
}

pub const AUDIO_SOURCE_KEY: &str = "default.audio.source";

pub const CONFIGURED_AUDIO_SOURCE_KEY: &str = "default.configured.audio.source";

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DefaultSourceSnapshot {
    pub audio_source: Option<String>,
    pub configured_audio_source: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DefaultSourceError {
    Missing,
}

pub fn resolve_default_source(
    snapshot: &DefaultSourceSnapshot,
) -> Result<String, DefaultSourceError> {
    if let Some(name) = snapshot
        .audio_source
        .as_deref()
        .and_then(metadata_node_name)
    {
        return Ok(name);
    }
    if let Some(name) = snapshot
        .configured_audio_source
        .as_deref()
        .and_then(metadata_node_name)
    {
        return Ok(name);
    }
    Err(DefaultSourceError::Missing)
}

/// Node name inside a PipeWire metadata value.
///
/// WirePlumber stores `{"name":"alsa_input..."}`. A bare name is accepted too.
/// This parses a value that was read. It does not write.
pub fn metadata_node_name(value: &str) -> Option<String> {
    let value = value.trim();
    if value.is_empty() {
        return None;
    }
    if !value.starts_with('{') {
        return Some(value.to_string());
    }
    let marker = format!("\"{}\"", "name");
    let at = value.find(&marker)?;
    let rest = value[at + marker.len()..].trim_start();
    let rest = rest.strip_prefix(':')?.trim_start();
    let rest = rest.strip_prefix('"')?;
    let end = rest.find('"')?;
    let name = &rest[..end];
    if name.is_empty() {
        None
    } else {
        Some(name.to_string())
    }
}

/// What to do after reading a default device name.
#[derive(Debug, PartialEq, Eq)]
pub enum DefaultDeviceObservation {
    Steady,
    Changed { now: String },
    MixMicIsDefault,
}

pub fn observe_default_source(
    previous: Option<&str>,
    now: Option<&str>,
) -> DefaultDeviceObservation {
    observe_name(previous, now, true)
}

/// Classify the default sink. Mix Mic is a source, so a sink name is only
/// [`DefaultDeviceObservation::Steady`] or [`DefaultDeviceObservation::Changed`].
pub fn observe_default_sink(previous: Option<&str>, now: Option<&str>) -> DefaultDeviceObservation {
    observe_name(previous, now, false)
}

fn observe_name(
    previous: Option<&str>,
    now: Option<&str>,
    source: bool,
) -> DefaultDeviceObservation {
    if source && now == Some(MIX_MIC_NODE_NAME) {
        return DefaultDeviceObservation::MixMicIsDefault;
    }
    match now {
        Some(name) if previous != Some(name) => DefaultDeviceObservation::Changed {
            now: name.to_string(),
        },
        _ => DefaultDeviceObservation::Steady,
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use super::*;

    #[test]
    fn stream_target_gate_refuses_default_keys_and_subject_zero() {
        let sink = word(&[
            100, 101, 102, 97, 117, 108, 116, 46, 97, 117, 100, 105, 111, 46, 115, 105, 110, 107,
        ]);
        let configured = word(&[
            100, 101, 102, 97, 117, 108, 116, 46, 99, 111, 110, 102, 105, 103, 117, 114, 101, 100,
            46, 97, 117, 100, 105, 111, 46, 115, 105, 110, 107,
        ]);
        let source = word(&[
            100, 101, 102, 97, 117, 108, 116, 46, 97, 117, 100, 105, 111, 46, 115, 111, 117, 114,
            99, 101,
        ]);
        let key = crate::desktop_route::TARGET_OBJECT_KEY;
        let desktop = crate::desktop_route::DESKTOP_NODE_NAME;
        assert!(allow_stream_target_write(0, key, Some(desktop), None).is_err());
        assert!(allow_stream_target_write(0, key, None, None).is_err());
        assert!(allow_stream_target_write(4, &sink, Some(desktop), None).is_err());
        assert!(allow_stream_target_write(4, &configured, None, None).is_err());
        assert!(allow_stream_target_write(4, &source, None, None).is_err());
        assert!(allow_stream_target_write(4, "target.node", Some(desktop), None).is_err());
        assert!(allow_stream_target_write(4, key, Some("speakers"), Some("-1")).is_err());
        assert!(allow_stream_target_write(4, key, Some(""), Some("-1")).is_err());
        assert!(allow_stream_target_write(4, "Target.object", Some(desktop), None).is_err());
        assert!(allow_stream_target_write(4, key, None, None).is_ok());
        assert!(allow_stream_target_write(4, key, Some(desktop), None).is_ok());
        assert!(allow_stream_target_write(4, key, Some("-1"), Some("-1")).is_ok());
    }

    #[test]
    fn metadata_write_refuses_every_key_including_defaults() {
        for key in [
            "default",
            "default.audio.source",
            "default.audio.sink",
            "default.configured.audio.source",
            "default.configured.audio.sink",
            " Default.Audio.Source ",
            "node.name",
            "priority.session",
            "defaulted",
        ] {
            assert_eq!(
                allow_metadata_write(key),
                Err(RefusedDefaultKey {
                    key: key.to_string(),
                })
            );
        }
        assert!(is_default_metadata_key("default"));
        assert!(is_default_metadata_key(" Default.Audio.Source "));
        assert!(!is_default_metadata_key("defaulted"));
        assert!(metadata_key_allowed(
            " Default.Audio.Source ",
            &["default.audio.source"]
        ));
        assert!(!metadata_key_allowed("node.name", &[]));
    }

    #[test]
    fn resolve_default_source_prefers_audio_source_then_configured() {
        assert_eq!(
            resolve_default_source(&DefaultSourceSnapshot {
                audio_source: Some("{\"name\":\"live-source\"}".into()),
                configured_audio_source: Some("{\"name\":\"stored-source\"}".into()),
            }),
            Ok("live-source".into())
        );
        assert_eq!(
            resolve_default_source(&DefaultSourceSnapshot {
                audio_source: None,
                configured_audio_source: Some("stored-source".into()),
            }),
            Ok("stored-source".into())
        );
        assert_eq!(
            resolve_default_source(&DefaultSourceSnapshot {
                audio_source: Some("{\"name\":\"\"}".into()),
                configured_audio_source: Some("{\"name\":\"stored-source\"}".into()),
            }),
            Ok("stored-source".into())
        );
        assert_eq!(
            resolve_default_source(&DefaultSourceSnapshot {
                audio_source: Some(String::new()),
                configured_audio_source: None,
            }),
            Err(DefaultSourceError::Missing)
        );
        assert_eq!(
            resolve_default_source(&DefaultSourceSnapshot::default()),
            Err(DefaultSourceError::Missing)
        );
        assert_eq!(AUDIO_SOURCE_KEY, "default.audio.source");
        assert_eq!(
            CONFIGURED_AUDIO_SOURCE_KEY,
            "default.configured.audio.source"
        );
    }

    #[test]
    fn only_source_selects_mix_mic_and_the_write_is_refused() {
        assert_eq!(
            observe_default_source(None, Some(MIX_MIC_NODE_NAME)),
            DefaultDeviceObservation::MixMicIsDefault
        );
        assert_eq!(
            observe_default_source(Some(MIX_MIC_NODE_NAME), Some(MIX_MIC_NODE_NAME)),
            DefaultDeviceObservation::MixMicIsDefault
        );
        assert!(allow_metadata_write("default.audio.source").is_err());
        assert_eq!(
            metadata_node_name("{\"name\":\"alsa_input.usb-ExampleMic\"}"),
            Some("alsa_input.usb-ExampleMic".into())
        );
        assert_eq!(
            metadata_node_name("alsa_output.pci"),
            Some("alsa_output.pci".into())
        );
    }

    #[test]
    fn observe_default_source_logs_a_change_and_flags_mix_mic() {
        assert_eq!(
            observe_default_source(Some("alsa"), Some("alsa")),
            DefaultDeviceObservation::Steady
        );
        assert_eq!(
            observe_default_source(Some("alsa"), Some("built-in")),
            DefaultDeviceObservation::Changed {
                now: "built-in".into(),
            }
        );
        assert_eq!(
            observe_default_source(Some("alsa"), Some(MIX_MIC_NODE_NAME)),
            DefaultDeviceObservation::MixMicIsDefault
        );
        assert_eq!(
            observe_default_source(Some(MIX_MIC_NODE_NAME), Some(MIX_MIC_NODE_NAME)),
            DefaultDeviceObservation::MixMicIsDefault
        );
        assert_eq!(
            observe_default_source(Some("alsa"), None),
            DefaultDeviceObservation::Steady
        );
        assert_eq!(
            observe_default_sink(Some("speakers"), Some(MIX_MIC_NODE_NAME)),
            DefaultDeviceObservation::Changed {
                now: MIX_MIC_NODE_NAME.into(),
            }
        );
        assert_eq!(
            observe_default_sink(Some("speakers"), Some("speakers")),
            DefaultDeviceObservation::Steady
        );
    }

    #[test]
    fn source_tree_has_no_default_device_writes() {
        let mut hits = Vec::new();
        for path in source_files() {
            let Ok(text) = std::fs::read_to_string(&path) else {
                continue;
            };
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            let reasons = scan_text(name, &text);
            if !reasons.is_empty() {
                hits.push(format!("{} ({})", path.display(), reasons.join(", ")));
            }
        }
        assert!(hits.is_empty(), "device write in {}", hits.join(", "));
    }

    #[test]
    fn prove_script_stays_off_the_login_defaults() {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../scripts/prove.sh");
        let text = std::fs::read_to_string(&path).expect("scripts/prove.sh");
        assert!(text.contains("omamix-private-0"));
        assert!(text.contains("EXIT INT TERM"));
        assert_private_script_has_no_login_writes(&text);
        let matrix = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../scripts/rate-matrix.sh");
        let matrix_text = std::fs::read_to_string(&matrix).expect("scripts/rate-matrix.sh");
        assert!(matrix_text.contains("omamix-private-0"));
        assert_private_script_has_no_login_writes(&matrix_text);
        let probe = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../scripts/load-probe.sh");
        let probe_text = std::fs::read_to_string(&probe).expect("scripts/load-probe.sh");
        assert!(probe_text.contains("omamix-private-0"));
        assert!(probe_text.contains("EXIT INT TERM"));
        assert_private_script_has_no_login_writes(&probe_text);
        let tap = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../scripts/tap-rate-proof.sh");
        let tap_text = std::fs::read_to_string(&tap).expect("scripts/tap-rate-proof.sh");
        assert!(tap_text.contains("omamix-private-0"));
        assert!(tap_text.contains("EXIT"));
        assert_private_script_has_no_login_writes(&tap_text);
    }

    fn assert_private_script_has_no_login_writes(text: &str) {
        assert!(!text.contains(&word(&[
            115, 101, 116, 45, 100, 101, 102, 97, 117, 108, 116,
        ])));
        assert!(!text.contains(&word(&[115, 101, 116, 45, 118, 111, 108, 117, 109, 101,])));
        assert!(!text.contains(&word(&[115, 101, 116, 45, 109, 117, 116, 101])));
        assert!(!text.contains(&word(&[
            115, 121, 115, 116, 101, 109, 100, 45, 114, 117, 110,
        ])));
    }

    #[test]
    fn scanner_skips_only_the_procedure_script() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
        assert!(is_private_procedure(&root.join("scripts/prove.sh")));
        assert!(is_private_procedure(&root.join("scripts/rate-matrix.sh")));
        assert!(is_private_procedure(&root.join("scripts/load-probe.sh")));
        assert!(is_private_procedure(
            &root.join("scripts/tap-rate-proof.sh")
        ));
        assert!(!is_private_procedure(&root.join("scripts/unplug-watch.sh")));
        assert!(!is_private_procedure(
            &root.join("crates/omamix-core/src/prove.sh")
        ));

        let dir = crate::test_temp_dir("metadata-scanner_skips_only_the_procedure_script");
        let nested = dir.join("scripts");
        std::fs::create_dir_all(&nested).expect("fixture dir");
        let other = nested.join("prove.sh");
        std::fs::write(&other, "#!/bin/bash\n").expect("fixture");
        assert!(!is_private_procedure(&other));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn scanner_catches_alias_link_join_and_split_format() {
        let alias = word(&[
            117, 115, 101, 32, 115, 116, 100, 58, 58, 112, 114, 111, 99, 101, 115, 115, 58, 58, 67,
            111, 109, 109, 97, 110, 100, 32, 97, 115, 32, 67, 109, 100, 59, 10, 67, 109, 100, 58,
            58, 110, 101, 119, 40, 34, 112, 119, 45, 108, 105, 110, 107, 34, 41, 59, 10,
        ]);
        assert!(scan_text("evil.rs", &alias).contains(&"spawn"));
        assert!(scan_text("evil.rs", &alias).contains(&"link-tool"));

        let join = word(&[
            104, 111, 109, 101, 46, 106, 111, 105, 110, 40, 34, 46, 99, 111, 110, 102, 105, 103,
            34, 41, 46, 106, 111, 105, 110, 40, 34, 119, 105, 114, 101, 112, 108, 117, 109, 98,
            101, 114, 34, 41, 10,
        ]);
        assert!(scan_text("evil.rs", &join).contains(&"config-dir"));

        let split = word(&[
            102, 111, 114, 109, 97, 116, 33, 40, 34, 123, 125, 45, 123, 125, 34, 44, 32, 34, 115,
            101, 116, 34, 44, 32, 34, 118, 111, 108, 117, 109, 101, 34, 41, 10,
        ]);
        assert!(scan_text("evil.rs", &split).contains(&"volume"));

        let ctl = word(&[115, 121, 115, 116, 101, 109, 99, 116, 108, 10]);
        assert!(scan_text("evil.rs", &ctl).contains(&"service"));

        let param = word(&[
            110, 111, 100, 101, 46, 115, 101, 116, 95, 112, 97, 114, 97, 109, 40, 105, 100, 41, 10,
        ]);
        assert!(scan_text("filter.rs", &param).contains(&"param"));

        let mut far = "x".repeat(200);
        far.push_str(&word(&[
            115, 101, 116, 95, 112, 114, 111, 112, 101, 114, 116, 121,
        ]));
        far.push_str(&"y".repeat(200));
        far.push_str(&word(&[
            100, 101, 102, 97, 117, 108, 116, 46, 99, 111, 110, 102, 105, 103, 117, 114, 101, 100,
        ]));
        assert!(scan_text("evil.rs", &far).contains(&"configured"));

        let build_bad = word(&[
            67, 111, 109, 109, 97, 110, 100, 58, 58, 110, 101, 119, 40, 34, 115, 121, 115, 116,
            101, 109, 99, 116, 108, 34, 41, 10,
        ]);
        assert!(scan_text("build.rs", &build_bad).contains(&"spawn"));
        let build_ok = word(&[
            67, 111, 109, 109, 97, 110, 100, 58, 58, 110, 101, 119, 40, 38, 112, 107, 103, 95, 99,
            111, 110, 102, 105, 103, 41, 10,
        ]);
        assert!(scan_text("build.rs", &build_ok).is_empty());

        let angled = word(&[
            60, 67, 111, 109, 109, 97, 110, 100, 62, 58, 58, 110, 101, 119, 40, 34, 112, 119, 45,
            108, 105, 110, 107, 34, 41, 10,
        ]);
        assert!(scan_text("evil.rs", &angled).contains(&"spawn"));

        let glued = word(&[
            99, 111, 110, 99, 97, 116, 33, 40, 34, 112, 119, 45, 34, 44, 32, 34, 108, 105, 110,
            107, 34, 41, 10,
        ]);
        assert!(scan_text("evil.rs", &glued).contains(&"link-tool"));

        let slice = word(&[
            91, 34, 115, 101, 116, 34, 44, 32, 34, 112, 97, 114, 97, 109, 34, 93, 46, 106, 111,
            105, 110, 40, 34, 95, 34, 41, 10,
        ]);
        assert!(scan_text("evil.rs", &slice).contains(&"param"));

        let exec_call = word(&[
            108, 105, 98, 99, 58, 58, 101, 120, 101, 99, 118, 112, 40, 112, 97, 116, 104, 44, 32,
            97, 114, 103, 118, 41, 10,
        ]);
        assert!(scan_text("evil.rs", &exec_call).contains(&"exec"));

        let short_exec = word(&[
            108, 105, 98, 99, 58, 58, 101, 120, 101, 99, 118, 40, 112, 97, 116, 104, 44, 32, 97,
            114, 103, 118, 41, 10,
        ]);
        assert!(scan_text("evil.rs", &short_exec).contains(&"exec"));

        let posix = word(&[
            112, 111, 115, 105, 120, 95, 115, 112, 97, 119, 110, 40, 112, 97, 116, 104, 41, 10,
        ]);
        assert!(scan_text("evil.rs", &posix).contains(&"posix"));

        let system_call = word(&[
            108, 105, 98, 99, 58, 58, 115, 121, 115, 116, 101, 109, 40, 99, 109, 100, 41, 10,
        ]);
        assert!(scan_text("evil.rs", &system_call).contains(&"system"));

        let cli = word(&[
            112, 119, 45, 99, 108, 105, 32, 100, 101, 115, 116, 114, 111, 121, 10,
        ]);
        assert!(scan_text("evil.rs", &cli).contains(&"cli"));

        let bare = word(&[
            46, 106, 111, 105, 110, 40, 34, 119, 105, 114, 101, 112, 108, 117, 109, 98, 101, 114,
            34, 41, 10,
        ]);
        assert!(scan_text("evil.rs", &bare).contains(&"config-dir"));

        let spaced = word(&[
            46, 106, 111, 105, 110, 40, 32, 34, 119, 105, 114, 101, 112, 108, 117, 109, 98, 101,
            114, 34, 32, 41, 10,
        ]);
        assert!(scan_text("evil.rs", &spaced).contains(&"config-dir"));

        let pushed = word(&[
            112, 97, 116, 104, 46, 112, 117, 115, 104, 40, 34, 112, 105, 112, 101, 119, 105, 114,
            101, 34, 41, 10,
        ]);
        assert!(scan_text("evil.rs", &pushed).contains(&"config-dir"));

        let fork_call = word(&[108, 105, 98, 99, 58, 58, 102, 111, 114, 107, 40, 41, 10]);
        assert!(scan_text("evil.rs", &fork_call).contains(&"fork"));

        let ufcs_push = word(&[
            80, 97, 116, 104, 66, 117, 102, 58, 58, 112, 117, 115, 104, 40, 38, 109, 117, 116, 32,
            112, 44, 32, 34, 119, 105, 114, 101, 112, 108, 117, 109, 98, 101, 114, 34, 41, 10,
        ]);
        assert!(scan_text("evil.rs", &ufcs_push).contains(&"config-dir"));

        let ufcs_join = word(&[
            80, 97, 116, 104, 58, 58, 106, 111, 105, 110, 40, 112, 44, 32, 34, 112, 105, 112, 101,
            119, 105, 114, 101, 34, 41, 10,
        ]);
        assert!(scan_text("evil.rs", &ufcs_join).contains(&"config-dir"));

        let raw_dir = word(&[
            114, 34, 119, 105, 114, 101, 112, 108, 117, 109, 98, 101, 114, 34, 10,
        ]);
        assert!(scan_text("evil.rs", &raw_dir).contains(&"config-dir"));

        let const_join = word(&[
            99, 111, 110, 115, 116, 32, 87, 80, 58, 32, 38, 115, 116, 114, 32, 61, 32, 34, 104,
            121, 112, 114, 34, 59, 10, 120, 46, 106, 111, 105, 110, 40, 87, 80, 41, 10,
        ]);
        assert!(scan_text("evil.rs", &const_join).contains(&"config-dir"));

        let one_const = word(&[
            99, 111, 110, 115, 116, 32, 68, 58, 32, 38, 115, 116, 114, 32, 61, 32, 34, 119, 105,
            114, 101, 112, 108, 117, 109, 98, 101, 114, 34, 59, 10, 112, 46, 106, 111, 105, 110,
            40, 68, 41, 10,
        ]);
        assert!(scan_text("evil.rs", &one_const).contains(&"config-dir"));

        let one_let = word(&[
            108, 101, 116, 32, 68, 58, 32, 38, 115, 116, 114, 32, 61, 32, 34, 112, 105, 112, 101,
            119, 105, 114, 101, 34, 59, 10, 112, 46, 106, 111, 105, 110, 40, 68, 41, 10,
        ]);
        assert!(scan_text("evil.rs", &one_let).contains(&"config-dir"));

        let const_push = word(&[
            99, 111, 110, 115, 116, 32, 68, 58, 32, 38, 115, 116, 114, 32, 61, 32, 34, 104, 121,
            112, 114, 34, 59, 10, 112, 46, 112, 117, 115, 104, 40, 68, 41, 10,
        ]);
        assert!(scan_text("evil.rs", &const_push).contains(&"config-dir"));

        let mut split_at = word(&[
            99, 111, 110, 115, 116, 32, 68, 58, 32, 38, 115, 116, 114, 32, 61, 32, 34, 119, 105,
            114, 101, 112, 108, 117, 109, 98, 101, 114, 34, 59, 10,
        ]);
        let raw_end = 7 + 80;
        while split_at.len() < raw_end - 1 {
            split_at.push(' ');
        }
        split_at.push('\u{2212}');
        assert!(
            !split_at.is_char_boundary(raw_end),
            "fixture must straddle a byte index"
        );
        split_at.push('\n');
        split_at.push_str(&word(&[112, 46, 106, 111, 105, 110, 40, 68, 41, 10]));
        assert!(scan_text("evil.rs", &split_at).contains(&"config-dir"));

        let mut mid_window = String::new();
        mid_window.push('\u{2212}');
        mid_window.push_str(&"b".repeat(78));
        mid_window.push_str(&word(&[46, 106, 111, 105, 110, 40]));
        mid_window.push_str(&"a".repeat(239));
        mid_window.push('\u{2212}');
        let _ = scan_text("boundary.rs", &mid_window);

        let vfork_call = word(&[
            108, 105, 98, 99, 58, 58, 118, 102, 111, 114, 107, 40, 41, 10,
        ]);
        assert!(scan_text("evil.rs", &vfork_call).contains(&"fork"));

        let nix_fork = word(&[
            110, 105, 120, 58, 58, 117, 110, 105, 115, 116, 100, 58, 58, 102, 111, 114, 107, 40,
            41, 10,
        ]);
        assert!(scan_text("evil.rs", &nix_fork).contains(&"fork"));

        let property_only = word(&[
            110, 111, 100, 101, 46, 115, 101, 116, 95, 112, 114, 111, 112, 101, 114, 116, 121, 40,
            105, 100, 41, 10,
        ]);
        assert!(scan_text("evil.rs", &property_only).contains(&"property"));
    }

    fn scan_text<'a>(name: &str, text: &str) -> Vec<&'a str> {
        let dash = word(&[115, 101, 116, 45, 100, 101, 102, 97, 117, 108, 116]);
        let underscore = word(&[115, 101, 116, 95, 100, 101, 102, 97, 117, 108, 116]);
        let property = word(&[115, 101, 116, 95, 112, 114, 111, 112, 101, 114, 116, 121]);
        let set_volume = word(&[115, 101, 116, 45, 118, 111, 108, 117, 109, 101]);
        let set_mute = word(&[115, 101, 116, 45, 109, 117, 116, 101]);
        let pw_metadata = word(&[112, 119, 45, 109, 101, 116, 97, 100, 97, 116, 97]);
        let link_tool = word(&[112, 119, 45, 108, 105, 110, 107]);
        let cli_tool = word(&[112, 119, 45, 99, 108, 105]);
        let service = word(&[115, 121, 115, 116, 101, 109, 99, 116, 108]);
        let mixer_cmd = word(&[97, 109, 105, 120, 101, 114]);
        let alsa_cmd = word(&[97, 108, 115, 97, 99, 116, 108]);
        let param_call = word(&[115, 101, 116, 95, 112, 97, 114, 97, 109]);
        let set_dash = word(&[115, 101, 116, 45]);
        let config_wp = word(&[
            46, 99, 111, 110, 102, 105, 103, 47, 119, 105, 114, 101, 112, 108, 117, 109, 98, 101,
            114,
        ]);
        let config_pw = word(&[
            46, 99, 111, 110, 102, 105, 103, 47, 112, 105, 112, 101, 119, 105, 114, 101,
        ]);
        let config_hypr = word(&[46, 99, 111, 110, 102, 105, 103, 47, 104, 121, 112, 114]);
        let configured = word(&[
            100, 101, 102, 97, 117, 108, 116, 46, 99, 111, 110, 102, 105, 103, 117, 114, 101, 100,
        ]);
        let default_word = word(&[100, 101, 102, 97, 117, 108, 116]);
        let exec = word(&[101, 120, 101, 99, 118]);
        let libc_fork = word(&[108, 105, 98, 99, 58, 58, 102, 111, 114, 107]);
        let libc_vfork = word(&[108, 105, 98, 99, 58, 58, 118, 102, 111, 114, 107]);
        let nix_fork = word(&[
            110, 105, 120, 58, 58, 117, 110, 105, 115, 116, 100, 58, 58, 102, 111, 114, 107,
        ]);
        let posix = word(&[112, 111, 115, 105, 120, 95, 115, 112, 97, 119, 110]);
        let libc_system = word(&[108, 105, 98, 99, 58, 58, 115, 121, 115, 116, 101, 109]);
        let mut reasons = Vec::new();
        if mentions(text, &dash) {
            reasons.push("dash");
        }
        if mentions(text, &underscore) {
            reasons.push("underscore");
        }
        if mentions(text, &set_volume) {
            reasons.push("volume");
        }
        if mentions(text, &set_mute) {
            reasons.push("mute");
        }
        if mentions(text, &pw_metadata) {
            reasons.push("metadata-tool");
        }
        if mentions(text, &link_tool) {
            reasons.push("link-tool");
        }
        if mentions(text, &cli_tool) {
            reasons.push("cli");
        }
        if mentions(text, &service) {
            reasons.push("service");
        }
        if mentions(text, &mixer_cmd) {
            reasons.push("mixer");
        }
        if mentions(text, &alsa_cmd) {
            reasons.push("alsa-ctl");
        }
        if mentions(text, &config_wp)
            || mentions(text, &config_pw)
            || mentions(text, &config_hypr)
            || joined_config(text, &config_wp, &config_pw, &config_hypr)
            || bare_join(text, &config_wp, &config_pw, &config_hypr)
            || push_config(text, &config_wp, &config_pw, &config_hypr)
            || ufcs_config(text, &config_wp, &config_pw, &config_hypr)
            || raw_config(text, &config_wp, &config_pw, &config_hypr)
            || const_join(text, &config_wp, &config_pw, &config_hypr)
        {
            reasons.push("config-dir");
        }
        if spawn_forbidden(name, text) {
            reasons.push("spawn");
        }
        if mentions(text, &exec) {
            reasons.push("exec");
        }
        if mentions(text, &libc_fork) || mentions(text, &libc_vfork) || mentions(text, &nix_fork) {
            reasons.push("fork");
        }
        if mentions(text, &posix) {
            reasons.push("posix");
        }
        if mentions(text, &libc_system) {
            reasons.push("system");
        }
        if mentions(text, &param_call) {
            reasons.push("param");
        }
        if mentions(text, &property) {
            reasons.push("property");
        }
        if text.contains(&property) && text.contains(&configured) {
            reasons.push("configured");
        }
        if set_dash_near(text, &set_dash, &default_word) {
            reasons.push("split");
        }
        reasons
    }

    fn word(bytes: &[u8]) -> String {
        String::from_utf8(bytes.to_vec()).expect("utf8")
    }

    fn spawn_forbidden(name: &str, text: &str) -> bool {
        let command = word(&[67, 111, 109, 109, 97, 110, 100]);
        let mut callers = vec![command.clone()];
        callers.extend(command_aliases(text, &command));
        let mut sites = Vec::new();
        for caller in &callers {
            for token in [format!("{caller}::new"), format!("{caller}>::new")] {
                let mut rest = text;
                while let Some(at) = rest.find(&token) {
                    let after = rest[at + token.len()..].trim_start();
                    sites.push(after.chars().take(48).collect::<String>());
                    rest = &rest[at + token.len()..];
                }
            }
        }
        if sites.is_empty() {
            return false;
        }
        if name == "build.rs" {
            return !sites.iter().all(|site| {
                site.starts_with("(&pkg_config)") || site.starts_with("(\"pkg-config\")")
            });
        }
        true
    }

    fn command_aliases(text: &str, command: &str) -> Vec<String> {
        let mut names = Vec::new();
        let marker = format!("{command} as ");
        for line in text.lines() {
            let line = line.trim();
            if let Some(rest) = line.strip_prefix("type ")
                && let Some((name, rhs)) = rest.split_once('=')
                && rhs.contains(command)
            {
                let name = name.trim().trim_end_matches(';');
                if !name.is_empty() {
                    names.push(name.to_string());
                }
            }
            if let Some(at) = line.find(&marker) {
                let after = &line[at + marker.len()..];
                let ident: String = after
                    .chars()
                    .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                    .collect();
                if !ident.is_empty() {
                    names.push(ident);
                }
            }
        }
        names
    }

    fn joined_config(text: &str, config_wp: &str, config_pw: &str, config_hypr: &str) -> bool {
        let join = word(&[46, 106, 111, 105, 110, 40]);
        let config = word(&[46, 99, 111, 110, 102, 105, 103]);
        let prefix_len = word(&[46, 99, 111, 110, 102, 105, 103, 47]).len();
        let dirs = [
            &config_wp[prefix_len..],
            &config_pw[prefix_len..],
            &config_hypr[prefix_len..],
        ];
        let mut start = 0;
        while let Some(found) = text[start..].find(&join) {
            let at = start + found;
            let window = slice_window(text, at.saturating_sub(80), at + 160);
            if window.contains(&config) && dirs.iter().any(|dir| window.contains(dir)) {
                return true;
            }
            start = at + join.len();
        }
        false
    }

    fn config_dirs<'a>(
        config_wp: &'a str,
        config_pw: &'a str,
        config_hypr: &'a str,
    ) -> [&'a str; 3] {
        let prefix_len = word(&[46, 99, 111, 110, 102, 105, 103, 47]).len();
        [
            &config_wp[prefix_len..],
            &config_pw[prefix_len..],
            &config_hypr[prefix_len..],
        ]
    }

    fn quoted_after(text: &str, marker: &str, dirs: &[&str]) -> bool {
        let mut start = 0;
        while let Some(found) = text[start..].find(marker) {
            let after = text[start + found + marker.len()..].trim_start();
            if let Some(rest) = after.strip_prefix('"')
                && dirs.iter().any(|dir| rest.starts_with(dir))
            {
                return true;
            }
            start = start + found + marker.len();
        }
        false
    }

    fn bare_join(text: &str, config_wp: &str, config_pw: &str, config_hypr: &str) -> bool {
        let marker = word(&[46, 106, 111, 105, 110, 40]);
        let dirs = config_dirs(config_wp, config_pw, config_hypr);
        quoted_after(text, &marker, &dirs)
    }

    fn push_config(text: &str, config_wp: &str, config_pw: &str, config_hypr: &str) -> bool {
        let marker = word(&[46, 112, 117, 115, 104, 40]);
        let dirs = config_dirs(config_wp, config_pw, config_hypr);
        invocation_names_dir(text, &marker, &dirs)
    }

    fn ufcs_config(text: &str, config_wp: &str, config_pw: &str, config_hypr: &str) -> bool {
        let dirs = config_dirs(config_wp, config_pw, config_hypr);
        let push = word(&[
            80, 97, 116, 104, 66, 117, 102, 58, 58, 112, 117, 115, 104, 40,
        ]);
        let join = word(&[80, 97, 116, 104, 58, 58, 106, 111, 105, 110, 40]);
        invocation_names_dir(text, &push, &dirs) || invocation_names_dir(text, &join, &dirs)
    }

    fn raw_config(text: &str, config_wp: &str, config_pw: &str, config_hypr: &str) -> bool {
        let dirs = config_dirs(config_wp, config_pw, config_hypr);
        let raw = word(&[114, 34]);
        let raw_hash = word(&[114, 35, 34]);
        dirs.iter().any(|dir| {
            text.contains(&format!("{raw}{dir}")) || text.contains(&format!("{raw_hash}{dir}"))
        })
    }

    fn const_join(text: &str, config_wp: &str, config_pw: &str, config_hypr: &str) -> bool {
        let dirs = config_dirs(config_wp, config_pw, config_hypr);
        let join = word(&[46, 106, 111, 105, 110, 40]);
        let push = word(&[46, 112, 117, 115, 104, 40]);
        let path_join = word(&[80, 97, 116, 104, 58, 58, 106, 111, 105, 110, 40]);
        const_arg_names_dir(text, &join, &dirs)
            || const_arg_names_dir(text, &push, &dirs)
            || const_arg_names_dir(text, &path_join, &dirs)
    }

    fn call_args(after: &str) -> &str {
        let mut depth = 1;
        let mut limit = 0;
        for (i, c) in after.char_indices() {
            if i >= 240 {
                break;
            }
            match c {
                '(' => depth += 1,
                ')' => {
                    depth -= 1;
                    if depth == 0 {
                        return &after[..i];
                    }
                }
                _ => {}
            }
            limit = i + c.len_utf8();
        }
        &after[..limit.min(after.len())]
    }

    fn slice_window(text: &str, from: usize, to: usize) -> &str {
        let end = to.min(text.len());
        let start = text.floor_char_boundary(from.min(end));
        let end = text.ceil_char_boundary(end);
        &text[start..end]
    }

    fn invocation_names_dir(text: &str, marker: &str, dirs: &[&str]) -> bool {
        let mut start = 0;
        while let Some(found) = text[start..].find(marker) {
            let args = call_args(&text[start + found + marker.len()..]);
            if dirs.iter().any(|dir| args.contains(&format!("\"{dir}"))) {
                return true;
            }
            start = start + found + marker.len();
        }
        false
    }

    fn const_arg_names_dir(text: &str, marker: &str, dirs: &[&str]) -> bool {
        let mut start = 0;
        while let Some(found) = text[start..].find(marker) {
            let args = call_args(&text[start + found + marker.len()..]);
            let mut ident = String::new();
            for c in args.chars() {
                if c.is_ascii_alphanumeric() || c == '_' {
                    ident.push(c);
                    continue;
                }
                if ident_holds_dir(text, &ident, dirs) {
                    return true;
                }
                ident.clear();
            }
            if ident_holds_dir(text, &ident, dirs) {
                return true;
            }
            start = start + found + marker.len();
        }
        false
    }

    fn ident_holds_dir(text: &str, ident: &str, dirs: &[&str]) -> bool {
        if ident.is_empty() || ident.chars().all(|c| c.is_ascii_digit()) {
            return false;
        }
        for prefix in ["const ", "let ", "static "] {
            let mut rest = text;
            let marker = format!("{prefix}{ident}");
            while let Some(at) = rest.find(&marker) {
                let after = at + marker.len();
                let boundary_ok = match rest[after..].chars().next() {
                    Some(c) => !c.is_ascii_alphanumeric() && c != '_',
                    None => true,
                };
                if boundary_ok {
                    let slice = slice_window(rest, at, after + 80);
                    if dirs.iter().any(|dir| slice.contains(&format!("\"{dir}"))) {
                        return true;
                    }
                }
                rest = &rest[after..];
            }
        }
        false
    }

    fn mentions(text: &str, needle: &str) -> bool {
        text.contains(needle)
            || format_assembles(text, &[needle])
            || concat_assembles(text, &[needle])
            || slice_join_assembles(text, &[needle])
    }

    fn concat_assembles(text: &str, forbidden: &[&str]) -> bool {
        let marker = word(&[99, 111, 110, 99, 97, 116, 33]);
        let mut rest = text;
        while let Some(at) = rest.find(&marker) {
            let tail = rest[at + marker.len()..].trim_start();
            if let Some(body) = paren_body(tail) {
                let built: String = string_literals(body).concat();
                if forbidden.iter().any(|item| built.contains(*item)) {
                    return true;
                }
            }
            rest = &rest[at + marker.len()..];
        }
        false
    }

    fn slice_join_assembles(text: &str, forbidden: &[&str]) -> bool {
        let marker = word(&[46, 106, 111, 105, 110, 40]);
        let mut rest = text;
        while let Some(at) = rest.find(&marker) {
            let before = rest[..at].trim_end();
            if let Some(open) = before.rfind('[')
                && before.ends_with(']')
            {
                let inside = &before[open + 1..before.len() - 1];
                let parts = string_literals(inside);
                let tail = &rest[at + marker.len()..];
                let sep = string_literals(tail.split(')').next().unwrap_or(""));
                let built = parts.join(sep.first().map(String::as_str).unwrap_or(""));
                if forbidden.iter().any(|item| built.contains(*item)) {
                    return true;
                }
            }
            rest = &rest[at + marker.len()..];
        }
        false
    }

    fn format_assembles(text: &str, forbidden: &[&str]) -> bool {
        let mut rest = text;
        while let Some(at) = rest.find("format!") {
            let tail = rest[at + "format!".len()..].trim_start();
            if let Some(body) = paren_body(tail)
                && let Some(built) = assemble_format(body)
                && forbidden.iter().any(|item| built.contains(*item))
            {
                return true;
            }
            rest = &rest[at + "format!".len()..];
        }
        false
    }

    fn paren_body(text: &str) -> Option<&str> {
        let mut chars = text.char_indices();
        if chars.next()?.1 != '(' {
            return None;
        }
        let mut depth = 1;
        let mut in_str = false;
        let mut escape = false;
        for (index, ch) in chars {
            if in_str {
                if escape {
                    escape = false;
                    continue;
                }
                if ch == '\\' {
                    escape = true;
                    continue;
                }
                if ch == '"' {
                    in_str = false;
                }
                continue;
            }
            match ch {
                '"' => in_str = true,
                '(' => depth += 1,
                ')' => {
                    depth -= 1;
                    if depth == 0 {
                        return Some(&text[1..index]);
                    }
                }
                _ => {}
            }
        }
        None
    }

    fn assemble_format(body: &str) -> Option<String> {
        let literals = string_literals(body);
        let template = literals.first()?;
        let mut args = literals.iter().skip(1);
        let mut out = String::new();
        let mut chars = template.chars().peekable();
        while let Some(ch) = chars.next() {
            if ch == '{' && chars.peek() == Some(&'}') {
                chars.next();
                out.push_str(args.next()?);
            } else {
                out.push(ch);
            }
        }
        Some(out)
    }

    fn string_literals(body: &str) -> Vec<String> {
        let mut out = Vec::new();
        let bytes = body.as_bytes();
        let mut index = 0;
        while index < bytes.len() {
            if bytes[index] != b'"' {
                index += 1;
                continue;
            }
            index += 1;
            let mut literal = String::new();
            while index < bytes.len() {
                let ch = bytes[index] as char;
                index += 1;
                if ch == '\\' && index < bytes.len() {
                    literal.push(bytes[index] as char);
                    index += 1;
                    continue;
                }
                if ch == '"' {
                    break;
                }
                literal.push(ch);
            }
            out.push(literal);
        }
        out
    }

    fn set_dash_near(text: &str, set_dash: &str, default_word: &str) -> bool {
        let mut start = 0;
        while let Some(found) = text[start..].find(set_dash) {
            let at = start + found;
            let window = slice_window(text, at.saturating_sub(48), at + set_dash.len() + 48);
            if window.contains(default_word) {
                return true;
            }
            start = at + set_dash.len();
        }
        false
    }

    fn source_files() -> Vec<PathBuf> {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
        let mut out = Vec::new();
        collect(&root.join("crates"), &mut out);
        collect(&root.join("scripts"), &mut out);
        let pkgbuild = root.join("PKGBUILD");
        if pkgbuild.is_file() {
            out.push(pkgbuild);
        }
        out
    }

    fn collect(dir: &Path, out: &mut Vec<PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                if path.file_name().is_some_and(|name| name == "target") {
                    continue;
                }
                collect(&path, out);
            } else if is_private_procedure(&path) {
            } else if matches!(
                path.extension().and_then(|ext| ext.to_str()),
                Some("rs") | Some("sh") | Some("toml")
            ) {
                out.push(path);
            }
        }
    }

    fn is_private_procedure(path: &Path) -> bool {
        let Ok(path) = path.canonicalize() else {
            return false;
        };
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        [
            "scripts/prove.sh",
            "scripts/rate-matrix.sh",
            "scripts/load-probe.sh",
            "scripts/tap-rate-proof.sh",
        ]
        .into_iter()
        .filter_map(|rel| root.join(rel).canonicalize().ok())
        .any(|procedure| procedure == path)
    }
}
