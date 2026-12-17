use std::time::{Duration, Instant};

use omamix_core::app_offer::{AppKey, AppOffer, AppOffers};
use omamix_core::auto_route::{AutoRouteMemory, AutoRouteRule};
use omamix_core::comp::CompUpdate;
use omamix_core::effect::{EffectBlock, EffectKind, MasterChain};
use omamix_core::eq::{EqSettings, EqUpdate};
use omamix_core::graph::{Scene, Strip};
use omamix_core::limit::LimitUpdate;
use omamix_core::loudness_preset::{LoudnessApplyError, LoudnessStart};
use omamix_core::nr::scene_delay_samples;
use omamix_core::params::STRIP_SLOT_COUNT;
use omamix_core::params::StripParamUpdate;
use omamix_core::route::{CatalogNode, ListedKind, ListedNode, ListedSink, SourceKind};

/// Result of one picker edit.
#[derive(Clone, Debug, PartialEq)]
pub enum EditResult {
    /// Stored value already matched.
    Unchanged,
    /// Scene changed. The full scene submit publishes it.
    Scene,
    /// Scene changed, and this command is the matching engine update.
    Command(EffectCommand),
}

/// One effect edit, ready for [`omamix_pw::EngineCommand`].
#[derive(Clone, Debug, PartialEq)]
pub enum EffectCommand {
    /// Strip EQ field. The window fills the tap slot.
    StripEq {
        id: u64,
        update: EqUpdate,
    },
    /// Master EQ field.
    MasterEq(EqUpdate),
    /// Strip compressor field. The window fills the tap slot.
    StripComp {
        id: u64,
        update: CompUpdate,
    },
    /// Master compressor field.
    MasterComp(CompUpdate),
    MasterLimit(LimitUpdate),
    /// Master chain order, bypass, and block settings.
    Chain(Box<MasterChain>),
}

pub const SCENE_SAVE_DEBOUNCE: Duration = Duration::from_millis(400);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PickerChoice {
    Default,
    Listed(usize),
    OtherDesktop,
}

#[derive(Clone, Debug)]
pub struct Picker {
    scene: Scene,
    catalog: Vec<ListedNode>,
    sinks: Vec<ListedSink>,
    default_source: Option<String>,
    selected: PickerChoice,
    dirty_at: Option<Instant>,
    retargeted: bool,
    auto_memory: AutoRouteMemory,
    offers: AppOffers,
}

impl Picker {
    pub fn from_scene(scene: Scene) -> Self {
        Self {
            scene,
            catalog: Vec::new(),
            sinks: Vec::new(),
            default_source: None,
            selected: PickerChoice::Default,
            dirty_at: None,
            retargeted: false,
            auto_memory: AutoRouteMemory::default(),
            offers: AppOffers::default(),
        }
    }

    pub fn scene(&self) -> &Scene {
        &self.scene
    }

    pub fn sinks(&self) -> &[ListedSink] {
        &self.sinks
    }

    pub fn set_sinks(&mut self, sinks: Vec<ListedSink>) {
        self.sinks = sinks;
    }

    pub fn catalog(&self) -> &[ListedNode] {
        &self.catalog
    }

    pub fn default_source(&self) -> Option<&str> {
        self.default_source.as_deref()
    }

    pub fn selected(&self) -> PickerChoice {
        self.selected
    }

    pub fn select(&mut self, choice: PickerChoice) {
        match choice {
            PickerChoice::Default => self.selected = PickerChoice::Default,
            PickerChoice::OtherDesktop => self.selected = PickerChoice::OtherDesktop,
            PickerChoice::Listed(index) if index < self.catalog.len() => {
                self.selected = PickerChoice::Listed(index);
            }
            PickerChoice::Listed(_) => self.selected = PickerChoice::Default,
        }
    }

    pub fn refresh(&mut self, nodes: Vec<ListedNode>, default_source: Option<String>) {
        self.catalog = nodes;
        self.default_source = default_source.filter(|name| !name.is_empty());
        if let PickerChoice::Listed(index) = self.selected
            && index >= self.catalog.len()
        {
            self.selected = PickerChoice::Default;
        }
    }

    pub fn add(&mut self, choice: PickerChoice, now: Instant) -> bool {
        let Some(source) = self.source_for(choice) else {
            return false;
        };
        if self
            .scene
            .strips
            .iter()
            .any(|strip| conflicts(&strip.source, &source, self.default_source.as_deref()))
        {
            return false;
        }
        let name = strip_name_for_source(&source);
        self.add_source(source, name, now).is_some()
    }

    fn add_source(&mut self, source: SourceKind, name: String, now: Instant) -> Option<u64> {
        if self
            .scene
            .strips
            .iter()
            .any(|strip| conflicts(&strip.source, &source, self.default_source.as_deref()))
        {
            return None;
        }
        if self.scene.strips.len() >= STRIP_SLOT_COUNT {
            return None;
        }
        let id = self
            .scene
            .strips
            .iter()
            .map(|strip| strip.id.0)
            .max()
            .unwrap_or(0)
            .saturating_add(1);
        self.scene.strips.push(Strip::new(id, name, source));
        self.touch(now);
        Some(id)
    }

    pub fn remove(&mut self, id: u64, now: Instant) -> bool {
        let before = self.scene.strips.len();
        self.scene.strips.retain(|strip| strip.id.0 != id);
        if self.scene.strips.len() == before {
            return false;
        }
        self.touch(now);
        true
    }

    pub fn set_fader(&mut self, id: u64, db: f32, now: Instant) -> bool {
        self.edit_strip(id, now, |strip| {
            if strip.fader_db == db {
                false
            } else {
                strip.fader_db = db;
                true
            }
        })
    }

    pub fn set_trim(&mut self, id: u64, db: f32, now: Instant) -> bool {
        self.edit_strip(id, now, |strip| {
            let previous = strip.input_gain_db;
            strip.set_input_gain_db(db);
            strip.input_gain_db != previous
        })
    }

    pub fn set_mute(&mut self, id: u64, mute: bool, now: Instant) -> bool {
        self.edit_strip(id, now, |strip| {
            if strip.mute == mute {
                false
            } else {
                strip.mute = mute;
                true
            }
        })
    }

    pub fn adopt_strip_mutes(&mut self, mutes: &[(u64, bool)], now: Instant) -> bool {
        let mut changed = false;
        for (id, mute) in mutes {
            if self.set_mute(*id, *mute, now) {
                changed = true;
            }
        }
        changed
    }

    pub fn set_route(&mut self, id: u64, on: bool, now: Instant) -> bool {
        self.edit_strip(id, now, |strip| {
            if !matches!(strip.source, SourceKind::Application(_)) || strip.route_to_omamix == on {
                false
            } else {
                strip.route_to_omamix = on;
                true
            }
        })
    }

    pub fn apply_auto_routes(&mut self, now: Instant) -> bool {
        let created =
            omamix_core::auto_route::apply(&mut self.scene, &self.catalog, &mut self.auto_memory);
        if created.is_empty() {
            return false;
        }
        self.touch(now);
        true
    }

    pub fn auto_route_on(&self, id: u64) -> bool {
        let Some(strip) = self.scene.strips.iter().find(|strip| strip.id.0 == id) else {
            return false;
        };
        let SourceKind::Application(key) = &strip.source else {
            return false;
        };
        self.scene
            .auto_route
            .iter()
            .any(|rule| rule.enabled && rule.is_exact_for(&key.application_name, &key.binary))
    }

    pub fn set_auto_route(&mut self, id: u64, on: bool, now: Instant) -> bool {
        let Some((application_name, binary)) = self.scene.strips.iter().find_map(|strip| {
            if strip.id.0 != id {
                return None;
            }
            match &strip.source {
                SourceKind::Application(key) => {
                    Some((key.application_name.clone(), key.binary.clone()))
                }
                _ => None,
            }
        }) else {
            return false;
        };
        if on {
            if self
                .scene
                .auto_route
                .iter()
                .any(|rule| rule.enabled && rule.is_exact_for(&application_name, &binary))
            {
                return false;
            }
            if let Some(rule) = self
                .scene
                .auto_route
                .iter_mut()
                .find(|rule| rule.is_exact_for(&application_name, &binary))
            {
                rule.enabled = true;
                self.touch(now);
                return true;
            }
            self.scene
                .auto_route
                .push(AutoRouteRule::for_app(application_name, binary));
            self.touch(now);
            return true;
        }
        let before = self.scene.auto_route.len();
        self.scene
            .auto_route
            .retain(|rule| !rule.is_exact_for(&application_name, &binary));
        if self.scene.auto_route.len() == before {
            return false;
        }
        self.touch(now);
        true
    }

