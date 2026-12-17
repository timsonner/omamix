//! Rules that add an application strip when a matching app is playing.
//!
//! A rule never edits a strip that is already in the scene. Matching is the
//! whole string, ignoring case. An empty matcher is not tested, and a rule
//! with no matcher matches nothing.

use std::collections::{BTreeMap, BTreeSet};

use crate::graph::{Scene, Strip};
use crate::params::STRIP_SLOT_COUNT;
use crate::route::{ListedKind, ListedNode, RouteKey, SourceKind};

/// One saved rule. Empty matcher strings are not tested.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AutoRouteRule {
    pub application_name: String,
    pub binary: String,
    pub node_name: String,
    pub strip_name: String,
    pub route_to_omamix: bool,
    pub enabled: bool,
}

impl AutoRouteRule {
    /// The rule the Always route checkbox writes for one app.
    pub fn for_app(application_name: impl Into<String>, binary: impl Into<String>) -> Self {
        Self {
            application_name: application_name.into(),
            binary: binary.into(),
            node_name: String::new(),
            strip_name: String::new(),
            route_to_omamix: true,
            enabled: true,
        }
    }

    /// True when at least one matcher is non-blank after trimming.
    pub fn is_valid(&self) -> bool {
        !self.application_name.trim().is_empty()
            || !self.binary.trim().is_empty()
            || !self.node_name.trim().is_empty()
    }

    /// App nodes only. Every non-blank matcher must equal the node.
    ///
    /// Comparison is the whole string after Unicode lowercasing. A blank
    /// matcher is skipped. A rule with no matcher matches nothing.
    pub fn matches_node(&self, node: &ListedNode) -> bool {
        if !self.is_valid() || node.kind != ListedKind::App {
            return false;
        }
        field_matches(&self.application_name, &node.application_name)
            && field_matches(&self.binary, &node.binary)
            && field_matches(&self.node_name, &node.node_name)
    }

    /// Both app matchers equal the key, ignoring case, and `node_name` is blank.
    pub fn is_exact_for(&self, application_name: &str, binary: &str) -> bool {
        self.node_name.trim().is_empty()
            && !self.application_name.trim().is_empty()
            && !self.binary.trim().is_empty()
            && eq_ignore_case(&self.application_name, application_name)
            && eq_ignore_case(&self.binary, binary)
    }
}

/// Apps this process already handled, so a later refresh does not fight the user.
///
/// Keys are the lowercased `(application.name, binary)` pair.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AutoRouteMemory {
    pub created: BTreeSet<(String, String)>,
    pub dismissed: BTreeSet<(String, String)>,
}

impl AutoRouteMemory {
    /// Drop every remembered app. Replacing the scene does this.
    pub fn clear(&mut self) {
        self.created.clear();
        self.dismissed.clear();
    }
}

/// Add strips for live apps that match `scene.auto_route`.
///
/// Returns the ids of strips created on this call, in creation order.
/// An existing strip is never changed. A live app that already has a
/// strip is remembered, so deleting that strip while the app is still
/// playing does not bring it back. The same inputs a second time
/// return an empty list.
pub fn apply(scene: &mut Scene, live: &[ListedNode], memory: &mut AutoRouteMemory) -> Vec<u64> {
    normalize_memory(memory);
    let apps = live_apps(live);
    let live_keys: BTreeSet<(String, String)> = apps.iter().map(|app| app.key.clone()).collect();
    memory.created.retain(|key| live_keys.contains(key));
    memory.dismissed.retain(|key| live_keys.contains(key));

    let mut created_ids = Vec::new();
    for app in apps {
        if scene_has_app(scene, app.application_name, app.binary) {
            memory.dismissed.remove(&app.key);
            memory.created.insert(app.key);
            continue;
        }
        if memory.dismissed.contains(&app.key) {
            continue;
        }
        if memory.created.contains(&app.key) {
            memory.dismissed.insert(app.key.clone());
            memory.created.remove(&app.key);
            continue;
        }
        let Some((route_to_omamix, strip_name)) = winning_rule(scene, &app) else {
            continue;
        };
        if scene.strips.len() >= STRIP_SLOT_COUNT {
            continue;
        }
        let id = next_strip_id(scene);
        let mut strip = Strip::new(
            id,
            strip_label(&strip_name, app.application_name),
            SourceKind::Application(RouteKey::new(app.application_name, app.binary)),
        );
        strip.route_to_omamix = route_to_omamix;
        scene.strips.push(strip);
        memory.created.insert(app.key);
        created_ids.push(id);
    }
    created_ids
}

