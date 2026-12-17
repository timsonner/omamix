use std::collections::BTreeSet;

use crate::auto_route::{AutoRouteMemory, identity_key, rule_matches_app, scene_has_app};
use crate::graph::Scene;
use crate::route::{ListedKind, ListedNode};

pub type AppKey = (String, String);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppOffer {
    pub key: AppKey,
    pub application_name: String,
    pub binary: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AppOffers {
    pub baseline: bool,
    pub live: BTreeSet<AppKey>,
    pub dismissed: BTreeSet<AppKey>,
    pub pending: Vec<AppOffer>,
}

struct LiveApp<'a> {
    key: AppKey,
    application_name: &'a str,
    binary: &'a str,
}

fn live_app_keys(live: &[ListedNode]) -> Vec<LiveApp<'_>> {
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    for node in live {
        if node.kind != ListedKind::App
            || node.application_name.is_empty()
            || node.binary.is_empty()
        {
            continue;
        }
        let key = identity_key(&node.application_name, &node.binary);
        if seen.insert(key.clone()) {
            out.push(LiveApp {
                key,
                application_name: node.application_name.as_str(),
                binary: node.binary.as_str(),
            });
        }
    }
    out
}

fn display_for(live: &[ListedNode], key: &AppKey) -> (String, String) {
    for node in live {
        if node.kind != ListedKind::App {
            continue;
        }
        if identity_key(&node.application_name, &node.binary) == *key {
            return (node.application_name.clone(), node.binary.clone());
        }
    }
    (key.0.clone(), key.1.clone())
}

impl AppOffers {
    pub fn observe(
        &mut self,
        scene: &Scene,
        live: &[ListedNode],
        auto_memory: &AutoRouteMemory,
        catalog_ready: bool,
    ) -> bool {
        if !catalog_ready {
            return false;
        }
        let apps = live_app_keys(live);
        let current: BTreeSet<AppKey> = apps.iter().map(|app| app.key.clone()).collect();
        let mut changed = false;
        if !self.baseline {
            self.baseline = true;
            self.live = current.clone();
            self.pending.clear();
            return true;
        }
        for app in apps {
            if self.live.contains(&app.key) {
                continue;
            }
            if scene_has_app(scene, app.application_name, app.binary) {
                continue;
            }
            if rule_matches_app(scene, live, app.application_name, app.binary) {
                continue;
            }
            let norm = identity_key(app.application_name, app.binary);
            if auto_memory.created.contains(&norm) || auto_memory.dismissed.contains(&norm) {
                continue;
            }
            if self.dismissed.contains(&app.key) {
                continue;
            }
            if self.pending.iter().any(|offer| offer.key == app.key) {
                continue;
            }
            let (application_name, binary) = display_for(live, &app.key);
            self.pending.push(AppOffer {
                key: app.key.clone(),
                application_name,
                binary,
            });
            changed = true;
        }
        let before = self.pending.len();
        self.pending.retain(|offer| {
            current.contains(&offer.key) && !scene_has_app(scene, &offer.key.0, &offer.key.1)
        });
        if self.pending.len() != before {
            changed = true;
        }
        self.live = current;
        changed
    }

    pub fn dismiss(&mut self, key: AppKey) {
        self.dismissed.insert(key.clone());
        self.pending.retain(|offer| offer.key != key);
    }