    pub fn set_show_lufs(&mut self, on: bool, now: Instant) -> bool {
        if self.scene.master.show_lufs == on {
            return false;
        }
        self.scene.master.show_lufs = on;
        self.touch(now);
        true
    }

    pub fn set_show_scope(&mut self, on: bool, now: Instant) -> bool {
        if self.scene.master.show_scope == on {
            return false;
        }
        self.scene.master.show_scope = on;
        self.touch(now);
        true
    }

    pub fn set_show_spectrum(&mut self, on: bool, now: Instant) -> bool {
        if self.scene.master.show_spectrum == on {
            return false;
        }
        self.scene.master.show_spectrum = on;
        self.touch(now);
        true
    }

    pub fn observe_offers(&mut self, catalog_ready: bool) {
        self.offers
            .observe(&self.scene, &self.catalog, &self.auto_memory, catalog_ready);
    }

    pub fn add_offer(&mut self, key: AppKey, route: bool, now: Instant) -> bool {
        let Some(offer) = self
            .offers
            .pending
            .iter()
            .find(|offer| offer.key == key)
            .cloned()
        else {
            return false;
        };
        let source = SourceKind::Application(omamix_core::route::RouteKey::new(
            offer.application_name,
            offer.binary,
        ));
        let name = strip_name_for_source(&source);
        let Some(_) = self.add_source(source, name, now) else {
            return false;
        };
        let _ = self.offers.take(&key);
        if route && let Some(id) = self.scene.strips.last().map(|strip| strip.id.0) {
            let _ = self.set_route(id, true, now);
        }
        true
    }

    pub fn dismiss_offer(&mut self, key: AppKey) {
        self.offers.dismiss(key);
    }

    pub fn offers(&self) -> &[AppOffer] {
        &self.offers.pending
    }

    pub fn set_monitor_mix(&mut self, on: bool, now: Instant) -> bool {
        if self.scene.master.monitor_mix == on {
            return false;
        }
        self.scene.master.monitor_mix = on;
        self.touch(now);
        true
    }

    pub fn set_publish_mix_minus(&mut self, on: bool, now: Instant) -> bool {
        if self.scene.master.publish_mix_minus == on {
            return false;
        }
        self.scene.master.publish_mix_minus = on;
        self.touch(now);
        true
    }

    pub fn set_monitor_sink(&mut self, sink: &str, now: Instant) -> bool {
        let sink = sink.trim();
        if self.scene.master.monitor_sink == sink {
            return false;
        }
        self.scene.master.monitor_sink = sink.to_string();
        self.touch(now);
        true
    }

    pub fn set_duck_enabled(&mut self, enabled: bool, now: Instant) -> bool {
        if self.scene.ducking.enabled() == enabled {
            return false;
        }
        self.scene.ducking.set_enabled(enabled);
        self.touch(now);
        true
    }

    pub fn set_duck_threshold(&mut self, db: f32, now: Instant) -> bool {
        let previous = self.scene.ducking.threshold_db();
        self.scene.ducking.set_threshold_db(db);
        if self.scene.ducking.threshold_db() == previous {
            return false;
        }
        self.touch(now);
        true
    }

    pub fn set_duck_depth(&mut self, db: f32, now: Instant) -> bool {
        let previous = self.scene.ducking.depth_db();
        self.scene.ducking.set_depth_db(db);
        if self.scene.ducking.depth_db() == previous {
            return false;
        }
        self.touch(now);
        true
    }

    pub fn set_duck_attack(&mut self, ms: f32, now: Instant) -> bool {
        let previous = self.scene.ducking.attack_ms();
        self.scene.ducking.set_attack_ms(ms);
        if self.scene.ducking.attack_ms() == previous {
            return false;
        }
        self.touch(now);
        true
    }

    pub fn set_duck_release(&mut self, ms: f32, now: Instant) -> bool {
        let previous = self.scene.ducking.release_ms();
        self.scene.ducking.set_release_ms(ms);
        if self.scene.ducking.release_ms() == previous {
            return false;
        }
        self.touch(now);
        true
    }

    pub fn set_duck_hold(&mut self, ms: f32, now: Instant) -> bool {
        let previous = self.scene.ducking.hold_ms();
        self.scene.ducking.set_hold_ms(ms);
        if self.scene.ducking.hold_ms() == previous {
            return false;
        }
        self.touch(now);
        true
    }

    pub fn set_duck_sidechain(&mut self, role: &str, now: Instant) -> bool {
        let previous = self.scene.ducking.sidechain().to_string();
        self.scene.ducking.set_sidechain(role);
        if self.scene.ducking.sidechain() == previous {
            return false;
        }
        self.touch(now);
        true
    }

    pub fn set_listen_exclude(&mut self, id: u64, exclude: bool, now: Instant) -> bool {
        self.edit_strip(id, now, |strip| {
            if strip.listen_exclude == exclude {
                false
            } else {
                strip.listen_exclude = exclude;
                true
            }
        })
    }

    pub fn set_mix_minus_exclude(&mut self, id: u64, exclude: bool, now: Instant) -> bool {
        self.edit_strip(id, now, |strip| {
            if strip.mix_minus_exclude == exclude {
                false
            } else {
                strip.mix_minus_exclude = exclude;
                true
            }
        })
    }

    pub fn set_duck_exclude(&mut self, id: u64, exclude: bool, now: Instant) -> bool {
        self.edit_strip(id, now, |strip| {
            if strip.duck_exclude == exclude {
                false
            } else {
                strip.duck_exclude = exclude;
                true
            }
        })
    }

    pub fn set_solo(&mut self, id: u64, solo: bool, now: Instant) -> bool {
        self.edit_strip(id, now, |strip| {
            if strip.solo == solo {
                false
            } else {
                strip.solo = solo;
                true
            }
        })
    }

    pub fn set_pan(&mut self, id: u64, pan: f32, now: Instant) -> Option<StripParamUpdate> {
        let pan = clamp_pan(pan);
        let changed = self.edit_strip(id, now, |strip| {
            if strip.pan.to_bits() == pan.to_bits() {
                false
            } else {
                strip.pan = pan;
                true
            }
        });
        changed.then_some(StripParamUpdate::Pan(pan))
    }

    pub fn set_master_fader(&mut self, db: f32, now: Instant) -> bool {
        let previous = self.scene.master.fader_db();
        self.scene.master.set_fader_db(db);
        if self.scene.master.fader_db() == previous {
            return false;
        }
        self.touch(now);
        true
    }

    pub fn set_listen_trim(&mut self, db: f32, now: Instant) -> bool {
        let previous = self.scene.master.listen_trim_db();
        self.scene.master.set_listen_trim_db(db);
        if self.scene.master.listen_trim_db() == previous {
            return false;
        }
        self.touch(now);
        true
    }

    pub fn mark_route_cue_strip(&mut self) {
        if let Some(strip) = self
            .scene
            .strips
            .iter_mut()
            .find(|strip| matches!(strip.source, SourceKind::Application(_)))
        {
            strip.route_to_omamix = true;
            return;
        }
        let id = self
            .scene
            .strips
            .iter()
            .map(|strip| strip.id.0)
            .max()
            .unwrap_or(0)
            .saturating_add(1);
        let mut strip = Strip::new(
            id,
            "player",
            SourceKind::Application(omamix_core::route::RouteKey::new("player", "player")),
        );
        strip.route_to_omamix = true;
        self.scene.strips.insert(0, strip);
    }

    /// Chain delay in milliseconds at `sample_rate` and `quantum`.
    ///
    /// A zero rate uses 48 kHz. A zero quantum uses 256 frames. That pair is
    /// the nominal graph: the default limiter is 5.0 ms.
    pub fn latency_ms(&self, sample_rate: u32, quantum: u32) -> f32 {
        let rate = if sample_rate == 0 {
            48_000
        } else {
            sample_rate
        };
        let frames = if quantum == 0 { 256 } else { quantum };
        let samples = self
            .scene
            .master
            .chain
            .latency_samples(rate, frames)
            .saturating_add(scene_delay_samples(
                self.scene.strips.iter().map(|strip| strip.nr_enabled),
                rate,
            ));
        let ms = samples as f32 * 1000.0 / rate as f32;
        if ms.is_finite() && ms >= 0.0 { ms } else { 0.0 }
    }

    pub fn set_strip_nr_enabled(&mut self, id: u64, enabled: bool, now: Instant) -> bool {
        self.edit_strip(id, now, |strip| {
            if strip.nr_enabled == enabled {
                false
            } else {
                strip.nr_enabled = enabled;
                true
            }
        })
    }