struct LiveApp<'a> {
    key: (String, String),
    application_name: &'a str,
    binary: &'a str,
    nodes: Vec<&'a ListedNode>,
}

fn live_apps(live: &[ListedNode]) -> Vec<LiveApp<'_>> {
    let mut grouped: BTreeMap<(String, String), LiveApp<'_>> = BTreeMap::new();
    for node in live {
        if node.kind != ListedKind::App
            || node.application_name.is_empty()
            || node.binary.is_empty()
        {
            continue;
        }
        let key = identity_key(&node.application_name, &node.binary);
        if let Some(app) = grouped.get_mut(&key) {
            app.nodes.push(node);
        } else {
            grouped.insert(
                key.clone(),
                LiveApp {
                    key,
                    application_name: node.application_name.as_str(),
                    binary: node.binary.as_str(),
                    nodes: vec![node],
                },
            );
        }
    }
    grouped.into_values().collect()
}

fn winning_rule(scene: &Scene, app: &LiveApp<'_>) -> Option<(bool, String)> {
    scene
        .auto_route
        .iter()
        .find(|rule| {
            rule.enabled && rule.is_valid() && app.nodes.iter().any(|node| rule.matches_node(node))
        })
        .map(|rule| (rule.route_to_omamix, rule.strip_name.clone()))
}

pub fn rule_matches_app(
    scene: &Scene,
    live: &[ListedNode],
    application_name: &str,
    binary: &str,
) -> bool {
    let key = identity_key(application_name, binary);
    let apps = live_apps(live);
    let Some(app) = apps.iter().find(|app| app.key == key) else {
        return false;
    };
    winning_rule(scene, app).is_some()
}

pub(crate) fn identity_key(application_name: &str, binary: &str) -> (String, String) {
    (application_name.to_lowercase(), binary.to_lowercase())
}

fn normalize_memory(memory: &mut AutoRouteMemory) {
    memory.created = memory
        .created
        .iter()
        .map(|(name, binary)| identity_key(name, binary))
        .collect();
    memory.dismissed = memory
        .dismissed
        .iter()
        .map(|(name, binary)| identity_key(name, binary))
        .collect();
}

pub(crate) fn scene_has_app(scene: &Scene, application_name: &str, binary: &str) -> bool {
    let want = identity_key(application_name, binary);
    scene.strips.iter().any(|strip| match &strip.source {
        SourceKind::Application(key) => {
            !key.application_name.is_empty()
                && !key.binary.is_empty()
                && identity_key(&key.application_name, &key.binary) == want
        }
        _ => false,
    })
}

fn next_strip_id(scene: &Scene) -> u64 {
    scene
        .strips
        .iter()
        .map(|strip| strip.id.0)
        .max()
        .unwrap_or(0)
        .saturating_add(1)
}

fn strip_label(strip_name: &str, application_name: &str) -> String {
    let trimmed = strip_name.trim();
    if trimmed.is_empty() {
        application_name.to_string()
    } else {
        trimmed.to_string()
    }
}

fn field_matches(matcher: &str, value: &str) -> bool {
    if matcher.trim().is_empty() {
        return true;
    }
    eq_ignore_case(matcher, value)
}