    pub fn take(&mut self, key: &AppKey) -> Option<AppOffer> {
        let index = self.pending.iter().position(|offer| &offer.key == key)?;
        Some(self.pending.remove(index))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auto_route::{AutoRouteMemory, AutoRouteRule};
    use crate::graph::{Scene, Strip};
    use crate::route::{ListedKind, ListedNode, RouteKey, SourceKind};

    fn app(name: &str, binary: &str) -> ListedNode {
        ListedNode {
            kind: ListedKind::App,
            node_name: "out".into(),
            description: String::new(),
            application_name: name.into(),
            binary: binary.into(),
            form_factor: String::new(),
            device_id: String::new(),
            bus: String::new(),
            bluez_profile: String::new(),
        }
    }

    #[test]
    fn catalog_not_ready_does_not_lock_baseline() {
        let scene = Scene::empty("d");
        let mut offers = AppOffers::default();
        assert!(!offers.observe(&scene, &[], &AutoRouteMemory::default(), false));
        assert!(!offers.baseline);
        let live = [app("Player", "player-bin"), app("Browser", "browser-bin")];
        assert!(offers.observe(&scene, &live, &AutoRouteMemory::default(), true));
        assert!(offers.baseline);
        assert!(offers.pending.is_empty());
    }

    #[test]
    fn startup_baseline_emits_no_offers() {
        let scene = Scene::empty("d");
        let live = [app("Player", "player-bin")];
        let mut offers = AppOffers::default();
        assert!(offers.observe(&scene, &live, &AutoRouteMemory::default(), true));
        assert!(offers.baseline);
        assert!(offers.pending.is_empty());
        assert!(!offers.observe(&scene, &live, &AutoRouteMemory::default(), true));
        assert!(offers.pending.is_empty());
    }

    #[test]
    fn post_baseline_transition_offers_once() {
        let scene = Scene::empty("d");
        let mut offers = AppOffers::default();
        offers.observe(&scene, &[], &AutoRouteMemory::default(), true);
        let live = [app("Player", "player-bin")];
        assert!(offers.observe(&scene, &live, &AutoRouteMemory::default(), true));
        assert_eq!(offers.pending.len(), 1);
        assert_eq!(offers.pending[0].application_name, "Player");
        assert!(!offers.observe(&scene, &live, &AutoRouteMemory::default(), true));
        assert_eq!(offers.pending.len(), 1);
    }

    #[test]
    fn existing_strip_suppresses_case_insensitive() {
        let mut scene = Scene::empty("d");
        scene.strips.push(Strip::new(
            1,
            "kept",
            SourceKind::Application(RouteKey::new("PLAYER", "PLAYER-BIN")),
        ));
        let mut offers = AppOffers::default();
        offers.observe(&scene, &[], &AutoRouteMemory::default(), true);
        let live = [app("Player", "player-bin")];
        offers.observe(&scene, &live, &AutoRouteMemory::default(), true);
        assert!(offers.pending.is_empty());
    }

    #[test]
    fn enabled_auto_route_rule_suppresses() {
        let mut scene = Scene::empty("d");
        scene
            .auto_route
            .push(AutoRouteRule::for_app("player", "player-bin"));
        let mut offers = AppOffers::default();
        offers.observe(&scene, &[], &AutoRouteMemory::default(), true);
        let live = [app("Player", "player-bin")];
        offers.observe(&scene, &live, &AutoRouteMemory::default(), true);
        assert!(offers.pending.is_empty());
    }

    #[test]
    fn disabled_auto_route_rule_does_not_suppress() {
        let mut scene = Scene::empty("d");
        let mut rule = AutoRouteRule::for_app("player", "player-bin");
        rule.enabled = false;
        scene.auto_route.push(rule);
        let mut offers = AppOffers::default();
        offers.observe(&scene, &[], &AutoRouteMemory::default(), true);
        let live = [app("Player", "player-bin")];
        offers.observe(&scene, &live, &AutoRouteMemory::default(), true);
        assert_eq!(offers.pending.len(), 1);
    }

    #[test]
    fn auto_memory_dismissed_suppresses() {
        let scene = Scene::empty("d");
        let mut memory = AutoRouteMemory::default();
        memory
            .dismissed
            .insert(identity_key("player", "player-bin"));
        let mut offers = AppOffers::default();
        offers.observe(&scene, &[], &AutoRouteMemory::default(), true);
        let live = [app("Player", "player-bin")];
        offers.observe(&scene, &live, &memory, true);
        assert!(offers.pending.is_empty());
    }

    #[test]
    fn banner_dismiss_suppresses_session() {
        let scene = Scene::empty("d");
        let mut offers = AppOffers::default();
        offers.observe(&scene, &[], &AutoRouteMemory::default(), true);
        let live = [app("Player", "player-bin")];
        offers.observe(&scene, &live, &AutoRouteMemory::default(), true);
        let key = offers.pending[0].key.clone();
        offers.dismiss(key);
        assert!(offers.pending.is_empty());
        offers.observe(&scene, &[], &AutoRouteMemory::default(), true);
        offers.observe(&scene, &live, &AutoRouteMemory::default(), true);
        assert!(offers.pending.is_empty());
    }

    #[test]
    fn leave_and_reappear_offers_again() {
        let scene = Scene::empty("d");
        let mut offers = AppOffers::default();
        offers.observe(&scene, &[], &AutoRouteMemory::default(), true);
        let live = [app("Player", "player-bin")];
        offers.observe(&scene, &live, &AutoRouteMemory::default(), true);
        assert_eq!(offers.pending.len(), 1);
        offers.observe(&scene, &[], &AutoRouteMemory::default(), true);
        assert!(offers.pending.is_empty());
        offers.observe(&scene, &live, &AutoRouteMemory::default(), true);
        assert_eq!(offers.pending.len(), 1);
    }

    #[test]
    fn multi_node_dedup_one_offer() {
        let scene = Scene::empty("d");
        let mut offers = AppOffers::default();
        offers.observe(&scene, &[], &AutoRouteMemory::default(), true);
        let live = [app("Player", "player-bin"), app("Player", "player-bin")];
        offers.observe(&scene, &live, &AutoRouteMemory::default(), true);
        assert_eq!(offers.pending.len(), 1);
    }

    #[test]
    fn empty_name_or_binary_ignored() {
        let scene = Scene::empty("d");
        let mut offers = AppOffers::default();
        offers.observe(&scene, &[], &AutoRouteMemory::default(), true);
        let live = [app("", "player-bin"), app("Player", "")];
        offers.observe(&scene, &live, &AutoRouteMemory::default(), true);
        assert!(offers.pending.is_empty());
    }

    #[test]
    fn app_leaves_clears_pending() {
        let scene = Scene::empty("d");
        let mut offers = AppOffers::default();
        offers.observe(&scene, &[], &AutoRouteMemory::default(), true);
        let live = [app("Player", "player-bin")];
        offers.observe(&scene, &live, &AutoRouteMemory::default(), true);
        offers.observe(&scene, &[], &AutoRouteMemory::default(), true);
        assert!(offers.pending.is_empty());
    }

    #[test]
    fn auto_memory_created_suppresses() {
        let scene = Scene::empty("d");
        let mut memory = AutoRouteMemory::default();
        memory.created.insert(identity_key("Player", "player-bin"));
        let mut offers = AppOffers::default();
        offers.observe(&scene, &[], &AutoRouteMemory::default(), true);
        let live = [app("Player", "player-bin")];
        offers.observe(&scene, &live, &memory, true);
        assert!(offers.pending.is_empty());
    }
}
