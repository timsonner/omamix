//! Node properties the PipeWire backend sets.
//!
//! These are the PipeWire key strings (`PW_KEY_*`), kept here so the contract
//! can be tested with no libpipewire. Mix Mic is an adapter-backed
//! `Audio/Source/Virtual` node. The `pw_filter` is a separate internal node.
//! See docs/ARCHITECTURE.md.

pub use omamix_core::graph::OMAMIX_OWNED_KEY;
pub use omamix_core::route::MIX_MIC_NODE_NAME;

/// `priority.session` and `priority.driver` for Mix Mic.
///
/// WirePlumber ranks candidates by `priority.session`, then `priority.driver`,
/// otherwise 0. A higher candidate always wins. There is no fallback source
/// at another priority. If Mix Mic is the only `Audio/Source`,
/// `Audio/Source/Virtual`, or `Audio/Duplex`, it becomes the default, and
/// omamix then destroys that node. `default.configured.*` is never written.
/// The unplug check is `scripts/unplug-watch.sh`, not this constant.
pub const MIX_MIC_SESSION_PRIORITY: i32 = 1;

/// True when Mix Mic's priority is strictly above every other candidate.
pub fn mix_mic_selected_as_default(other_priorities: &[i32]) -> bool {
    other_priorities
        .iter()
        .all(|priority| *priority < MIX_MIC_SESSION_PRIORITY)
}

/// One `pw_filter` and one process callback. Documented in ARCHITECTURE.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClockPlan {
    SingleFilter,
}

pub const CLOCK_PLAN: ClockPlan = ClockPlan::SingleFilter;

/// `node.description` shown in source pickers.
pub const MIX_MIC_DESCRIPTION: &str = "Mix Mic";

/// `media.class` of the public Mix Mic node. An adapter so it can be a source
/// without a session manager configuring its ports.
pub const MIX_MIC_MEDIA_CLASS: &str = "Audio/Source/Virtual";

/// Samples a Mix Mic capture port reports.
///
/// `chain` is the master delay. `upstream` is the rate already on the filter
/// output. `adapter` is delay the null-audio-sink adapter adds on top.
/// `monitor.passthrough` copies `chain + upstream` from the filter output
/// onto the capture port. Add `adapter` when the adapter inserts more.
pub fn mix_mic_capture_latency(chain: u32, upstream: u32, adapter: u32) -> u32 {
    chain.saturating_add(upstream).saturating_add(adapter)
}

/// JSON for `adapter.auto-port-config`. The null-audio-sink follower exposes
/// an enum format; the adapter applies this at init and creates dsp ports
/// from `audio.position`. `monitor` is true so a recorder can capture the
/// source. A session manager is not required.
pub const ADAPTER_AUTO_PORT_CONFIG: &str =
    r#"{"mode":"dsp","monitor":true,"control":false,"position":"preserve"}"#;

/// JSON for `node.param.PortConfig`, applied by the node when its
/// implementation is set. Direction is Input because `support.null-audio-sink`
/// has an input port. The format makes the dsp ports exist immediately.
/// `rate` is 1 so a converter that rejects a missing rate still accepts the
/// pod. Dsp mode clears that rate and the node follows the graph.
pub const MIX_MIC_PORT_CONFIG: &str = r#"{"direction":"Input","mode":"dsp","monitor":true,"control":false,"format":{"mediaType":"audio","mediaSubtype":"raw","format":"F32P","rate":1,"channels":2,"position":["FL","FR"]}}"#;

/// JSON for `node.param.Props`. Unity gain on the public adapter, same
/// channels the filter advertises on connect.
pub const MIX_MIC_PROPS_PARAM: &str = r#"{"volume":1.0,"mute":false,"channelVolumes":[1.0,1.0],"softMute":false,"softVolumes":[1.0,1.0]}"#;

/// Internal mix engine. Not a source, so it is not a default candidate.
pub const FILTER_NODE_NAME: &str = "omamix.mix-engine";

/// `media.class` of the internal filter. Not `Audio/Source`,
/// `Audio/Source/Virtual`, `Audio/Duplex`, or `Stream/Output/Audio`.
pub const FILTER_MEDIA_CLASS: &str = "Audio/DSP";

/// Playback-app taps use this class. They are not sources.
pub const APP_CAPTURE_MEDIA_CLASS: &str = "Stream/Input/Audio";