fn eq_ignore_case(left: &str, right: &str) -> bool {
    left.to_lowercase() == right.to_lowercase()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::route::RouteKey;

    fn node(kind: ListedKind, name: &str, binary: &str, node_name: &str) -> ListedNode {
        ListedNode {
            kind,
            node_name: node_name.to_string(),
            description: String::new(),
            application_name: name.to_string(),
            binary: binary.to_string(),
            form_factor: String::new(),
            device_id: String::new(),
            bus: String::new(),
            bluez_profile: String::new(),
        }
    }

    fn app(name: &str, binary: &str, node_name: &str) -> ListedNode {
        node(ListedKind::App, name, binary, node_name)
    }

    fn rule() -> AutoRouteRule {
        AutoRouteRule {
            application_name: String::new(),
            binary: String::new(),
            node_name: String::new(),
            strip_name: String::new(),
            route_to_omamix: true,
            enabled: true,
        }
    }

    fn with_binary(binary: &str) -> AutoRouteRule {
        let mut rule = rule();
        rule.binary = binary.to_string();
        rule
    }

    #[test]
    fn matchers_are_case_insensitive_whole_strings_anded_together() {
        let player = app("Player", "Player-Bin", "Out-A");
        let mut binary_only = rule();
        binary_only.binary = "player-bin".into();
        assert!(binary_only.matches_node(&player));
        let mut name_only = rule();
        name_only.application_name = "player".into();
        assert!(name_only.matches_node(&player));
        let mut node_only = rule();
        node_only.node_name = "out-a".into();
        assert!(node_only.matches_node(&player));

        let mut both = rule();
        both.application_name = "PLAYER".into();
        both.binary = "player-bin".into();
        assert!(both.matches_node(&player));
        both.binary = "other-bin".into();
        assert!(!both.matches_node(&player));

        let mut three = rule();
        three.application_name = "player".into();
        three.binary = "player-bin".into();
        three.node_name = "out-a".into();
        assert!(three.matches_node(&player));
        three.node_name = "out-b".into();
        assert!(!three.matches_node(&player));

        let mut spaced = rule();
        spaced.application_name = "   ".into();
        spaced.binary = "\t".into();
        spaced.node_name = "out-a".into();
        assert!(spaced.is_valid());
        assert!(spaced.matches_node(&player));

        let mut prefix = rule();
        prefix.binary = "play".into();
        assert!(!prefix.matches_node(&app("player", "player", "out")));
        prefix.binary = "player ".into();
        assert!(!prefix.matches_node(&app("player", "player", "out")));

        let mut letters = rule();
        letters.application_name = "müzik".into();
        assert!(letters.matches_node(&app("Müzik", "player-bin", "out")));

        let device = node(ListedKind::Device, "Player", "Player-Bin", "Out-A");
        assert!(!binary_only.matches_node(&device));
        assert!(!name_only.matches_node(&device));
        assert!(!node_only.matches_node(&device));
    }

    #[test]
    fn a_rule_with_no_matcher_is_invalid_and_matches_nothing() {
        let player = app("player", "player-bin", "out");
        assert!(!rule().is_valid());
        assert!(!rule().matches_node(&player));
        let mut blank = rule();
        blank.application_name = " ".into();
        blank.binary = "\n".into();
        blank.node_name = "\t".into();
        blank.strip_name = "orphan".into();
        assert!(!blank.is_valid());
        assert!(!blank.matches_node(&player));
        let mut scene = Scene::empty("desk");
        scene.auto_route.push(blank);
        let mut memory = AutoRouteMemory::default();
        assert!(apply(&mut scene, &[player], &mut memory).is_empty());
        assert!(scene.strips.is_empty());
    }

    #[test]
    fn the_first_enabled_matching_rule_wins() {
        let live = [app("Player", "player-bin", "out")];
        let mut broad = with_binary("player-bin");
        broad.strip_name = "broad".into();
        broad.route_to_omamix = false;
        let mut narrow = AutoRouteRule::for_app("player", "player-bin");
        narrow.strip_name = "narrow".into();
        narrow.route_to_omamix = true;
        let mut scene = Scene::empty("desk");
        scene.auto_route.push(broad);
        scene.auto_route.push(narrow);
        let ids = apply(&mut scene, &live, &mut AutoRouteMemory::default());
        assert_eq!(ids, vec![1]);
        assert_eq!(scene.strips[0].name, "broad");
        assert!(!scene.strips[0].route_to_omamix);

        let mut first = with_binary("player-bin");
        first.enabled = false;
        first.strip_name = "off".into();
        first.route_to_omamix = false;
        let mut second = AutoRouteRule::for_app("Player", "player-bin");
        second.strip_name = "on".into();
        second.route_to_omamix = true;
        let mut scene = Scene::empty("desk");
        scene.auto_route.push(first);
        scene.auto_route.push(second);
        apply(&mut scene, &live, &mut AutoRouteMemory::default());
        assert_eq!(scene.strips[0].name, "on");
        assert!(scene.strips[0].route_to_omamix);

        let mut unnamed = AutoRouteRule::for_app("player", "player-bin");
        unnamed.strip_name = "   ".into();
        let mut scene = Scene::empty("desk");
        scene.auto_route.push(unnamed);
        apply(&mut scene, &live, &mut AutoRouteMemory::default());
        assert_eq!(scene.strips[0].name, "Player");
    }

    #[test]
    fn a_created_strip_uses_the_observed_key_and_the_next_id() {
        let live = [app("Player", "Player-Bin", "out")];
        let mut rule = AutoRouteRule::for_app("player", "player-bin");
        rule.route_to_omamix = false;
        rule.strip_name = "desk".into();
        let mut scene = Scene::empty("desk");
        scene.auto_route.push(rule.clone());
        let ids = apply(&mut scene, &live, &mut AutoRouteMemory::default());
        assert_eq!(ids, vec![1]);
        let mut expected = Strip::new(
            1,
            "desk",
            SourceKind::Application(RouteKey::new("Player", "Player-Bin")),
        );
        expected.route_to_omamix = false;
        assert_eq!(scene.strips[0], expected);

        scene.strips.clear();
        scene
            .strips
            .push(Strip::new(7, "mic", SourceKind::DefaultSource));
        let ids = apply(&mut scene, &live, &mut AutoRouteMemory::default());
        assert_eq!(ids, vec![8]);
        assert_eq!(scene.strips[1].id.0, 8);
        assert!(matches!(
            &scene.strips[1].source,
            SourceKind::Application(key)
                if key.application_name == "Player" && key.binary == "Player-Bin"
        ));
    }

    #[test]
    fn a_second_apply_with_the_same_input_changes_nothing() {
        let live = [app("player", "player-bin", "out")];
        let mut scene = Scene::empty("desk");
        scene
            .auto_route
            .push(AutoRouteRule::for_app("player", "player-bin"));
        let mut memory = AutoRouteMemory::default();
        assert_eq!(apply(&mut scene, &live, &mut memory), vec![1]);
        let snapshot = scene.clone();
        assert!(apply(&mut scene, &live, &mut memory).is_empty());
        assert_eq!(scene, snapshot);
        assert!(apply(&mut scene, &live, &mut memory).is_empty());
        assert_eq!(scene, snapshot);
    }

    #[test]
    fn an_existing_strip_is_not_edited() {
        let live = [app("Player", "player-bin", "out")];
        let mut rule = AutoRouteRule::for_app("player", "player-bin");
        rule.route_to_omamix = true;
        rule.strip_name = "renamed".into();

        let cases = [
            (false, false, false, true),
            (true, false, false, true),
            (false, true, false, true),
            (false, false, true, false),
        ];
        for (mute, solo, route, enabled) in cases {
            let mut scene = Scene::empty("desk");
            scene.auto_route.push(rule.clone());
            let mut strip = Strip::new(
                4,
                "kept",
                SourceKind::Application(RouteKey::new("Player", "player-bin")),
            );
            strip.mute = mute;
            strip.solo = solo;
            strip.route_to_omamix = route;
            strip.enabled = enabled;
            strip.fader_db = -6.0;
            scene.strips.push(strip);
            let before = scene.clone();
            assert!(apply(&mut scene, &live, &mut AutoRouteMemory::default()).is_empty());
            assert_eq!(scene, before);
        }

        let mut scene = Scene::empty("desk");
        scene.auto_route.push(rule);
        let mut key = RouteKey::new("Player", "player-bin");
        key.media_name = "tab-1".into();
        let mut strip = Strip::new(3, "tab", SourceKind::Application(key));
        strip.route_to_omamix = false;
        scene.strips.push(strip);
        let before = scene.clone();
        assert!(apply(&mut scene, &live, &mut AutoRouteMemory::default()).is_empty());
        assert_eq!(scene, before);
    }

    #[test]
    fn turning_route_off_on_a_created_strip_stays_off() {
        let live = [app("player", "player-bin", "out")];
        let mut scene = Scene::empty("desk");
        scene
            .auto_route
            .push(AutoRouteRule::for_app("player", "player-bin"));
        let mut memory = AutoRouteMemory::default();
        apply(&mut scene, &live, &mut memory);
        assert!(scene.strips[0].route_to_omamix);
        scene.strips[0].route_to_omamix = false;
        let before = scene.clone();
        for _ in 0..4 {
            assert!(apply(&mut scene, &live, &mut memory).is_empty());
            assert_eq!(scene, before);
        }
    }

    #[test]
    fn a_removed_strip_stays_gone_until_the_app_leaves() {
        let player = app("Player", "player-bin", "out");
        let browser = app("Browser", "browser-bin", "bout");
        let mut scene = Scene::empty("desk");
        scene
            .auto_route
            .push(AutoRouteRule::for_app("player", "player-bin"));
        scene
            .auto_route
            .push(AutoRouteRule::for_app("browser", "browser-bin"));
        let mut memory = AutoRouteMemory::default();
        let live = [player.clone(), browser.clone()];
        let ids = apply(&mut scene, &live, &mut memory);
        assert_eq!(ids, vec![1, 2]);
        assert_eq!(scene.strips[0].name, "Browser");
        assert_eq!(scene.strips[1].name, "Player");

        scene.strips.retain(|strip| strip.name != "Player");
        for _ in 0..3 {
            assert!(apply(&mut scene, &live, &mut memory).is_empty());
            assert_eq!(scene.strips.len(), 1);
            assert_eq!(scene.strips[0].name, "Browser");
        }

        assert!(apply(&mut scene, std::slice::from_ref(&browser), &mut memory).is_empty());
        assert_eq!(scene.strips.len(), 1);
        let ids = apply(&mut scene, &live, &mut memory);
        assert_eq!(ids, vec![2]);
        assert_eq!(scene.strips.len(), 2);
        assert_eq!(scene.strips[0].name, "Browser");
        assert_eq!(scene.strips[1].name, "Player");
    }

    #[test]
    fn several_nodes_of_one_app_create_one_strip() {
        let live = [
            app("Player", "player-bin", "out-a"),
            app("Player", "player-bin", "out-b"),
        ];
        let mut scene = Scene::empty("desk");
        let mut named = rule();
        named.node_name = "OUT-B".into();
        scene.auto_route.push(named);
        let ids = apply(&mut scene, &live, &mut AutoRouteMemory::default());
        assert_eq!(ids, vec![1]);
        assert_eq!(scene.strips.len(), 1);
        assert!(matches!(
            &scene.strips[0].source,
            SourceKind::Application(key)
                if key.application_name == "Player" && key.binary == "player-bin"
        ));

        let mut scene = Scene::empty("desk");
        let mut missing = rule();
        missing.node_name = "out-c".into();
        scene.auto_route.push(missing);
        assert!(apply(&mut scene, &live, &mut AutoRouteMemory::default()).is_empty());

        let mut scene = Scene::empty("desk");
        scene.auto_route.push(with_binary("player-bin"));
        assert_eq!(
            apply(&mut scene, &live, &mut AutoRouteMemory::default()),
            vec![1]
        );
        assert_eq!(scene.strips.len(), 1);
    }

    #[test]
    fn nodes_missing_a_name_or_a_binary_are_ignored() {
        let live = [
            app("", "player-bin", "out"),
            app("Player", "", "out"),
            app("Player", "player-bin", "kept"),
        ];
        let mut scene = Scene::empty("desk");
        scene.auto_route.push(with_binary("player-bin"));
        let mut by_node = rule();
        by_node.node_name = "out".into();
        scene.auto_route.push(by_node);
        let ids = apply(&mut scene, &live, &mut AutoRouteMemory::default());
        assert_eq!(ids, vec![1]);
        assert_eq!(scene.strips.len(), 1);
        assert!(matches!(
            &scene.strips[0].source,
            SourceKind::Application(key) if key.application_name == "Player"
        ));

        let mut scene = Scene::empty("desk");
        scene.auto_route.push(with_binary("player-bin"));
        assert!(
            apply(
                &mut scene,
                &[app("", "player-bin", "out"), app("Player", "", "out")],
                &mut AutoRouteMemory::default()
            )
            .is_empty()
        );
    }

    #[test]
    fn the_strip_cap_defers_creation_until_a_slot_is_free() {
        let mut scene = Scene::empty("desk");
        for index in 0..STRIP_SLOT_COUNT {
            scene.strips.push(Strip::new(
                (index + 1) as u64,
                "mic",
                SourceKind::CaptureDevice {
                    node_name: format!("node-{index}"),
                },
            ));
        }
        scene
            .auto_route
            .push(AutoRouteRule::for_app("player", "player-bin"));
        let live = [app("player", "player-bin", "out")];
        let mut memory = AutoRouteMemory::default();
        assert!(apply(&mut scene, &live, &mut memory).is_empty());
        assert_eq!(scene.strips.len(), STRIP_SLOT_COUNT);
        assert!(memory.created.is_empty());
        assert!(memory.dismissed.is_empty());
        scene.strips.pop();
        let ids = apply(&mut scene, &live, &mut memory);
        assert_eq!(ids, vec![STRIP_SLOT_COUNT as u64]);
        assert_eq!(scene.strips.len(), STRIP_SLOT_COUNT);
        assert!(matches!(
            scene.strips.last().unwrap().source,
            SourceKind::Application(_)
        ));
    }

    #[test]
    fn two_apps_get_the_same_ids_in_either_input_order() {
        let browser = app("Browser", "browser-bin", "b");
        let player = app("player", "player-bin", "p");
        let mut rules = Scene::empty("desk");
        rules
            .auto_route
            .push(AutoRouteRule::for_app("player", "player-bin"));
        rules
            .auto_route
            .push(AutoRouteRule::for_app("browser", "browser-bin"));
        let mut first = rules.clone();
        let mut second = rules;
        let ids_a = apply(
            &mut first,
            &[browser.clone(), player.clone()],
            &mut AutoRouteMemory::default(),
        );
        let ids_b = apply(
            &mut second,
            &[player, browser],
            &mut AutoRouteMemory::default(),
        );
        assert_eq!(ids_a, vec![1, 2]);
        assert_eq!(ids_a, ids_b);
        assert_eq!(first.strips, second.strips);
        assert_eq!(first.strips[0].name, "Browser");
        assert_eq!(first.strips[1].name, "player");
    }

    #[test]
    fn clearing_memory_lets_a_dismissed_app_be_created_again() {
        let live = [app("player", "player-bin", "out")];
        let mut scene = Scene::empty("desk");
        scene
            .auto_route
            .push(AutoRouteRule::for_app("player", "player-bin"));
        let mut memory = AutoRouteMemory::default();
        apply(&mut scene, &live, &mut memory);
        scene.strips.clear();
        assert!(apply(&mut scene, &live, &mut memory).is_empty());
        assert!(scene.strips.is_empty());
        memory.clear();
        assert_eq!(apply(&mut scene, &live, &mut memory), vec![1]);
        assert_eq!(scene.strips.len(), 1);
    }

    fn app_strip(id: u64, name: &str, application_name: &str, binary: &str) -> Strip {
        Strip::new(
            id,
            name,
            SourceKind::Application(RouteKey::new(application_name, binary)),
        )
    }

    #[test]
    fn deleting_a_loaded_or_manual_strip_does_not_resurrect_it_while_live() {
        let player = app("Player", "player-bin", "out");
        let mut scene = Scene::empty("desk");
        scene
            .auto_route
            .push(AutoRouteRule::for_app("player", "player-bin"));
        scene
            .strips
            .push(app_strip(7, "kept", "Player", "player-bin"));
        let mut memory = AutoRouteMemory::default();
        let live = [player.clone()];
        assert!(apply(&mut scene, &live, &mut memory).is_empty());
        assert_eq!(scene.strips.len(), 1);
        assert!(
            memory
                .created
                .contains(&identity_key("Player", "player-bin"))
        );
        assert!(memory.dismissed.is_empty());

        scene.strips.clear();
        for _ in 0..3 {
            assert!(apply(&mut scene, &live, &mut memory).is_empty());
            assert!(scene.strips.is_empty());
        }
        assert!(
            memory
                .dismissed
                .contains(&identity_key("player", "player-bin"))
        );
        assert!(memory.created.is_empty());

        assert!(apply(&mut scene, &[], &mut memory).is_empty());
        assert!(memory.created.is_empty());
        assert!(memory.dismissed.is_empty());
        let ids = apply(&mut scene, &live, &mut memory);
        assert_eq!(ids, vec![1]);
        assert_eq!(scene.strips.len(), 1);

        let browser = app("Browser", "browser-bin", "bout");
        let mut scene = Scene::empty("desk");
        let mut memory = AutoRouteMemory::default();
        assert!(apply(&mut scene, std::slice::from_ref(&browser), &mut memory).is_empty());
        assert!(memory.created.is_empty());
        scene
            .strips
            .push(app_strip(4, "hand", "Browser", "browser-bin"));
        assert!(apply(&mut scene, std::slice::from_ref(&browser), &mut memory).is_empty());
        assert_eq!(scene.strips.len(), 1);
        assert!(
            memory
                .created
                .contains(&identity_key("browser", "browser-bin"))
        );
        scene.strips.clear();
        scene
            .auto_route
            .push(AutoRouteRule::for_app("browser", "browser-bin"));
        assert!(apply(&mut scene, std::slice::from_ref(&browser), &mut memory).is_empty());
        assert!(scene.strips.is_empty());
        assert!(
            memory
                .dismissed
                .contains(&identity_key("Browser", "browser-bin"))
        );
        assert!(apply(&mut scene, &[], &mut memory).is_empty());
        assert_eq!(
            apply(&mut scene, std::slice::from_ref(&browser), &mut memory),
            vec![1]
        );
    }

    #[test]
    fn an_existing_strip_with_different_case_is_not_duplicated() {
        let mut scene = Scene::empty("desk");
        scene
            .auto_route
            .push(AutoRouteRule::for_app("player", "player-bin"));
        scene
            .strips
            .push(app_strip(2, "kept", "PLAYER", "PLAYER-BIN"));
        let before = scene.clone();
        let mut memory = AutoRouteMemory::default();
        let live = [app("Player", "player-bin", "out")];
        assert!(apply(&mut scene, &live, &mut memory).is_empty());
        assert_eq!(scene, before);
        assert!(
            memory
                .created
                .contains(&identity_key("PLAYER", "player-bin"))
        );
        assert!(memory.dismissed.is_empty());

        scene.strips.clear();
        let later = [app("PLAYER", "Player-Bin", "out")];
        assert!(apply(&mut scene, &later, &mut memory).is_empty());
        assert!(scene.strips.is_empty());
        assert!(
            memory
                .dismissed
                .contains(&identity_key("player", "PLAYER-BIN"))
        );
        assert!(memory.created.is_empty());

        let mut seeded = AutoRouteMemory::default();
        seeded
            .created
            .insert(("Player".into(), "Player-Bin".into()));
        let mut fresh = Scene::empty("desk");
        fresh
            .auto_route
            .push(AutoRouteRule::for_app("player", "player-bin"));
        assert!(apply(&mut fresh, &live, &mut seeded).is_empty());
        assert!(fresh.strips.is_empty());
        assert!(
            seeded
                .dismissed
                .contains(&identity_key("player", "player-bin"))
        );
        assert!(!seeded.created.iter().any(|(name, binary)| {
            name.chars().any(char::is_uppercase) || binary.chars().any(char::is_uppercase)
        }));

        let music = [app("müzik", "player-bin", "out")];
        let mut scene = Scene::empty("desk");
        scene.auto_route.push(with_binary("player-bin"));
        let mut key = RouteKey::new("Müzik", "Player-Bin");
        key.media_name = "tab-1".into();
        scene
            .strips
            .push(Strip::new(5, "tab", SourceKind::Application(key)));
        let before = scene.clone();
        assert!(apply(&mut scene, &music, &mut AutoRouteMemory::default()).is_empty());
        assert_eq!(scene, before);
    }
}
