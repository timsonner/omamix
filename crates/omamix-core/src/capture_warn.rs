#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WarnNode {
    pub id: u32,
    pub node_name: String,
    pub media_class: String,
    pub binary: String,
    pub application_name: String,
    pub client_id: Option<u32>,
    pub capture_sink: bool,
    pub target_object: String,
    pub owned: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WarnPort {
    pub node_id: u32,
    pub port_id: u32,
    pub name: String,
    pub direction: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WarnLink {
    pub output_node: u32,
    pub output_port: u32,
    pub input_node: u32,
    pub input_port: u32,
}

pub struct WarnGraph<'a> {
    pub nodes: &'a [WarnNode],
    pub ports: &'a [WarnPort],
    pub links: &'a [WarnLink],
    pub mix_mic: Option<u32>,
    pub listen_sink: Option<u32>,
    pub listen_name: &'a str,
    pub carry_sinks: &'a [u32],
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum AppKey {
    Binary(String),
    Name(String),
    Client(u32),
}

pub fn double_captures(graph: &WarnGraph<'_>) -> Vec<String> {
    let Some(mix) = graph.mix_mic else {
        return Vec::new();
    };
    let mut hits = Vec::new();
    for node in graph.nodes {
        if node.owned || !is_capture(node) {
            continue;
        }
        if !on_carried_output(graph, node) {
            continue;
        }
        let Some(key) = app_key(node) else {
            continue;
        };
        if !mix_consumer_matches(graph, mix, &key) {
            continue;
        }
        let label = app_label(node);
        if !label.is_empty() && !hits.contains(&label) {
            hits.push(label);
        }
    }
    hits.sort();
    hits
}

fn is_capture(node: &WarnNode) -> bool {
    node.media_class == "Stream/Input/Audio"
}

fn app_key(node: &WarnNode) -> Option<AppKey> {
    if !node.binary.is_empty() {
        return Some(AppKey::Binary(node.binary.clone()));
    }
    if !node.application_name.is_empty() {
        return Some(AppKey::Name(node.application_name.clone()));
    }
    node.client_id.map(AppKey::Client)
}

fn app_label(node: &WarnNode) -> String {
    if !node.application_name.is_empty() {
        node.application_name.clone()
    } else if !node.binary.is_empty() {
        node.binary.clone()
    } else if let Some(id) = node.client_id {
        id.to_string()
    } else {
        String::new()
    }
}

fn mix_consumer_matches(graph: &WarnGraph<'_>, mix: u32, key: &AppKey) -> bool {
    for link in graph.links {
        if link.output_node != mix {
            continue;
        }
        let Some(node) = graph.nodes.iter().find(|node| node.id == link.input_node) else {
            continue;
        };
        if node.owned {
            continue;
        }
        if app_key(node).as_ref() == Some(key) {
            return true;
        }
    }
    false
}

fn on_carried_output(graph: &WarnGraph<'_>, node: &WarnNode) -> bool {
    if node.capture_sink && target_is_carried(graph, &node.target_object) {
        return true;
    }
    monitor_link(graph, node.id)
}

fn target_is_carried(graph: &WarnGraph<'_>, target: &str) -> bool {
    if target.is_empty() {
        return false;
    }
    if !graph.listen_name.is_empty() && target == graph.listen_name {
        return true;
    }
    graph.nodes.iter().any(|node| {
        (Some(node.id) == graph.listen_sink || graph.carry_sinks.contains(&node.id))
            && node.node_name == target
    })
}

fn monitor_link(graph: &WarnGraph<'_>, capture: u32) -> bool {
    for link in graph.links {
        if link.input_node != capture {
            continue;
        }
        if !sink_carries(graph, link.output_node) {
            continue;
        }
        if link.output_port == 0 {
            continue;
        }
        if port_is_monitor(graph, link.output_node, link.output_port) {
            return true;
        }
    }
    false
}

fn sink_carries(graph: &WarnGraph<'_>, id: u32) -> bool {
    Some(id) == graph.listen_sink || graph.carry_sinks.contains(&id)
}

fn port_is_monitor(graph: &WarnGraph<'_>, node: u32, port: u32) -> bool {
    graph.ports.iter().any(|item| {
        item.node_id == node
            && item.port_id == port
            && is_output(&item.direction)
            && item.name.to_ascii_lowercase().contains("monitor")
    })
}

fn is_output(direction: &str) -> bool {
    let direction = direction.to_ascii_lowercase();
    direction == "out" || direction == "output"
}

pub fn parse_node_rate(text: &str) -> u32 {
    let text = text.trim();
    if text.is_empty() {
        return 0;
    }
    if let Some((num, den)) = text.split_once('/') {
        return rate_fraction(num.trim(), den.trim());
    }
    audio_rate(text.parse().unwrap_or(0))
}

fn rate_fraction(num: &str, den: &str) -> u32 {
    let num: u32 = num.parse().unwrap_or(0);
    let den: u32 = den.parse().unwrap_or(0);
    if num == 1 {
        return audio_rate(den);
    }
    if den <= 1 {
        return audio_rate(num);
    }
    let from_den = audio_rate(den);
    if from_den != 0 {
        from_den
    } else {
        audio_rate(num)
    }
}

fn audio_rate(rate: u32) -> u32 {
    if (8_000..384_000).contains(&rate) {
        rate
    } else {
        0
    }
}

pub fn peer_rate_line(peer: u32, graph: u32) -> String {
    if peer == 0 {
        return String::new();
    }
    let peer_text = rate_text(peer);
    if graph != 0 && graph != peer {
        format!("{peer_text} peer, mix is {}", rate_text(graph))
    } else {
        format!("{peer_text} peer")
    }
}

fn rate_text(rate: u32) -> String {
    match rate {
        44_100 => "44.1 kHz".to_string(),
        48_000 => "48 kHz".to_string(),
        88_200 => "88.2 kHz".to_string(),
        96_000 => "96 kHz".to_string(),
        other => format!("{other} Hz"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(
        id: u32,
        class: &str,
        binary: &str,
        name: &str,
        client: Option<u32>,
        capture: bool,
        target: &str,
    ) -> WarnNode {
        WarnNode {
            id,
            node_name: String::new(),
            media_class: class.into(),
            binary: binary.into(),
            application_name: name.into(),
            client_id: client,
            capture_sink: capture,
            target_object: target.into(),
            owned: false,
        }
    }

    fn sink(id: u32, name: &str) -> WarnNode {
        let mut node = node(id, "Audio/Sink", "", "", None, false, "");
        node.node_name = name.into();
        node
    }

    #[test]
    fn double_capture_matches_binary_on_an_arbitrary_sink() {
        let listen = sink(7, "room-out");
        let mic = node(3, "Audio/Source/Virtual", "", "", None, false, "");
        let desk = node(
            11,
            "Stream/Input/Audio",
            "recorder",
            "Recorder",
            Some(4),
            true,
            "room-out",
        );
        let mic_in = node(
            12,
            "Stream/Input/Audio",
            "recorder",
            "Recorder",
            Some(4),
            false,
            "",
        );
        let nodes = [listen, mic, desk, mic_in];
        let links = [WarnLink {
            output_node: 3,
            output_port: 1,
            input_node: 12,
            input_port: 1,
        }];
        let carry = [7_u32];
        let hits = double_captures(&WarnGraph {
            nodes: &nodes,
            ports: &[],
            links: &links,
            mix_mic: Some(3),
            listen_sink: Some(7),
            listen_name: "room-out",
            carry_sinks: &carry,
        });
        assert_eq!(hits, vec!["Recorder".to_string()]);
    }

    #[test]
    fn different_binaries_and_empty_properties_do_not_warn() {
        let listen = sink(7, "room-out");
        let mic = node(3, "Audio/Source/Virtual", "", "", None, false, "");
        let desk = node(
            11,
            "Stream/Input/Audio",
            "recorder",
            "Same",
            Some(4),
            true,
            "room-out",
        );
        let other = node(
            12,
            "Stream/Input/Audio",
            "other-bin",
            "Same",
            Some(4),
            false,
            "",
        );
        let nodes = [listen.clone(), mic.clone(), desk, other];
        let links = [WarnLink {
            output_node: 3,
            output_port: 1,
            input_node: 12,
            input_port: 1,
        }];
        let carry = [7_u32];
        let hits = double_captures(&WarnGraph {
            nodes: &nodes,
            ports: &[],
            links: &links,
            mix_mic: Some(3),
            listen_sink: Some(7),
            listen_name: "room-out",
            carry_sinks: &carry,
        });
        assert!(hits.is_empty(), "{hits:?}");

        let blank_desk = node(11, "Stream/Input/Audio", "", "", None, true, "room-out");
        let blank_mic = node(12, "Stream/Input/Audio", "", "", None, false, "");
        let nodes = [listen, mic, blank_desk, blank_mic];
        let hits = double_captures(&WarnGraph {
            nodes: &nodes,
            ports: &[],
            links: &links,
            mix_mic: Some(3),
            listen_sink: Some(7),
            listen_name: "room-out",
            carry_sinks: &carry,
        });
        assert!(hits.is_empty(), "{hits:?}");
    }

    #[test]
    fn monitor_link_and_name_fallback_warn_without_a_brand() {
        let listen = sink(9, "sink-b");
        let mic = node(2, "Audio/Source/Virtual", "", "", None, false, "");
        let desk = node(21, "Stream/Input/Audio", "", "Desk", Some(8), false, "");
        let mic_in = node(22, "Stream/Input/Audio", "", "Desk", Some(8), false, "");
        let nodes = [listen, mic, desk, mic_in];
        let ports = [WarnPort {
            node_id: 9,
            port_id: 4,
            name: "monitor_FL".into(),
            direction: "out".into(),
        }];
        let links = [
            WarnLink {
                output_node: 9,
                output_port: 4,
                input_node: 21,
                input_port: 1,
            },
            WarnLink {
                output_node: 2,
                output_port: 1,
                input_node: 22,
                input_port: 1,
            },
        ];
        let carry = [9_u32];
        let hits = double_captures(&WarnGraph {
            nodes: &nodes,
            ports: &ports,
            links: &links,
            mix_mic: Some(2),
            listen_sink: Some(9),
            listen_name: "sink-b",
            carry_sinks: &carry,
        });
        assert_eq!(hits, vec!["Desk".to_string()]);
    }

    #[test]
    fn capture_sink_flag_is_required_when_there_is_no_monitor_link() {
        let listen = sink(7, "room-out");
        let mic = node(3, "Audio/Source/Virtual", "", "", None, false, "");
        let desk = node(
            11,
            "Stream/Input/Audio",
            "recorder",
            "Recorder",
            Some(4),
            false,
            "room-out",
        );
        let mic_in = node(
            12,
            "Stream/Input/Audio",
            "recorder",
            "Recorder",
            Some(4),
            false,
            "",
        );
        let nodes = [listen, mic, desk, mic_in];
        let links = [WarnLink {
            output_node: 3,
            output_port: 1,
            input_node: 12,
            input_port: 1,
        }];
        let carry = [7_u32];
        let hits = double_captures(&WarnGraph {
            nodes: &nodes,
            ports: &[],
            links: &links,
            mix_mic: Some(3),
            listen_sink: Some(7),
            listen_name: "room-out",
            carry_sinks: &carry,
        });
        assert!(hits.is_empty(), "{hits:?}");
    }

    #[test]
    fn node_rate_parses_fractions_and_peer_text() {
        assert_eq!(parse_node_rate("1/44100"), 44_100);
        assert_eq!(parse_node_rate("48000/1"), 48_000);
        assert_eq!(parse_node_rate("48000"), 48_000);
        assert_eq!(parse_node_rate(""), 0);
        assert_eq!(parse_node_rate("1/1"), 0);
        assert_eq!(
            peer_rate_line(44_100, 48_000),
            "44.1 kHz peer, mix is 48 kHz"
        );
        assert_eq!(peer_rate_line(48_000, 48_000), "48 kHz peer");
        assert!(peer_rate_line(0, 48_000).is_empty());
    }
}