/// Property bag as `(key, value)` pairs.
///
/// This bag does not write `node.driver` or `node.want-driver`. The
/// `support.null-audio-sink` factory marks the adapter `node.driver`.
/// `priority.driver` stays 1 so Mix Mic loses a driver election against ALSA.
pub fn mix_mic_properties() -> Vec<(&'static str, &'static str)> {
    vec![
        ("node.name", MIX_MIC_NODE_NAME),
        ("node.description", MIX_MIC_DESCRIPTION),
        ("media.class", MIX_MIC_MEDIA_CLASS),
        ("node.virtual", "true"),
        ("media.role", "Production"),
        ("audio.channels", "2"),
        ("audio.position", "FL,FR"),
        ("priority.session", "1"),
        ("priority.driver", "1"),
        ("node.dont-reconnect", "true"),
        ("node.autoconnect", "false"),
        ("object.linger", "false"),
        ("monitor.passthrough", "true"),
        (OMAMIX_OWNED_KEY, "true"),
        ("adapter.auto-port-config", ADAPTER_AUTO_PORT_CONFIG),
        ("node.param.PortConfig", MIX_MIC_PORT_CONFIG),
        ("node.param.Props", MIX_MIC_PROPS_PARAM),
    ]
}

pub fn mix_minus_properties() -> Vec<(&'static str, &'static str)> {
    vec![
        ("node.name", omamix_core::route::MIX_MINUS_NODE_NAME),
        ("node.description", "Mix Minus"),
        ("media.class", MIX_MIC_MEDIA_CLASS),
        ("node.virtual", "true"),
        ("audio.channels", "2"),
        ("audio.position", "FL,FR"),
        ("priority.session", "1"),
        ("priority.driver", "1"),
        ("object.linger", "false"),
        ("node.autoconnect", "false"),
        ("node.dont-reconnect", "true"),
        (OMAMIX_OWNED_KEY, "true"),
        ("monitor.passthrough", "true"),
        ("adapter.auto-port-config", ADAPTER_AUTO_PORT_CONFIG),
        ("node.param.PortConfig", MIX_MIC_PORT_CONFIG),
        ("node.param.Props", MIX_MIC_PROPS_PARAM),
    ]
}

pub fn desktop_sink_properties() -> Vec<(&'static str, &'static str)> {
    vec![
        ("node.name", omamix_core::desktop_route::DESKTOP_NODE_NAME),
        ("node.description", "omamix Desktop"),
        ("media.class", "Audio/Sink/Virtual"),
        ("node.virtual", "true"),
        ("priority.session", "1"),
        ("priority.driver", "1"),
        ("object.linger", "false"),
        ("node.autoconnect", "false"),
        ("node.dont-reconnect", "true"),
        (OMAMIX_OWNED_KEY, "true"),
        ("monitor.passthrough", "true"),
        ("adapter.auto-port-config", ADAPTER_AUTO_PORT_CONFIG),
        ("node.param.PortConfig", MIX_MIC_PORT_CONFIG),
    ]
}

/// Properties for one playback tap.
///
/// Used both for a dedicated app strip and for each stream the "other desktop
/// audio" strip attaches. `stream.capture.sink` is absent: that would monitor
/// the whole sink, double apps that already have strips, and feed headphone
/// sends back into Mix Mic. `target.object` is absent too: on a capture stream
/// it makes WirePlumber move that app onto our node and off the user's sink.
/// The backend links the app's output ports to this stream as an extra
/// listener.
pub fn app_capture_properties(node_name: &str) -> Vec<(String, String)> {
    vec![
        ("node.name".into(), node_name.into()),
        ("node.description".into(), "omamix capture".into()),
        ("media.class".into(), APP_CAPTURE_MEDIA_CLASS.into()),
        ("node.passive".into(), "true".into()),
        ("stream.dont-remix".into(), "true".into()),
        ("node.autoconnect".into(), "false".into()),
        ("node.dont-reconnect".into(), "true".into()),
        ("object.linger".into(), "false".into()),
        (OMAMIX_OWNED_KEY.into(), "true".into()),
    ]
}

/// The internal `pw_filter`. One process callback. Not the public Mix Mic node.
///
/// This bag does not write `node.driver` or `node.want-driver`.
/// `PW_FILTER_FLAG_DRIVER` is not passed to `pw_filter_connect`, so PipeWire
/// marks the filter `node.want-driver` and points `node.driver-id` at Mix Mic.
pub fn filter_properties() -> Vec<(&'static str, &'static str)> {
    vec![
        ("node.name", FILTER_NODE_NAME),
        ("node.description", "omamix mix engine"),
        ("media.class", FILTER_MEDIA_CLASS),
        ("node.virtual", "true"),
        ("priority.session", "1"),
        ("priority.driver", "1"),
        ("node.dont-reconnect", "true"),
        ("node.autoconnect", "false"),
        ("object.linger", "false"),
        (OMAMIX_OWNED_KEY, "true"),
    ]
}