    pub fn set_strip_nr_mix(&mut self, id: u64, mix: f32, now: Instant) -> bool {
        self.edit_strip(id, now, |strip| {
            let previous = strip.nr_mix;
            strip.set_nr_mix(mix);
            strip.nr_mix != previous
        })
    }

    pub fn set_strip_eq_enabled(&mut self, id: u64, enabled: bool, now: Instant) -> EditResult {
        let mut update = None;
        let changed = self.edit_strip(id, now, |strip| {
            if strip.eq_enabled == enabled {
                return false;
            }
            strip.eq_enabled = enabled;
            if !enabled && strip.eq != EqSettings::flat(strip.eq.sample_rate()) {
                update = Some(EqUpdate::Reset);
            }
            true
        });
        finish(
            changed,
            update.map(|update| EffectCommand::StripEq { id, update }),
        )
    }

    pub fn set_strip_band(
        &mut self,
        id: u64,
        index: usize,
        gain_db: f32,
        now: Instant,
    ) -> EditResult {
        let mut update = None;
        let changed = self.edit_strip(id, now, |strip| {
            let previous = strip.eq.band_db();
            if !strip.eq.set_band(index, gain_db) {
                return false;
            }
            if strip.eq.band_db() == previous {
                return false;
            }
            update = Some(EqUpdate::Band {
                index: index as u8,
                gain_db: strip.eq.band_db()[index],
            });
            true
        });
        finish(
            changed,
            update.map(|update| EffectCommand::StripEq { id, update }),
        )
    }

    pub fn set_strip_hpf_enabled(&mut self, id: u64, enabled: bool, now: Instant) -> EditResult {
        let mut update = None;
        let changed = self.edit_strip(id, now, |strip| {
            if strip.eq.hpf_enabled() == enabled {
                return false;
            }
            strip.eq.set_hpf_enabled(enabled);
            update = Some(EqUpdate::HighPassEnabled(enabled));
            true
        });
        finish(
            changed,
            update.map(|update| EffectCommand::StripEq { id, update }),
        )
    }

    pub fn set_strip_hpf_hz(&mut self, id: u64, hz: f32, now: Instant) -> EditResult {
        let mut update = None;
        let changed = self.edit_strip(id, now, |strip| {
            let previous = strip.eq.hpf_hz();
            strip.eq.set_hpf_hz(hz);
            if strip.eq.hpf_hz() == previous {
                return false;
            }
            update = Some(EqUpdate::HighPassHz(strip.eq.hpf_hz()));
            true
        });
        finish(
            changed,
            update.map(|update| EffectCommand::StripEq { id, update }),
        )
    }

    pub fn reset_strip_eq(&mut self, id: u64, now: Instant) -> EditResult {
        let mut update = None;
        let changed = self.edit_strip(id, now, |strip| {
            let flat = EqSettings::flat(strip.eq.sample_rate());
            if strip.eq == flat {
                return false;
            }
            let publish = strip.eq_enabled;
            strip.eq = flat;
            if publish {
                update = Some(EqUpdate::Reset);
            }
            true
        });
        finish(
            changed,
            update.map(|update| EffectCommand::StripEq { id, update }),
        )
    }

    pub fn set_strip_comp_enabled(&mut self, id: u64, enabled: bool, now: Instant) -> EditResult {
        self.edit_strip_comp(id, now, |comp| {
            if comp.enabled() == enabled {
                return None;
            }
            comp.set_enabled(enabled);
            Some(CompUpdate::Enabled(enabled))
        })
    }

    pub fn set_strip_comp_threshold(&mut self, id: u64, db: f32, now: Instant) -> EditResult {
        self.edit_strip_comp(id, now, |comp| {
            let previous = comp.threshold_db();
            comp.set_threshold_db(db);
            (comp.threshold_db() != previous)
                .then_some(CompUpdate::ThresholdDb(comp.threshold_db()))
        })
    }

    pub fn set_strip_comp_ratio(&mut self, id: u64, ratio: f32, now: Instant) -> EditResult {
        self.edit_strip_comp(id, now, |comp| {
            let previous = comp.ratio();
            comp.set_ratio(ratio);
            (comp.ratio() != previous).then_some(CompUpdate::Ratio(comp.ratio()))
        })
    }

    pub fn set_strip_comp_attack(&mut self, id: u64, ms: f32, now: Instant) -> EditResult {
        self.edit_strip_comp(id, now, |comp| {
            let previous = comp.attack_ms();
            comp.set_attack_ms(ms);
            (comp.attack_ms() != previous).then_some(CompUpdate::AttackMs(comp.attack_ms()))
        })
    }

    pub fn set_strip_comp_release(&mut self, id: u64, ms: f32, now: Instant) -> EditResult {
        self.edit_strip_comp(id, now, |comp| {
            let previous = comp.release_ms();
            comp.set_release_ms(ms);
            (comp.release_ms() != previous).then_some(CompUpdate::ReleaseMs(comp.release_ms()))
        })
    }

    pub fn set_strip_comp_makeup(&mut self, id: u64, db: f32, now: Instant) -> EditResult {
        self.edit_strip_comp(id, now, |comp| {
            let previous = comp.makeup_db();
            comp.set_makeup_db(db);
            (comp.makeup_db() != previous).then_some(CompUpdate::MakeupDb(comp.makeup_db()))
        })
    }

    pub fn set_master_eq_enabled(&mut self, enabled: bool, now: Instant) -> EditResult {
        if self.scene.master.eq_enabled == enabled {
            return EditResult::Unchanged;
        }
        self.scene.master.eq_enabled = enabled;
        let update = if !enabled
            && self.scene.master.eq != EqSettings::flat(self.scene.master.eq.sample_rate())
        {
            Some(EffectCommand::MasterEq(EqUpdate::Reset))
        } else {
            None
        };
        self.touch(now);
        finish(true, update)
    }

    pub fn set_master_band(&mut self, index: usize, gain_db: f32, now: Instant) -> EditResult {
        let previous = self.scene.master.eq.band_db();
        if !self.scene.master.eq.set_band(index, gain_db) {
            return EditResult::Unchanged;
        }
        if self.scene.master.eq.band_db() == previous {
            return EditResult::Unchanged;
        }
        self.touch(now);
        let update = EqUpdate::Band {
            index: index as u8,
            gain_db: self.scene.master.eq.band_db()[index],
        };
        EditResult::Command(EffectCommand::MasterEq(update))
    }

    pub fn set_master_hpf_enabled(&mut self, enabled: bool, now: Instant) -> EditResult {
        if self.scene.master.eq.hpf_enabled() == enabled {
            return EditResult::Unchanged;
        }
        self.scene.master.eq.set_hpf_enabled(enabled);
        self.touch(now);
        EditResult::Command(EffectCommand::MasterEq(EqUpdate::HighPassEnabled(enabled)))
    }

    pub fn set_master_hpf_hz(&mut self, hz: f32, now: Instant) -> EditResult {
        let previous = self.scene.master.eq.hpf_hz();
        self.scene.master.eq.set_hpf_hz(hz);
        if self.scene.master.eq.hpf_hz() == previous {
            return EditResult::Unchanged;
        }
        self.touch(now);
        let hz = self.scene.master.eq.hpf_hz();
        EditResult::Command(EffectCommand::MasterEq(EqUpdate::HighPassHz(hz)))
    }

    pub fn reset_master_eq(&mut self, now: Instant) -> EditResult {
        let flat = EqSettings::flat(self.scene.master.eq.sample_rate());
        if self.scene.master.eq == flat {
            return EditResult::Unchanged;
        }
        let publish = self.scene.master.eq_enabled;
        self.scene.master.eq = flat;
        self.touch(now);
        if publish {
            EditResult::Command(EffectCommand::MasterEq(EqUpdate::Reset))
        } else {
            EditResult::Scene
        }
    }

    pub fn set_master_comp_enabled(&mut self, enabled: bool, now: Instant) -> EditResult {
        self.edit_master_comp(now, |comp| {
            if comp.enabled() == enabled {
                return None;
            }
            comp.set_enabled(enabled);
            Some(CompUpdate::Enabled(enabled))
        })
    }

    pub fn set_master_comp_threshold(&mut self, db: f32, now: Instant) -> EditResult {
        self.edit_master_comp(now, |comp| {
            let previous = comp.threshold_db();
            comp.set_threshold_db(db);
            (comp.threshold_db() != previous)
                .then_some(CompUpdate::ThresholdDb(comp.threshold_db()))
        })
    }

    pub fn set_master_comp_ratio(&mut self, ratio: f32, now: Instant) -> EditResult {
        self.edit_master_comp(now, |comp| {
            let previous = comp.ratio();
            comp.set_ratio(ratio);
            (comp.ratio() != previous).then_some(CompUpdate::Ratio(comp.ratio()))
        })
    }

    pub fn set_master_comp_attack(&mut self, ms: f32, now: Instant) -> EditResult {
        self.edit_master_comp(now, |comp| {
            let previous = comp.attack_ms();
            comp.set_attack_ms(ms);
            (comp.attack_ms() != previous).then_some(CompUpdate::AttackMs(comp.attack_ms()))
        })
    }

    pub fn set_master_comp_release(&mut self, ms: f32, now: Instant) -> EditResult {
        self.edit_master_comp(now, |comp| {
            let previous = comp.release_ms();
            comp.set_release_ms(ms);
            (comp.release_ms() != previous).then_some(CompUpdate::ReleaseMs(comp.release_ms()))
        })
    }

    pub fn set_master_comp_makeup(&mut self, db: f32, now: Instant) -> EditResult {
        self.edit_master_comp(now, |comp| {
            let previous = comp.makeup_db();
            comp.set_makeup_db(db);
            (comp.makeup_db() != previous).then_some(CompUpdate::MakeupDb(comp.makeup_db()))
        })
    }

    pub fn set_master_limit_ceiling(&mut self, db: f32, now: Instant) -> EditResult {
        self.edit_master_limit(now, |limit| {
            let previous = limit.ceiling_db();
            limit.set_ceiling_db(db);
            (limit.ceiling_db() != previous).then_some(LimitUpdate::CeilingDb(limit.ceiling_db()))
        })
    }

    pub fn set_master_limit_lookahead(&mut self, ms: f32, now: Instant) -> EditResult {
        self.edit_master_limit(now, |limit| {
            let previous = limit.lookahead_ms();
            limit.set_lookahead_ms(ms);
            (limit.lookahead_ms() != previous)
                .then_some(LimitUpdate::LookaheadMs(limit.lookahead_ms()))
        })
    }

    #[cfg(test)]
    pub fn set_master_chain(&mut self, chain: MasterChain, now: Instant) -> EditResult {
        if self.scene.master.chain == chain {
            return EditResult::Unchanged;
        }
        self.scene.master.chain = chain;
        self.touch(now);
        EditResult::Command(EffectCommand::Chain(Box::new(chain)))
    }

    pub fn set_chain_bypass(&mut self, index: usize, bypass: bool, now: Instant) -> EditResult {
        let before = self.scene.master.chain;
        if !self.scene.master.chain.set_bypass(index, bypass) || self.scene.master.chain == before {
            return EditResult::Unchanged;
        }
        let chain = self.scene.master.chain;
        self.touch(now);
        EditResult::Command(EffectCommand::Chain(Box::new(chain)))
    }

    /// Move one block by `direction` slots. `-1` is up, `+1` is down.
    ///
    /// The limiter stays last. A move that would pass it, or move it, is refused.
    pub fn move_chain_block(&mut self, index: usize, direction: i32, now: Instant) -> EditResult {
        if direction == 0 {
            return EditResult::Unchanged;
        }
        let blocks: Vec<EffectBlock> = self.scene.master.chain.blocks().to_vec();
        let len = blocks.len();
        if index >= len {
            return EditResult::Unchanged;
        }
        if blocks[index].kind() == EffectKind::Limiter {
            return EditResult::Unchanged;
        }
        let target = index as i32 + direction;
        if target < 0 || target as usize >= len {
            return EditResult::Unchanged;
        }
        let target = target as usize;
        if blocks[target].kind() == EffectKind::Limiter {
            return EditResult::Unchanged;
        }
        let mut next = blocks;
        next.swap(index, target);
        let (chain, _) = MasterChain::from_blocks(&next);
        if chain == self.scene.master.chain {
            return EditResult::Unchanged;
        }
        self.scene.master.chain = chain;
        self.touch(now);
        EditResult::Command(EffectCommand::Chain(Box::new(chain)))
    }

    pub fn retarget_missing_once(&mut self) -> bool {
        if self.retargeted {
            return false;
        }
        self.retargeted = true;
        let nodes = catalog_from_listed(&self.catalog);
        let missing = omamix_core::route::retarget_absent_devices(&mut self.scene.strips, &nodes);
        !missing.is_empty()
    }

    pub fn is_dirty(&self) -> bool {
        self.dirty_at.is_some()
    }

    pub fn save_due(&self, now: Instant, debounce: Duration) -> bool {
        self.dirty_at
            .is_some_and(|at| now.saturating_duration_since(at) >= debounce)
    }

    pub fn mark_saved(&mut self) {
        self.dirty_at = None;
    }

    pub fn replace_scene(&mut self, scene: Scene, now: Instant) {
        let baseline = self.offers.baseline;
        let dismissed = self.offers.dismissed.clone();
        self.scene = scene;
        self.auto_memory.clear();
        self.offers.baseline = baseline;
        self.offers.dismissed = dismissed;
        self.offers.pending.clear();
        self.retargeted = false;
        self.selected = PickerChoice::Default;
        self.touch(now);
    }

    pub fn apply_loudness_start(
        &mut self,
        start: LoudnessStart,
        now: Instant,
    ) -> Result<Vec<String>, LoudnessApplyError> {
        let warnings = start.apply(&mut self.scene.master)?;
        self.touch(now);
        Ok(warnings)
    }

    fn source_for(&self, choice: PickerChoice) -> Option<SourceKind> {
        match choice {
            PickerChoice::Default => Some(SourceKind::DefaultSource),
            PickerChoice::OtherDesktop => Some(SourceKind::OtherDesktopAudio),
            PickerChoice::Listed(index) => self.catalog.get(index).map(source_from_listed),
        }
    }

    fn edit_strip_comp(
        &mut self,
        id: u64,
        now: Instant,
        edit: impl FnOnce(&mut omamix_core::comp::CompSettings) -> Option<CompUpdate>,
    ) -> EditResult {
        let mut update = None;
        let changed = self.edit_strip(id, now, |strip| {
            update = edit(&mut strip.comp);
            update.is_some()
        });
        finish(
            changed,
            update.map(|update| EffectCommand::StripComp { id, update }),
        )
    }

    fn edit_master_comp(
        &mut self,
        now: Instant,
        edit: impl FnOnce(&mut omamix_core::comp::CompSettings) -> Option<CompUpdate>,
    ) -> EditResult {
        let update = edit(&mut self.scene.master.comp);
        let Some(update) = update else {
            return EditResult::Unchanged;
        };
        self.scene.master.compressor_enabled = self.scene.master.comp.enabled();
        self.scene.master.sync_chain_params();
        self.touch(now);
        EditResult::Command(EffectCommand::MasterComp(update))
    }

    fn edit_master_limit(
        &mut self,
        now: Instant,
        edit: impl FnOnce(&mut omamix_core::limit::LimitSettings) -> Option<LimitUpdate>,
    ) -> EditResult {
        let update = edit(&mut self.scene.master.limit);
        let Some(update) = update else {
            return EditResult::Unchanged;
        };
        self.scene.master.limiter_ceiling_dbtp = self.scene.master.limit.ceiling_db();
        self.scene.master.sync_chain_params();
        self.touch(now);
        EditResult::Command(EffectCommand::MasterLimit(update))
    }

    fn edit_strip(&mut self, id: u64, now: Instant, edit: impl FnOnce(&mut Strip) -> bool) -> bool {
        let Some(strip) = self.scene.strips.iter_mut().find(|strip| strip.id.0 == id) else {
            return false;
        };
        if !edit(strip) {
            return false;
        }
        self.touch(now);
        true
    }

    fn touch(&mut self, now: Instant) {
        self.dirty_at = Some(now);
    }
}

fn strip_name_for_source(source: &SourceKind) -> String {
    match source {
        SourceKind::DefaultSource => "default".to_string(),
        SourceKind::CaptureDevice { node_name } => node_name.clone(),
        SourceKind::Application(key) => key.application_name.clone(),
        SourceKind::OtherDesktopAudio => "other".to_string(),
    }
}

pub fn source_from_listed(node: &ListedNode) -> SourceKind {
    match node.kind {
        ListedKind::Device => SourceKind::CaptureDevice {
            node_name: node.node_name.clone(),
        },
        ListedKind::App => SourceKind::Application(omamix_core::route::RouteKey::new(
            node.application_name.clone(),
            node.binary.clone(),
        )),
    }
}