/// Headphone send. Same client as Mix Mic, so the loop guard excludes it.
pub fn headphone_send_properties(node_name: &str) -> Vec<(String, String)> {
    owned_playback(node_name, "omamix headphones")
}

/// Monitor of the final mix. Same client as Mix Mic.
pub fn monitor_mix_properties(node_name: &str) -> Vec<(String, String)> {
    owned_playback(node_name, "omamix monitor")
}

fn owned_playback(node_name: &str, description: &str) -> Vec<(String, String)> {
    vec![
        ("node.name".into(), node_name.into()),
        ("node.description".into(), description.into()),
        ("media.class".into(), "Stream/Output/Audio".into()),
        ("node.autoconnect".into(), "false".into()),
        ("node.dont-reconnect".into(), "true".into()),
        ("object.linger".into(), "false".into()),
        (OMAMIX_OWNED_KEY.into(), "true".into()),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn get<'a>(props: &'a [(&'static str, &'static str)], key: &str) -> Option<&'a str> {
        props.iter().find(|(k, _)| *k == key).map(|(_, v)| *v)
    }

    #[test]
    fn mix_mic_is_an_audio_source_the_process_owns() {
        let props = mix_mic_properties();
        assert_eq!(get(&props, "media.class"), Some(MIX_MIC_MEDIA_CLASS));
        assert_eq!(get(&props, "node.name"), Some("omamix.mix-mic"));
        assert_eq!(get(&props, "node.description"), Some("Mix Mic"));
        assert_eq!(get(&props, "node.virtual"), Some("true"));
        assert_eq!(get(&props, "priority.session"), Some("1"));
        assert_eq!(get(&props, "priority.driver"), Some("1"));
        assert_eq!(
            get(&props, "priority.session")
                .unwrap()
                .parse::<i32>()
                .unwrap(),
            MIX_MIC_SESSION_PRIORITY
        );
        assert!(get(&props, "node.latency").is_none());
        assert_eq!(get(&props, "monitor.passthrough"), Some("true"));
        assert_eq!(get(&props, "node.dont-reconnect"), Some("true"));
        assert_eq!(get(&props, "node.autoconnect"), Some("false"));
        assert_eq!(get(&props, "object.linger"), Some("false"));
        assert_eq!(get(&props, OMAMIX_OWNED_KEY), Some("true"));
        assert_eq!(
            get(&props, "adapter.auto-port-config"),
            Some(ADAPTER_AUTO_PORT_CONFIG)
        );
        assert_eq!(
            get(&props, "node.param.PortConfig"),
            Some(MIX_MIC_PORT_CONFIG)
        );
        assert_eq!(get(&props, "node.param.Props"), Some(MIX_MIC_PROPS_PARAM));
        assert!(props.iter().all(|(key, _)| *key != "factory.name"));
        assert_eq!(CLOCK_PLAN, ClockPlan::SingleFilter);
        let filter = filter_properties();
        assert_ne!(filter, mix_mic_properties());
        assert_eq!(get(&filter, "node.name"), Some(FILTER_NODE_NAME));
        assert_eq!(get(&filter, "media.class"), Some(FILTER_MEDIA_CLASS));
        assert_eq!(get(&filter, OMAMIX_OWNED_KEY), Some("true"));
        assert_eq!(get(&filter, "object.linger"), Some("false"));
        assert_eq!(get(&filter, "priority.session"), Some("1"));
        assert_eq!(get(&filter, "node.autoconnect"), Some("false"));
        for bag in [&props, &filter] {
            assert!(bag.iter().all(|(key, _)| {
                *key != "node.driver" && *key != "node.want-driver" && *key != "node.latency"
            }));
        }
    }

    #[test]
    fn mix_mic_capture_latency_adds_chain_upstream_and_adapter() {
        assert_eq!(mix_mic_capture_latency(221, 0, 0), 221);
        assert_eq!(mix_mic_capture_latency(240, 0, 0), 240);
        assert_eq!(mix_mic_capture_latency(480, 0, 0), 480);
        assert_eq!(mix_mic_capture_latency(0, 0, 0), 0);
        assert_eq!(mix_mic_capture_latency(240, 32, 0), 272);
        assert_eq!(mix_mic_capture_latency(240, 0, 16), 256);
        assert_eq!(mix_mic_capture_latency(240, 32, 16), 288);
        assert_eq!(mix_mic_capture_latency(u32::MAX, 1, 0), u32::MAX);
        assert_eq!(mix_mic_capture_latency(u32::MAX, 0, 1), u32::MAX);
        assert_eq!(mix_mic_capture_latency(1, u32::MAX, 1), u32::MAX);
    }

    #[test]
    fn mix_mic_follows_the_graph_rate_and_quantum() {
        assert!(get(&mix_mic_properties(), "node.latency").is_none());
        assert!(get(&filter_properties(), "node.latency").is_none());
        assert!(MIX_MIC_PORT_CONFIG.contains("\"rate\":1"));
        assert!(!MIX_MIC_PORT_CONFIG.contains("48000"));
        assert!(!MIX_MIC_PORT_CONFIG.contains("44100"));
        assert!(!MIX_MIC_PORT_CONFIG.contains("96000"));
        assert!(MIX_MIC_PORT_CONFIG.contains("\"FL\""));
        assert!(MIX_MIC_PORT_CONFIG.contains("\"FR\""));
        assert!(MIX_MIC_PORT_CONFIG.contains("\"channels\":2"));
    }

    #[test]
    fn contract_bags_include_every_core_owned_key() {
        use omamix_core::graph::{Scene, Strip, owned_output_properties};
        use omamix_core::route::SourceKind;

        let mut scene = Scene::empty("t");
        scene.strips.push(Strip::new(
            1,
            "mic",
            SourceKind::CaptureDevice {
                node_name: "ExampleMic".into(),
            },
        ));
        scene.strips[0].monitor_headphones = true;
        scene.master.monitor_mix = true;

        for output in scene.owned_outputs() {
            let core = owned_output_properties(&output);
            let contract = contract_bag(&output);
            for (key, value) in core {
                let found = contract.iter().find(|(k, _)| k == key);
                assert_eq!(found.map(|(_, v)| v.as_str()), Some(value), "{key}");
            }
        }
    }

    fn contract_bag(output: &omamix_core::graph::OwnedOutput) -> Vec<(String, String)> {
        use omamix_core::graph::OwnedRole;
        match output.role {
            OwnedRole::MixMic => mix_mic_properties()
                .into_iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            OwnedRole::HeadphoneSend(_) => headphone_send_properties("omamix.headphone.1"),
            OwnedRole::MonitorFinalMix => monitor_mix_properties("omamix.monitor"),
            OwnedRole::DesktopSink => desktop_sink_properties()
                .into_iter()
                .map(|(key, value)| (key.to_string(), value.to_string()))
                .collect(),
            OwnedRole::MixMinus => mix_minus_properties()
                .into_iter()
                .map(|(key, value)| (key.to_string(), value.to_string()))
                .collect(),
        }
    }

    #[test]
    fn desktop_sink_properties_match_the_route_contract() {
        let props = desktop_sink_properties();
        let get = |key: &str| props.iter().find(|(k, _)| *k == key).map(|(_, v)| *v);
        assert_eq!(
            get("node.name"),
            Some(omamix_core::desktop_route::DESKTOP_NODE_NAME)
        );
        assert_eq!(get("node.description"), Some("omamix Desktop"));
        assert_eq!(get("media.class"), Some("Audio/Sink/Virtual"));
        assert_eq!(get("node.virtual"), Some("true"));
        assert_eq!(get("priority.session"), Some("1"));
        assert_eq!(get("priority.driver"), Some("1"));
        assert_eq!(get("object.linger"), Some("false"));
        assert_eq!(get("node.autoconnect"), Some("false"));
        assert_eq!(get("node.dont-reconnect"), Some("true"));
        assert_eq!(get("omamix.owned"), Some("true"));
        assert_eq!(get("monitor.passthrough"), Some("true"));
        assert_eq!(
            get("adapter.auto-port-config"),
            Some(ADAPTER_AUTO_PORT_CONFIG)
        );
        assert_eq!(get("node.param.PortConfig"), Some(MIX_MIC_PORT_CONFIG));
        assert!(ADAPTER_AUTO_PORT_CONFIG.contains("\"monitor\":true"));
        assert!(MIX_MIC_PORT_CONFIG.contains("\"direction\":\"Input\""));
        assert!(MIX_MIC_PORT_CONFIG.contains("\"FL\""));
        assert!(MIX_MIC_PORT_CONFIG.contains("\"FR\""));
        assert!(props.iter().all(|(key, _)| *key != "target.object"));
        assert!(props.iter().all(|(key, _)| !key.starts_with("default")));
        assert!(props.iter().all(|(key, _)| *key != "media.role"));
        assert!(props.iter().all(|(key, _)| *key != "audio.channels"));
        assert!(props.iter().all(|(key, _)| *key != "node.param.Props"));
    }

    #[test]
    fn app_capture_does_not_steal_playback_or_monitor_a_sink() {
        let props = app_capture_properties("omamix.capture.mpv");
        let keys: Vec<_> = props.iter().map(|(k, _)| k.as_str()).collect();
        assert!(keys.contains(&"node.passive"));
        assert!(keys.contains(&"node.dont-reconnect"));
        assert!(!keys.contains(&"stream.capture.sink"));
        assert!(!keys.contains(&"target.object"));
        assert!(keys.contains(&"object.linger"));
        assert!(keys.contains(&OMAMIX_OWNED_KEY));
        assert_eq!(
            props
                .iter()
                .find(|(k, _)| k == "node.autoconnect")
                .map(|(_, v)| v.as_str()),
            Some("false")
        );
    }

    #[test]
    fn playback_taps_are_individual_streams_with_linger_off() {
        let props = app_capture_properties("omamix.capture.firefox");
        assert!(
            props
                .iter()
                .all(|(key, _)| key != "stream.capture.sink" && key != "target.object")
        );
        assert!(
            props
                .iter()
                .any(|(key, value)| key == "object.linger" && value == "false")
        );
        assert!(
            props
                .iter()
                .any(|(key, value)| key == OMAMIX_OWNED_KEY && value == "true")
        );
    }

    #[test]
    fn priority_one_loses_to_a_higher_candidate_and_an_empty_list_selects_mix_mic() {
        assert!(!mix_mic_selected_as_default(&[1000]));
        assert!(!mix_mic_selected_as_default(&[2]));
        assert!(mix_mic_selected_as_default(&[]));
    }

    #[test]
    fn filter_headphones_and_monitor_are_owned() {
        assert!(
            filter_properties()
                .iter()
                .any(|(key, value)| *key == OMAMIX_OWNED_KEY && *value == "true")
        );
        for props in [
            headphone_send_properties("omamix.headphone.1"),
            monitor_mix_properties("omamix.monitor"),
        ] {
            assert!(
                props
                    .iter()
                    .any(|(key, value)| key == OMAMIX_OWNED_KEY && value == "true")
            );
            assert!(
                props
                    .iter()
                    .any(|(key, value)| key == "object.linger" && value == "false")
            );
        }
    }

    #[test]
    fn mix_minus_properties_match_the_contract() {
        let props = mix_minus_properties();
        assert_eq!(get(&props, "node.name"), Some("omamix.mix-minus"));
        assert_eq!(get(&props, "node.description"), Some("Mix Minus"));
        assert_eq!(get(&props, "media.class"), Some("Audio/Source/Virtual"));
        assert_eq!(get(&props, "node.virtual"), Some("true"));
        assert_eq!(get(&props, "priority.session"), Some("1"));
        assert_eq!(get(&props, "priority.driver"), Some("1"));
        assert_eq!(get(&props, "object.linger"), Some("false"));
        assert_eq!(get(&props, "node.autoconnect"), Some("false"));
        assert_eq!(get(&props, "node.dont-reconnect"), Some("true"));
        assert_eq!(get(&props, OMAMIX_OWNED_KEY), Some("true"));
        assert_eq!(
            get(&props, "node.param.PortConfig"),
            Some(MIX_MIC_PORT_CONFIG)
        );
        assert_eq!(get(&props, "audio.channels"), Some("2"));
        assert_eq!(get(&props, "audio.position"), Some("FL,FR"));
        assert!(props.iter().all(|(key, _)| {
            *key != "target.object" && !key.starts_with("default.") && *key != "factory.name"
        }));
        assert!(omamix_core::graph::cue_node_is_ours("omamix.mix-minus"));
        let sink = omamix_core::route::CatalogNode {
            node_name: "omamix.mix-minus".into(),
            description: "Mix Minus".into(),
            media_class: "Audio/Sink".into(),
            application_name: String::new(),
            binary: String::new(),
            client_id: None,
            pid: None,
            omamix_owned: false,
            form_factor: String::new(),
            device_id: String::new(),
            bus: String::new(),
            bluez_profile: String::new(),
        };
        let speakers = omamix_core::route::CatalogNode {
            node_name: "speakers".into(),
            description: "Speakers".into(),
            media_class: "Audio/Sink".into(),
            application_name: String::new(),
            binary: String::new(),
            client_id: None,
            pid: None,
            omamix_owned: false,
            form_factor: String::new(),
            device_id: String::new(),
            bus: String::new(),
            bluez_profile: String::new(),
        };
        let listed = omamix_core::route::listed_sinks(&[sink, speakers], None);
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].node_name, "speakers");
    }
}