pub fn choice_label(node: &ListedNode) -> String {
    match node.kind {
        ListedKind::Device if node.description.is_empty() => {
            format!("device {}", node.node_name)
        }
        ListedKind::Device => format!("device {} ({})", node.description, node.node_name),
        ListedKind::App => format!("app {} ({})", node.application_name, node.binary),
    }
}

fn clamp_pan(pan: f32) -> f32 {
    if pan.is_finite() {
        pan.clamp(-1.0, 1.0)
    } else {
        0.0
    }
}

fn finish(changed: bool, command: Option<EffectCommand>) -> EditResult {
    if !changed {
        EditResult::Unchanged
    } else if let Some(command) = command {
        EditResult::Command(command)
    } else {
        EditResult::Scene
    }
}

fn conflicts(existing: &SourceKind, incoming: &SourceKind, default_source: Option<&str>) -> bool {
    if same_source(existing, incoming) {
        return true;
    }
    let Some(default_source) = default_source else {
        return false;
    };
    match (existing, incoming) {
        (SourceKind::DefaultSource, SourceKind::CaptureDevice { node_name })
        | (SourceKind::CaptureDevice { node_name }, SourceKind::DefaultSource) => {
            node_name == default_source
        }
        _ => false,
    }
}

fn same_source(left: &SourceKind, right: &SourceKind) -> bool {
    match (left, right) {
        (SourceKind::DefaultSource, SourceKind::DefaultSource)
        | (SourceKind::OtherDesktopAudio, SourceKind::OtherDesktopAudio) => true,
        (
            SourceKind::CaptureDevice { node_name: left },
            SourceKind::CaptureDevice { node_name: right },
        ) => left == right,
        (SourceKind::Application(left), SourceKind::Application(right)) => {
            left.application_name == right.application_name
                && left.binary == right.binary
                && left.media_name == right.media_name
        }
        _ => false,
    }
}

fn catalog_from_listed(nodes: &[ListedNode]) -> Vec<CatalogNode> {
    nodes
        .iter()
        .map(|node| {
            let (media_class, application_name, binary) = match node.kind {
                ListedKind::Device => ("Audio/Source", String::new(), String::new()),
                ListedKind::App => (
                    "Stream/Output/Audio",
                    node.application_name.clone(),
                    node.binary.clone(),
                ),
            };
            CatalogNode {
                node_name: node.node_name.clone(),
                description: node.description.clone(),
                media_class: media_class.to_string(),
                application_name,
                binary,
                client_id: None,
                pid: None,
                omamix_owned: false,
                form_factor: node.form_factor.clone(),
                device_id: node.device_id.clone(),
                bus: node.bus.clone(),
                bluez_profile: node.bluez_profile.clone(),
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use omamix_core::eq::EQ_BANDS;
    use omamix_core::route::ListedKind;

    fn device(name: &str) -> ListedNode {
        ListedNode {
            kind: ListedKind::Device,
            node_name: name.to_string(),
            description: String::new(),
            application_name: String::new(),
            binary: String::new(),
            form_factor: String::new(),
            device_id: String::new(),
            bus: String::new(),
            bluez_profile: String::new(),
        }
    }

    fn app(name: &str, binary: &str) -> ListedNode {
        ListedNode {
            kind: ListedKind::App,
            node_name: format!("stream-{name}"),
            description: String::new(),
            application_name: name.to_string(),
            binary: binary.to_string(),
            form_factor: String::new(),
            device_id: String::new(),
            bus: String::new(),
            bluez_profile: String::new(),
        }
    }

    #[test]
    fn refresh_replaces_the_picker_list() {
        let mut picker = Picker::from_scene(Scene::empty("window"));
        picker.refresh(vec![device("node-a"), app("player", "player")], None);
        picker.select(PickerChoice::Listed(1));
        assert_eq!(picker.catalog().len(), 2);
        assert_eq!(picker.catalog()[0].node_name, "node-a");
        assert_eq!(picker.catalog()[1].application_name, "player");
        picker.refresh(vec![device("node-b")], Some("node-b".into()));
        assert_eq!(picker.catalog().len(), 1);
        assert_eq!(picker.catalog()[0].node_name, "node-b");
        assert_eq!(picker.default_source(), Some("node-b"));
        assert_eq!(picker.selected(), PickerChoice::Default);
    }

    #[test]
    fn add_and_remove_default_device_and_app() {
        let mut picker = Picker::from_scene(Scene::empty("window"));
        let now = Instant::now();
        picker.refresh(
            vec![device("node-a"), app("player", "player")],
            Some("node-a".into()),
        );
        assert!(picker.add(PickerChoice::Default, now));
        assert!(picker.add(PickerChoice::Listed(1), now));
        assert!(!picker.add(PickerChoice::Default, now));
        assert!(!picker.add(PickerChoice::Listed(0), now));
        assert_eq!(picker.scene().strips.len(), 2);
        assert!(matches!(
            picker.scene().strips[0].source,
            SourceKind::DefaultSource
        ));
        assert!(matches!(
            picker.scene().strips[1].source,
            SourceKind::Application(_)
        ));
        let app_id = picker.scene().strips[1].id.0;
        assert!(picker.remove(app_id, now));
        assert!(!picker.remove(app_id, now));
        assert_eq!(picker.scene().strips.len(), 1);
        picker.refresh(
            vec![device("node-b"), device("node-a")],
            Some("other".into()),
        );
        assert!(picker.add(PickerChoice::Listed(0), now));
        assert_eq!(picker.scene().strips.len(), 2);
    }

    #[test]
    fn changes_save_only_after_the_debounce_and_the_file_matches() {
        let dir = omamix_core::test_temp_dir(
            "picker-changes_save_only_after_the_debounce_and_the_file_matches",
        );
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("scene.toml");
        let mut picker = Picker::from_scene(Scene::empty("window"));
        let start = Instant::now();
        assert!(picker.add(PickerChoice::Default, start));
        let id = picker.scene().strips[0].id.0;
        assert!(picker.set_fader(id, -6.0, start));
        assert!(picker.set_trim(id, 3.0, start));
        assert!(picker.set_mute(id, true, start));
        assert!(picker.set_master_fader(-3.0, start));
        assert!(picker.is_dirty());
        assert!(!picker.save_due(start + Duration::from_millis(399), SCENE_SAVE_DEBOUNCE));
        let later = start + Duration::from_millis(200);
        assert!(picker.set_fader(id, -8.0, later));
        assert!(!picker.save_due(later + Duration::from_millis(399), SCENE_SAVE_DEBOUNCE));
        let due = later + SCENE_SAVE_DEBOUNCE;
        assert!(picker.save_due(due, SCENE_SAVE_DEBOUNCE));
        omamix_core::save_scene_file(&path, picker.scene()).unwrap();
        picker.mark_saved();
        assert!(!picker.is_dirty());
        assert!(!picker.save_due(due + SCENE_SAVE_DEBOUNCE, SCENE_SAVE_DEBOUNCE));
        let loaded = omamix_core::load_scene_file(&path).unwrap();
        assert_eq!(loaded.strips.len(), 1);
        assert_eq!(loaded.strips[0].fader_db, -8.0);
        assert_eq!(loaded.strips[0].input_gain_db, 3.0);
        assert!(loaded.strips[0].mute);
        assert_eq!(loaded.master.fader_db(), -3.0);
        assert!(matches!(loaded.strips[0].source, SourceKind::DefaultSource));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_remote_mute_marks_the_live_scene_dirty() {
        let mut picker = Picker::from_scene(Scene::empty("window"));
        let now = Instant::now();
        assert!(picker.add(PickerChoice::Default, now));
        let id = picker.scene().strips[0].id.0;
        picker.mark_saved();
        assert!(!picker.is_dirty());
        assert!(!picker.scene().strips[0].mute);
        assert!(picker.adopt_strip_mutes(&[(id, true)], now));
        assert!(picker.scene().strips[0].mute);
        assert!(picker.is_dirty());
        assert!(picker.save_due(now + SCENE_SAVE_DEBOUNCE, SCENE_SAVE_DEBOUNCE));
        assert!(!picker.adopt_strip_mutes(&[(id, true)], now));
    }

    fn one_strip() -> (Picker, u64, Instant) {
        let mut picker = Picker::from_scene(Scene::empty("window"));
        let now = Instant::now();
        assert!(picker.add(PickerChoice::Default, now));
        let id = picker.scene().strips[0].id.0;
        picker.mark_saved();
        (picker, id, now)
    }

    #[test]
    fn eq_band_clamps_resets_flat_and_saves() {
        let (mut picker, id, now) = one_strip();
        assert!(matches!(
            picker.set_strip_band(id, EQ_BANDS, 3.0, now),
            EditResult::Unchanged
        ));
        assert!(matches!(
            picker.set_strip_band(id, 2, 30.0, now),
            EditResult::Command(EffectCommand::StripEq {
                update: EqUpdate::Band {
                    index: 2,
                    gain_db,
                },
                ..
            }) if (gain_db - 12.0).abs() < 1.0e-5
        ));
        assert!(!picker.scene().strips[0].eq_enabled);
        assert!(matches!(
            picker.set_strip_eq_enabled(id, true, now),
            EditResult::Scene
        ));
        assert!((picker.scene().strips[0].eq.band_db()[2] - 12.0).abs() < 1.0e-5);
        assert!(matches!(
            picker.set_strip_band(id, 4, f32::NAN, now),
            EditResult::Unchanged
        ));
        assert!(matches!(
            picker.set_strip_band(id, 0, -40.0, now),
            EditResult::Command(_)
        ));
        assert!((picker.scene().strips[0].eq.band_db()[0] - (-12.0)).abs() < 1.0e-5);
        picker.set_strip_hpf_enabled(id, true, now);
        picker.set_strip_hpf_hz(id, 10_000.0, now);
        assert!(picker.scene().strips[0].eq.hpf_enabled());
        assert!((picker.scene().strips[0].eq.hpf_hz() - 400.0).abs() < 1.0e-4);
        assert!(matches!(
            picker.reset_strip_eq(id, now),
            EditResult::Command(EffectCommand::StripEq {
                update: EqUpdate::Reset,
                ..
            })
        ));
        assert_eq!(
            picker.scene().strips[0].eq,
            EqSettings::flat(picker.scene().strips[0].eq.sample_rate())
        );
        assert!(matches!(
            picker.reset_strip_eq(id, now),
            EditResult::Unchanged
        ));
        assert!(matches!(
            picker.set_master_band(1, 9.0, now),
            EditResult::Command(_)
        ));
        assert!(!picker.scene().master.eq_enabled);
        assert!(matches!(
            picker.set_master_eq_enabled(true, now),
            EditResult::Scene
        ));
        assert!(matches!(
            picker.set_master_band(1, 80.0, now),
            EditResult::Command(EffectCommand::MasterEq(EqUpdate::Band {
                index: 1,
                gain_db,
            })) if (gain_db - 12.0).abs() < 1.0e-5
        ));
        assert!(matches!(
            picker.reset_master_eq(now),
            EditResult::Command(EffectCommand::MasterEq(EqUpdate::Reset))
        ));
        assert!(!picker.scene().master.eq.hpf_enabled());
        assert_eq!(picker.scene().master.eq.band_db(), [0.0; EQ_BANDS]);
        assert!(picker.is_dirty());
        assert!(!picker.save_due(now, SCENE_SAVE_DEBOUNCE));
        let due = now + SCENE_SAVE_DEBOUNCE;
        assert!(picker.save_due(due, SCENE_SAVE_DEBOUNCE));
        picker.set_strip_band(id, 3, 6.0, due);
        picker.set_strip_comp_enabled(id, true, due);
        picker.set_master_comp_enabled(true, due);
        let dir = omamix_core::test_temp_dir("picker-eq_band_clamps_resets_flat_and_saves");
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("scene.toml");
        omamix_core::save_scene_file(&path, picker.scene()).unwrap();
        picker.mark_saved();
        assert!(!picker.is_dirty());
        let loaded = omamix_core::load_scene_file(&path).unwrap();
        assert!(loaded.strips[0].eq_enabled);
        assert!((loaded.strips[0].eq.band_db()[3] - 6.0).abs() < 1.0e-5);
        assert!(loaded.strips[0].comp.enabled());
        assert!(loaded.master.eq_enabled);
        assert!(loaded.master.comp.enabled());
        assert!(loaded.master.compressor_enabled);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn compressor_values_clamp() {
        let (mut picker, id, now) = one_strip();
        assert!(matches!(
            picker.set_strip_comp_ratio(id, 80.0, now),
            EditResult::Command(EffectCommand::StripComp {
                update: CompUpdate::Ratio(ratio),
                ..
            }) if (ratio - 20.0).abs() < 1.0e-5
        ));
        assert!(matches!(
            picker.set_strip_comp_threshold(id, 6.0, now),
            EditResult::Command(_)
        ));
        assert!((picker.scene().strips[0].comp.threshold_db() - 0.0).abs() < 1.0e-5);
        assert!(matches!(
            picker.set_strip_comp_threshold(id, -80.0, now),
            EditResult::Command(_)
        ));
        assert!((picker.scene().strips[0].comp.threshold_db() - (-60.0)).abs() < 1.0e-4);
        assert!(matches!(
            picker.set_strip_comp_attack(id, f32::NAN, now),
            EditResult::Unchanged
        ));
        assert!(matches!(
            picker.set_strip_comp_release(id, 9_000.0, now),
            EditResult::Command(_)
        ));
        assert!((picker.scene().strips[0].comp.release_ms() - 2_000.0).abs() < 1.0e-3);
        assert!(matches!(
            picker.set_master_comp_makeup(40.0, now),
            EditResult::Command(EffectCommand::MasterComp(CompUpdate::MakeupDb(db)))
                if (db - 24.0).abs() < 1.0e-5
        ));
        assert!((picker.scene().master.comp.makeup_db() - 24.0).abs() < 1.0e-5);
        assert!(
            (picker
                .scene()
                .master
                .chain
                .compressor_settings()
                .unwrap()
                .makeup_db()
                - 24.0)
                .abs()
                < 1.0e-5
        );
        assert!(picker.is_dirty());
    }

    #[test]
    fn limiter_values_clamp() {
        use omamix_core::limit::{
            LIMIT_CEILING_MAX_DB, LIMIT_CEILING_MIN_DB, LIMIT_LOOKAHEAD_MAX_MS,
            LIMIT_LOOKAHEAD_MIN_MS,
        };
        let (mut picker, _id, now) = one_strip();
        assert!(matches!(
            picker.set_master_limit_ceiling(2.0, now),
            EditResult::Command(EffectCommand::MasterLimit(LimitUpdate::CeilingDb(db)))
                if (db - LIMIT_CEILING_MAX_DB).abs() < 1.0e-5
        ));
        assert!((picker.scene().master.limit.ceiling_db() - LIMIT_CEILING_MAX_DB).abs() < 1.0e-5);
        assert!(matches!(
            picker.set_master_limit_ceiling(-40.0, now),
            EditResult::Command(_)
        ));
        assert!((picker.scene().master.limit.ceiling_db() - LIMIT_CEILING_MIN_DB).abs() < 1.0e-4);
        assert!(matches!(
            picker.set_master_limit_lookahead(25.0, now),
            EditResult::Command(EffectCommand::MasterLimit(LimitUpdate::LookaheadMs(ms)))
                if (ms - LIMIT_LOOKAHEAD_MAX_MS).abs() < 1.0e-5
        ));
        assert!(
            (picker.scene().master.limit.lookahead_ms() - LIMIT_LOOKAHEAD_MAX_MS).abs() < 1.0e-5
        );
        assert!(matches!(
            picker.set_master_limit_lookahead(-1.0, now),
            EditResult::Command(_)
        ));
        assert!(
            (picker.scene().master.limit.lookahead_ms() - LIMIT_LOOKAHEAD_MIN_MS).abs() < 1.0e-5
        );
        assert!(picker.is_dirty());
    }

    fn noise_reduction_persists_and_adds_latency_only_while_enabled() {
        let (mut picker, id, now) = one_strip();
        assert!(!picker.scene().strips[0].nr_enabled);
        assert!((picker.scene().strips[0].nr_mix - 1.0).abs() < 1.0e-6);
        assert!((picker.latency_ms(48_000, 256) - 5.0).abs() < 1.0e-4);
        assert!(picker.set_strip_nr_mix(id, 0.25, now));
        assert!((picker.scene().strips[0].nr_mix - 0.25).abs() < 1.0e-6);
        assert!((picker.latency_ms(48_000, 256) - 5.0).abs() < 1.0e-4);
        assert!(picker.set_strip_nr_enabled(id, true, now));
        let extra = omamix_core::nr::delay_samples(48_000) as f32 / 48.0;
        assert!((picker.latency_ms(48_000, 256) - (5.0 + extra)).abs() < 1.0e-3);
        assert!(!picker.set_strip_nr_enabled(id, true, now));
        assert!(picker.set_strip_nr_enabled(id, false, now));
        assert!((picker.latency_ms(48_000, 256) - 5.0).abs() < 1.0e-4);
    }

    #[test]
    fn chain_reorder_keeps_the_limiter_last_and_bypass_clears_latency() {
        noise_reduction_persists_and_adds_latency_only_while_enabled();
        let (mut picker, _id, now) = one_strip();
        assert!((picker.latency_ms(48_000, 256) - 5.0).abs() < 1.0e-4);
        assert!((picker.latency_ms(0, 0) - 5.0).abs() < 1.0e-4);
        assert!(matches!(
            picker.move_chain_block(0, 1, now),
            EditResult::Unchanged
        ));
        assert!(matches!(
            picker.move_chain_block(1, -1, now),
            EditResult::Unchanged
        ));
        assert_eq!(
            picker.scene().master.chain.kind_ids(),
            vec!["compressor", "limiter"]
        );
        let gain = EffectBlock::gain(-3.0);
        let (chain, warnings) = MasterChain::from_blocks(&[
            gain,
            EffectBlock::compressor(omamix_core::comp::CompSettings::bypass(48_000)),
            EffectBlock::limiter(omamix_core::limit::LimitSettings::master(48_000)),
        ]);
        assert!(warnings.is_empty());
        assert!(matches!(
            picker.set_master_chain(chain, now),
            EditResult::Command(_)
        ));
        assert!(matches!(
            picker.move_chain_block(0, 1, now),
            EditResult::Command(_)
        ));
        assert_eq!(
            picker.scene().master.chain.kind_ids(),
            vec!["compressor", "gain", "limiter"]
        );
        assert!(matches!(
            picker.move_chain_block(1, 1, now),
            EditResult::Unchanged
        ));
        assert_eq!(
            picker.scene().master.chain.blocks().last().unwrap().kind(),
            EffectKind::Limiter
        );
        let limiter = picker.scene().master.chain.len() - 1;
        assert!(matches!(
            picker.set_chain_bypass(limiter, true, now),
            EditResult::Command(_)
        ));
        assert!(picker.scene().master.chain.blocks()[limiter].bypassed());
        assert!((picker.latency_ms(48_000, 256) - 0.0).abs() < 1.0e-6);
        assert!(matches!(
            picker.set_chain_bypass(limiter, true, now),
            EditResult::Unchanged
        ));
        assert!(picker.is_dirty());
        let dir = omamix_core::test_temp_dir(
            "picker-chain_reorder_keeps_the_limiter_last_and_bypass_clears_latency",
        );
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("scene.toml");
        omamix_core::save_scene_file(&path, picker.scene()).unwrap();
        let loaded = omamix_core::load_scene_file(&path).unwrap();
        assert_eq!(
            loaded.master.chain.kind_ids(),
            picker.scene().master.chain.kind_ids()
        );
        assert!(loaded.master.chain.blocks()[limiter].bypassed());
        picker.mark_saved();
        assert!(!picker.is_dirty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn turning_the_eq_off_keeps_the_bands_and_requests_a_flat_publish() {
        let (mut picker, id, now) = one_strip();
        picker.set_strip_band(id, 5, 3.0, now);
        picker.set_strip_eq_enabled(id, true, now);
        assert!(matches!(
            picker.set_strip_eq_enabled(id, false, now),
            EditResult::Command(EffectCommand::StripEq {
                update: EqUpdate::Reset,
                ..
            })
        ));
        assert!(!picker.scene().strips[0].eq_enabled);
        assert!((picker.scene().strips[0].eq.band_db()[5] - 3.0).abs() < 1.0e-5);
        picker.set_master_band(6, -2.0, now);
        picker.set_master_eq_enabled(true, now);
        assert!(matches!(
            picker.set_master_eq_enabled(false, now),
            EditResult::Command(EffectCommand::MasterEq(EqUpdate::Reset))
        ));
        assert!(!picker.scene().master.eq_enabled);
        assert!((picker.scene().master.eq.band_db()[6] - (-2.0)).abs() < 1.0e-5);
    }

    #[test]
    fn add_other_desktop_from_picker_at_most_once() {
        let mut picker = Picker::from_scene(Scene::empty("window"));
        let now = Instant::now();
        assert!(picker.add(PickerChoice::OtherDesktop, now));
        assert!(!picker.add(PickerChoice::OtherDesktop, now));
        assert_eq!(picker.scene().strips.len(), 1);
        assert!(matches!(
            picker.scene().strips[0].source,
            SourceKind::OtherDesktopAudio
        ));
        assert_eq!(picker.scene().strips[0].name, "other");
    }

    #[test]
    fn set_pan_clamps_marks_dirty_and_returns_command() {
        let (mut picker, id, now) = one_strip();
        assert_eq!(
            picker.set_pan(id, 0.5, now),
            Some(StripParamUpdate::Pan(0.5))
        );
        assert!((picker.scene().strips[0].pan - 0.5).abs() < 1.0e-6);
        assert!(picker.is_dirty());
        assert!(picker.set_pan(id, 0.5, now).is_none());
        assert_eq!(
            picker.set_pan(id, 3.0, now),
            Some(StripParamUpdate::Pan(1.0))
        );
        assert_eq!(
            picker.set_pan(id, f32::NAN, now),
            Some(StripParamUpdate::Pan(0.0))
        );
        let dir =
            omamix_core::test_temp_dir("picker-set_pan_clamps_marks_dirty_and_returns_command");
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("scene.toml");
        omamix_core::save_scene_file(&path, picker.scene()).unwrap();
        let loaded = omamix_core::load_scene_file(&path).unwrap();
        assert!((loaded.strips[0].pan - 0.0).abs() < 1.0e-6);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn enabling_listen_leaves_an_empty_sink_empty() {
        let (mut picker, _id, now) = one_strip();
        assert!(picker.scene().master.monitor_sink.is_empty());
        assert!(picker.set_monitor_mix(true, now));
        assert!(picker.scene().master.monitor_mix);
        assert!(picker.scene().master.monitor_sink.is_empty());
        assert!(picker.set_monitor_sink("desk", now));
        assert_eq!(picker.scene().master.monitor_sink, "desk");
        assert!(picker.is_dirty());
    }

    #[test]
    fn ducking_edits_mark_the_scene_dirty_and_keep_latency() {
        let (mut picker, id, now) = one_strip();
        let before = picker.latency_ms(48_000, 256);
        assert!(!picker.scene().ducking.enabled());
        assert!(picker.set_duck_enabled(true, now));
        assert!(picker.is_dirty());
        assert!(picker.scene().ducking.enabled());
        assert!(!picker.set_duck_enabled(true, now));
        assert!(picker.set_duck_threshold(-18.0, now));
        assert!(picker.set_duck_depth(12.0, now));
        assert!(picker.set_duck_attack(15.0, now));
        assert!(picker.set_duck_release(300.0, now));
        assert!(picker.set_duck_hold(100.0, now));
        assert!(picker.set_duck_sidechain("default", now));
        assert!(picker.set_duck_exclude(id, true, now));
        assert!((picker.scene().ducking.threshold_db() - (-18.0)).abs() < 1.0e-5);
        assert!((picker.scene().ducking.depth_db() - 12.0).abs() < 1.0e-5);
        assert_eq!(picker.scene().ducking.sidechain(), "default");
        assert!(picker.scene().strips[0].duck_exclude);
        assert!((picker.latency_ms(48_000, 256) - before).abs() < 1.0e-6);
        picker.mark_saved();
        assert!(!picker.is_dirty());
    }

    #[test]
    fn set_route_only_changes_an_application_strip() {
        use omamix_core::route::RouteKey;
        let mut scene = Scene::empty("t");
        scene.strips.push(Strip::new(
            1,
            "browser",
            SourceKind::Application(RouteKey::new("browser", "browser")),
        ));
        scene
            .strips
            .push(Strip::new(2, "default", SourceKind::DefaultSource));
        let sink = scene.master.monitor_sink.clone();
        let mut picker = Picker::from_scene(scene);
        let now = Instant::now();
        assert!(picker.set_route(1, true, now));
        assert!(picker.scene().strips[0].route_to_omamix);
        assert!(!picker.set_route(1, true, now));
        assert!(picker.set_route(1, false, now));
        assert!(!picker.scene().strips[0].route_to_omamix);
        assert!(!picker.set_route(2, true, now));
        assert!(!picker.scene().strips[1].route_to_omamix);
        assert_eq!(picker.scene().master.monitor_sink, sink);
    }

    #[test]
    fn loudness_start_keeps_retarget_latch_and_absent_device_strip() {
        let mut scene = Scene::empty("t");
        scene.strips.push(Strip::new(
            1,
            "mic",
            SourceKind::CaptureDevice {
                node_name: "missing-node".to_string(),
            },
        ));
        scene.strips[0].listen_exclude = true;
        let source_before = scene.strips[0].source.clone();
        let mut picker = Picker::from_scene(scene);
        picker.retargeted = true;
        let now = Instant::now();
        let warnings = picker
            .apply_loudness_start(LoudnessStart::Stream, now)
            .unwrap();
        assert!(warnings.is_empty());
        assert!(picker.retargeted);
        assert_eq!(picker.scene().strips[0].source, source_before);
        assert!(picker.scene().master.comp.enabled());
        assert!(picker.scene().master.show_lufs);
        assert!(picker.scene().strips[0].listen_exclude);
    }

    #[test]
    fn apply_auto_routes_creates_a_strip_once() {
        let mut scene = Scene::empty("window");
        scene
            .auto_route
            .push(AutoRouteRule::for_app("player", "player"));
        let mut picker = Picker::from_scene(scene);
        let now = Instant::now();
        assert!(!picker.apply_auto_routes(now));
        assert!(!picker.is_dirty());
        assert!(picker.scene().strips.is_empty());
        picker.refresh(vec![app("player", "player")], None);
        assert!(picker.apply_auto_routes(now));
        assert!(picker.is_dirty());
        assert_eq!(picker.scene().strips.len(), 1);
        assert!(matches!(
            picker.scene().strips[0].source,
            SourceKind::Application(_)
        ));
        picker.mark_saved();
        assert!(!picker.apply_auto_routes(now));
        assert!(!picker.is_dirty());
    }

    #[test]
    fn set_auto_route_adds_reenables_and_removes_only_exact_rules() {
        use omamix_core::route::RouteKey;
        let mut scene = Scene::empty("t");
        scene.strips.push(Strip::new(
            1,
            "player",
            SourceKind::Application(RouteKey::new("player", "player-bin")),
        ));
        scene
            .strips
            .push(Strip::new(2, "default", SourceKind::DefaultSource));
        let mut picker = Picker::from_scene(scene);
        let now = Instant::now();
        assert!(!picker.set_auto_route(2, true, now));
        assert!(picker.scene().auto_route.is_empty());
        assert!(picker.set_auto_route(1, true, now));
        assert_eq!(picker.scene().auto_route.len(), 1);
        assert!(picker.auto_route_on(1));
        assert!(!picker.set_auto_route(1, true, now));
        assert_eq!(picker.scene().auto_route.len(), 1);
        picker.scene.auto_route[0].enabled = false;
        assert!(!picker.auto_route_on(1));
        assert!(picker.set_auto_route(1, true, now));
        assert_eq!(picker.scene().auto_route.len(), 1);
        assert!(picker.scene().auto_route[0].enabled);
        let mut broad = AutoRouteRule::for_app("player", "player-bin");
        broad.application_name.clear();
        picker.scene.auto_route.insert(0, broad);
        assert!(picker.set_auto_route(1, false, now));
        assert_eq!(picker.scene().auto_route.len(), 1);
        assert!(picker.scene().auto_route[0].application_name.is_empty());
        assert_eq!(picker.scene().auto_route[0].binary, "player-bin");
        assert!(!picker.set_auto_route(1, false, now));
    }

    #[test]
    fn replace_scene_clears_auto_route_memory() {
        let mut scene = Scene::empty("t");
        scene
            .auto_route
            .push(AutoRouteRule::for_app("player", "player"));
        let mut picker = Picker::from_scene(scene);
        let now = Instant::now();
        picker.refresh(vec![app("player", "player")], None);
        assert!(picker.apply_auto_routes(now));
        let id = picker.scene().strips[0].id.0;
        assert!(picker.remove(id, now));
        assert!(!picker.apply_auto_routes(now));
        assert!(picker.scene().strips.is_empty());
        let mut again = Scene::empty("t");
        again
            .auto_route
            .push(AutoRouteRule::for_app("player", "player"));
        picker.replace_scene(again, now);
        assert!(picker.apply_auto_routes(now));
        assert_eq!(picker.scene().strips.len(), 1);
    }

    #[test]
    fn auto_route_on_is_only_an_enabled_exact_rule() {
        use omamix_core::route::RouteKey;
        let mut scene = Scene::empty("t");
        scene.strips.push(Strip::new(
            1,
            "player",
            SourceKind::Application(RouteKey::new("player", "player-bin")),
        ));
        scene
            .strips
            .push(Strip::new(2, "mic", SourceKind::DefaultSource));
        let mut broad = AutoRouteRule::for_app("player", "player-bin");
        broad.application_name.clear();
        scene.auto_route.push(broad);
        let picker = Picker::from_scene(scene);
        assert!(!picker.auto_route_on(1));
        assert!(!picker.auto_route_on(2));

        let mut scene = Scene::empty("t");
        scene.strips.push(Strip::new(
            1,
            "player",
            SourceKind::Application(RouteKey::new("player", "player-bin")),
        ));
        let mut disabled = AutoRouteRule::for_app("Player", "Player-Bin");
        disabled.enabled = false;
        scene.auto_route.push(disabled);
        let picker = Picker::from_scene(scene);
        assert!(!picker.auto_route_on(1));

        let mut scene = Scene::empty("t");
        scene.strips.push(Strip::new(
            1,
            "player",
            SourceKind::Application(RouteKey::new("player", "player-bin")),
        ));
        let mut named = AutoRouteRule::for_app("player", "player-bin");
        named.node_name = "out".into();
        scene.auto_route.push(named);
        let picker = Picker::from_scene(scene);
        assert!(!picker.auto_route_on(1));

        let mut scene = Scene::empty("t");
        scene.strips.push(Strip::new(
            1,
            "player",
            SourceKind::Application(RouteKey::new("player", "player-bin")),
        ));
        scene
            .auto_route
            .push(AutoRouteRule::for_app("Player", "Player-Bin"));
        let picker = Picker::from_scene(scene);
        assert!(picker.auto_route_on(1));
    }

    #[test]
    fn add_offer_respects_strip_cap_and_route_flag() {
        let mut picker = Picker::from_scene(Scene::empty("t"));
        let now = Instant::now();
        for index in 0..STRIP_SLOT_COUNT {
            picker.scene.strips.push(Strip::new(
                (index + 1) as u64,
                "fill",
                SourceKind::DefaultSource,
            ));
        }
        picker.observe_offers(true);
        picker.refresh(vec![app("New", "new-bin")], None);
        picker.observe_offers(true);
        let key = picker.offers()[0].key.clone();
        assert!(!picker.offers().is_empty());
        assert!(!picker.add_offer(key.clone(), false, now));
        picker.scene.strips.pop();
        assert!(picker.add_offer(key, true, now));
        let strip = picker.scene().strips.last().unwrap();
        assert!(matches!(
            &strip.source,
            SourceKind::Application(key) if key.binary == "new-bin"
        ));
        assert!(strip.route_to_omamix);
    }

    #[test]
    fn replace_scene_before_catalog_ready_does_not_flood_offers() {
        let mut picker = Picker::from_scene(Scene::empty("t"));
        let now = Instant::now();
        picker.replace_scene(Scene::empty("loaded"), now);
        picker.refresh(
            vec![app("Player", "player-bin"), app("Browser", "browser-bin")],
            None,
        );
        picker.observe_offers(true);
        assert!(picker.offers().is_empty());
        picker.refresh(
            vec![
                app("Player", "player-bin"),
                app("Browser", "browser-bin"),
                app("New", "new-bin"),
            ],
            None,
        );
        picker.observe_offers(true);
        assert_eq!(picker.offers().len(), 1);
    }

    #[test]
    fn replace_scene_clears_pending_offer_for_loaded_app() {
        use omamix_core::route::RouteKey;

        let mut picker = Picker::from_scene(Scene::empty("t"));
        let now = Instant::now();
        picker.observe_offers(true);
        picker.refresh(vec![app("Player", "player-bin")], None);
        picker.observe_offers(true);
        assert_eq!(picker.offers().len(), 1);
        let mut loaded = Scene::empty("t");
        loaded.strips.push(Strip::new(
            1,
            "Player",
            SourceKind::Application(RouteKey::new("Player", "player-bin")),
        ));
        picker.replace_scene(loaded, now);
        assert!(picker.offers().is_empty());
    }
}
