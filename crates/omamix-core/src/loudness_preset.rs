//! Built-in loudness starting presets for the master compressor and limiter.
//!
//! These set no strip level, fader, trim, or routing. Integrated loudness
//! depends on input level, mic gain, and how dynamic speech or music is. The
//! -14 and -16 LUFS figures are commonly cited platform targets and may
//! change. Shapes are not measured by ear or against a broadcast meter
//! (UNVERIFIED).
//!
//! The limiter ceiling becomes the stricter of the ceiling already stored
//! and this preset's -1 dBTP. A ceiling below -1 dBTP stays.

use crate::effect::{EffectBlock, EffectKind, MASTER_CHAIN_CAP, MasterChain};
use crate::graph::MasterBus;

/// Why a loudness start could not be applied to the master chain.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LoudnessApplyError {
    ChainAtCapacity,
}

/// Stream-oriented or voice-oriented loudness starting preset.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LoudnessStart {
    Stream,
    Voice,
}

/// Documented targets and stored compressor and limiter numbers for one preset.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LoudnessStartSpec {
    pub target_lufs: f32,
    pub threshold_db: f32,
    pub ratio: f32,
    pub attack_ms: f32,
    pub release_ms: f32,
    pub knee_db: f32,
    pub makeup_db: f32,
    pub ceiling_dbtp: f32,
    pub lookahead_ms: f32,
}

impl LoudnessStart {
    pub const ALL: [LoudnessStart; 2] = [LoudnessStart::Stream, LoudnessStart::Voice];

    /// Combo label for the preset list.
    pub fn label(self) -> &'static str {
        match self {
            Self::Stream => "Stream start -14 LUFS (built-in)",
            Self::Voice => "Voice start -16 LUFS (built-in)",
        }
    }

    /// Fixed numbers for this preset.
    pub fn spec(self) -> LoudnessStartSpec {
        match self {
            Self::Stream => LoudnessStartSpec {
                target_lufs: -14.0,
                threshold_db: -18.0,
                ratio: 3.0,
                attack_ms: 10.0,
                release_ms: 150.0,
                knee_db: 6.0,
                makeup_db: 4.0,
                ceiling_dbtp: -1.0,
                lookahead_ms: 5.0,
            },
            Self::Voice => LoudnessStartSpec {
                target_lufs: -16.0,
                threshold_db: -18.0,
                ratio: 3.0,
                attack_ms: 10.0,
                release_ms: 150.0,
                knee_db: 6.0,
                makeup_db: 2.0,
                ceiling_dbtp: -1.0,
                lookahead_ms: 5.0,
            },
        }
    }

    /// Apply this preset to the master bus only. Returns chain rebuild warnings.
    pub fn apply(self, master: &mut MasterBus) -> Result<Vec<String>, LoudnessApplyError> {
        let blocks = master.chain.blocks();
        let has_comp = blocks
            .iter()
            .any(|block| block.kind() == EffectKind::Compressor);
        let has_lim = blocks
            .iter()
            .any(|block| block.kind() == EffectKind::Limiter);
        if !has_comp || !has_lim {
            let extra = usize::from(!has_comp) + usize::from(!has_lim);
            if blocks.len().saturating_add(extra) > MASTER_CHAIN_CAP {
                return Err(LoudnessApplyError::ChainAtCapacity);
            }
        }

        let spec = self.spec();
        let mut current = master.limit.ceiling_db().min(master.limiter_ceiling_dbtp);
        if let Some(settings) = master.chain.limiter_settings() {
            current = current.min(settings.ceiling_db());
        }
        let ceiling = current.min(spec.ceiling_dbtp);
        master.comp.set_threshold_db(spec.threshold_db);
        master.comp.set_ratio(spec.ratio);
        master.comp.set_attack_ms(spec.attack_ms);
        master.comp.set_release_ms(spec.release_ms);
        master.comp.set_knee_db(spec.knee_db);
        master.comp.set_makeup_db(spec.makeup_db);
        master.comp.set_enabled(true);
        master.limit.set_ceiling_db(ceiling);
        master.limit.set_lookahead_ms(spec.lookahead_ms);
        master.limit.set_enabled(true);
        master.compressor_enabled = true;
        master.limiter_enabled = true;
        master.limiter_ceiling_dbtp = master.limit.ceiling_db();
        master.show_lufs = true;

        let warnings = if has_comp && has_lim {
            Vec::new()
        } else {
            let mut rebuilt: Vec<EffectBlock> = blocks.to_vec();
            if !has_comp {
                rebuilt.insert(0, EffectBlock::compressor(master.comp));
            }
            if !has_lim {
                rebuilt.push(EffectBlock::limiter(master.limit));
            }
            let (chain, warnings) = MasterChain::from_blocks(&rebuilt);
            master.chain = chain;
            warnings
        };

        let comp_index = master
            .chain
            .blocks()
            .iter()
            .position(|block| block.kind() == EffectKind::Compressor);
        let lim_index = master
            .chain
            .blocks()
            .iter()
            .position(|block| block.kind() == EffectKind::Limiter);
        if let Some(index) = comp_index {
            master.chain.set_bypass(index, false);
        }
        if let Some(index) = lim_index {
            master.chain.set_bypass(index, false);
        }
        master.sync_chain_params();
        Ok(warnings)
    }

    /// When `pick` is one of the built-in tail entries, return that preset.
    pub fn from_list_index(len: usize, pick: usize) -> Option<Self> {
        if len < Self::ALL.len() || pick >= len {
            return None;
        }
        pick.checked_sub(len - Self::ALL.len())
            .map(|index| Self::ALL[index])
    }
}

/// User preset names first, then built-in labels in [`LoudnessStart::ALL`] order.
pub fn with_built_ins(user: Vec<String>) -> Vec<String> {
    let mut names = user;
    for start in LoudnessStart::ALL {
        names.push(start.label().to_string());
    }
    names
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::comp::{
        COMP_ATTACK_MAX_MS, COMP_ATTACK_MIN_MS, COMP_KNEE_MAX_DB, COMP_KNEE_MIN_DB,
        COMP_MAKEUP_MAX_DB, COMP_MAKEUP_MIN_DB, COMP_RATIO_MAX, COMP_RATIO_MIN,
        COMP_RELEASE_MAX_MS, COMP_RELEASE_MIN_MS, COMP_THRESHOLD_MAX_DB, COMP_THRESHOLD_MIN_DB,
        CompSettings,
    };
    use crate::graph::{Scene, Strip};
    use crate::limit::{
        LIMIT_CEILING_MAX_DB, LIMIT_CEILING_MIN_DB, LIMIT_LOOKAHEAD_MAX_MS, LIMIT_LOOKAHEAD_MIN_MS,
        LimitSettings,
    };
    use crate::scene_file::{scene_from_toml, scene_to_toml};

    #[test]
    fn labels_are_unique_and_name_their_target() {
        for start in LoudnessStart::ALL {
            let label = start.label();
            assert!(!label.is_empty());
            assert!(!label.contains('\u{2014}'));
        }
        let stream = LoudnessStart::Stream.label();
        let voice = LoudnessStart::Voice.label();
        assert_ne!(stream, voice);
        assert!(stream.contains("-14"));
        assert!(voice.contains("-16"));
    }

    #[test]
    fn spec_values_are_inside_every_range() {
        for start in LoudnessStart::ALL {
            let spec = start.spec();
            assert!(spec.threshold_db.is_finite());
            assert!((COMP_THRESHOLD_MIN_DB..=COMP_THRESHOLD_MAX_DB).contains(&spec.threshold_db));
            assert!(spec.ratio.is_finite());
            assert!((COMP_RATIO_MIN..=COMP_RATIO_MAX).contains(&spec.ratio));
            assert!(spec.attack_ms.is_finite());
            assert!((COMP_ATTACK_MIN_MS..=COMP_ATTACK_MAX_MS).contains(&spec.attack_ms));
            assert!(spec.release_ms.is_finite());
            assert!((COMP_RELEASE_MIN_MS..=COMP_RELEASE_MAX_MS).contains(&spec.release_ms));
            assert!(spec.knee_db.is_finite());
            assert!((COMP_KNEE_MIN_DB..=COMP_KNEE_MAX_DB).contains(&spec.knee_db));
            assert!(spec.makeup_db.is_finite());
            assert!((COMP_MAKEUP_MIN_DB..=COMP_MAKEUP_MAX_DB).contains(&spec.makeup_db));
            assert!(spec.ceiling_dbtp.is_finite());
            assert!((LIMIT_CEILING_MIN_DB..=LIMIT_CEILING_MAX_DB).contains(&spec.ceiling_dbtp));
            assert!(spec.ceiling_dbtp <= -1.0);
            assert!(spec.lookahead_ms.is_finite());
            assert!((LIMIT_LOOKAHEAD_MIN_MS..=LIMIT_LOOKAHEAD_MAX_MS).contains(&spec.lookahead_ms));
            assert!(spec.lookahead_ms > 0.0);
        }
    }

    fn master_after_apply(start: LoudnessStart) -> MasterBus {
        let mut master = MasterBus::default();
        start.apply(&mut master).unwrap();
        master
    }

    #[test]
    fn apply_stores_values_without_clamping() {
        for start in LoudnessStart::ALL {
            let spec = start.spec();
            let master = master_after_apply(start);
            assert_eq!(master.comp.threshold_db(), spec.threshold_db);
            assert_eq!(master.comp.ratio(), spec.ratio);
            assert_eq!(master.comp.attack_ms(), spec.attack_ms);
            assert_eq!(master.comp.release_ms(), spec.release_ms);
            assert_eq!(master.comp.knee_db(), spec.knee_db);
            assert_eq!(master.comp.makeup_db(), spec.makeup_db);
            assert!(master.comp.enabled());
            assert_eq!(master.limit.ceiling_db(), spec.ceiling_dbtp);
            assert_eq!(master.limit.lookahead_ms(), spec.lookahead_ms);
            assert!(master.limit.enabled());
            assert!(master.compressor_enabled);
            assert!(master.limiter_enabled);
            assert_eq!(master.limiter_ceiling_dbtp, spec.ceiling_dbtp);
            assert!(master.show_lufs);
        }
    }

    fn preset_ceiling(master: &MasterBus) -> f32 {
        let stored = master.limit.ceiling_db();
        assert_eq!(master.limiter_ceiling_dbtp, stored);
        assert_eq!(
            master.chain.limiter_settings().unwrap().ceiling_db(),
            stored
        );
        stored
    }

    #[test]
    fn apply_keeps_a_stricter_ceiling() {
        for start in LoudnessStart::ALL {
            let mut master = MasterBus::default();
            master.limit.set_ceiling_db(-3.0);
            master.limiter_ceiling_dbtp = -3.0;
            master.sync_chain_params();
            let spec = start.spec();
            start.apply(&mut master).unwrap();
            assert_eq!(preset_ceiling(&master), -3.0);
            assert!(master.limit.enabled());
            assert!(master.limiter_enabled);
            assert_eq!(master.limit.lookahead_ms(), spec.lookahead_ms);
            assert_eq!(master.comp.makeup_db(), spec.makeup_db);
            assert!(master.show_lufs);
            start.apply(&mut master).unwrap();
            assert_eq!(preset_ceiling(&master), -3.0);
        }
    }

    #[test]
    fn apply_tightens_a_looser_ceiling() {
        for start in LoudnessStart::ALL {
            let mut master = MasterBus::default();
            master.limit.set_ceiling_db(-0.5);
            master.limiter_ceiling_dbtp = -0.5;
            master.sync_chain_params();
            start.apply(&mut master).unwrap();
            assert_eq!(preset_ceiling(&master), start.spec().ceiling_dbtp);
            assert_eq!(preset_ceiling(&master), -1.0);
        }
    }

    #[test]
    fn apply_is_idempotent() {
        for start in LoudnessStart::ALL {
            let mut master = MasterBus::default();
            start.apply(&mut master).unwrap();
            let once = master.clone();
            let warnings = start.apply(&mut master).unwrap();
            assert!(warnings.is_empty());
            assert_eq!(master, once);
        }
    }

    #[test]
    fn apply_leaves_levels_and_other_master_fields_alone() {
        let mut master = MasterBus::default();
        master.set_fader_db(3.0);
        master.set_listen_trim_db(-6.0);
        master.eq_enabled = true;
        let _ = master.eq.set_band(2, 4.0);
        master.monitor_mix = true;
        master.monitor_sink = "sink-a".to_string();
        master.show_scope = true;
        master.publish_mix_minus = true;
        let before = master.clone();
        LoudnessStart::Stream.apply(&mut master).unwrap();
        assert_eq!(master.fader_db(), before.fader_db());
        assert_eq!(master.listen_trim_db(), before.listen_trim_db());
        assert_eq!(master.eq_enabled, before.eq_enabled);
        assert_eq!(master.eq, before.eq);
        assert_eq!(master.monitor_mix, before.monitor_mix);
        assert_eq!(master.monitor_sink, before.monitor_sink);
        assert_eq!(master.show_scope, before.show_scope);
        assert_eq!(master.publish_mix_minus, before.publish_mix_minus);
    }

    #[test]
    fn apply_keeps_sample_rate() {
        let mut master = MasterBus::default();
        master.comp.set_sample_rate(44_100);
        master.limit.set_sample_rate(44_100);
        LoudnessStart::Voice.apply(&mut master).unwrap();
        assert_eq!(master.comp.sample_rate(), 44_100);
        assert_eq!(master.limit.sample_rate(), 44_100);
    }

    #[test]
    fn apply_unbypasses_default_chain_blocks() {
        let mut master = MasterBus::default();
        master.chain.set_bypass(0, true);
        master.chain.set_bypass(1, true);
        LoudnessStart::Stream.apply(&mut master).unwrap();
        let blocks = master.chain.blocks();
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0].kind(), EffectKind::Compressor);
        assert!(!blocks[0].bypassed());
        assert_eq!(blocks[1].kind(), EffectKind::Limiter);
        assert!(!blocks[1].bypassed());
        assert_eq!(master.chain.compressor_settings(), Some(master.comp));
        assert_eq!(master.chain.limiter_settings(), Some(master.limit));
    }

    #[test]
    fn apply_keeps_gain_block_and_order() {
        let comp = CompSettings::bypass(48_000);
        let limit = LimitSettings::master(48_000);
        let gain = EffectBlock::gain(3.0);
        let (chain, warnings) = MasterChain::from_blocks(&[
            EffectBlock::compressor(comp),
            gain,
            EffectBlock::limiter(limit),
        ]);
        assert!(warnings.is_empty());
        let mut master = MasterBus::default();
        master.chain = chain;
        let gain_before = master.chain.blocks()[1];
        let warnings = LoudnessStart::Voice.apply(&mut master).unwrap();
        assert!(warnings.is_empty());
        let blocks = master.chain.blocks();
        assert_eq!(blocks.len(), 3);
        assert_eq!(blocks[0].kind(), EffectKind::Compressor);
        assert_eq!(blocks[1].kind(), EffectKind::Gain);
        assert_eq!(blocks[1], gain_before);
        assert_eq!(blocks[2].kind(), EffectKind::Limiter);
    }

    #[test]
    fn apply_inserts_missing_compressor() {
        let limit = LimitSettings::master(48_000);
        let gain = EffectBlock::gain(-2.0);
        let (chain, _) = MasterChain::from_blocks(&[gain, EffectBlock::limiter(limit)]);
        let mut master = MasterBus::default();
        master.chain = chain;
        let gain_before = master.chain.blocks()[0];
        let warnings = LoudnessStart::Stream.apply(&mut master).unwrap();
        assert!(warnings.is_empty());
        let blocks = master.chain.blocks();
        assert_eq!(blocks.len(), 3);
        assert_eq!(blocks[0].kind(), EffectKind::Compressor);
        assert!(!blocks[0].bypassed());
        assert_eq!(blocks[1], gain_before);
        assert_eq!(blocks[2].kind(), EffectKind::Limiter);
    }

    #[test]
    fn apply_inserts_missing_limiter() {
        let comp = CompSettings::bypass(48_000);
        let gain = EffectBlock::gain(1.5);
        let (chain, _) = MasterChain::from_blocks(&[EffectBlock::compressor(comp), gain]);
        let mut master = MasterBus::default();
        master.chain = chain;
        let warnings = LoudnessStart::Voice.apply(&mut master).unwrap();
        assert!(warnings.is_empty());
        let blocks = master.chain.blocks();
        assert_eq!(blocks.len(), 3);
        assert_eq!(blocks[0].kind(), EffectKind::Compressor);
        assert_eq!(blocks[1].kind(), EffectKind::Gain);
        assert_eq!(blocks[2].kind(), EffectKind::Limiter);
        assert!(!blocks[2].bypassed());
    }

    #[test]
    fn apply_refuses_when_insert_would_drop_a_gain_block() {
        let gains: Vec<EffectBlock> = (0..8)
            .map(|index| EffectBlock::gain(index as f32))
            .collect();
        let (chain, warnings) = MasterChain::from_blocks(&gains);
        assert!(warnings.is_empty());
        let mut master = MasterBus::default();
        master.chain = chain;
        let before = master.clone();
        assert_eq!(
            LoudnessStart::Stream.apply(&mut master),
            Err(LoudnessApplyError::ChainAtCapacity)
        );
        assert_eq!(master, before);
    }

    #[test]
    fn voice_is_two_db_under_stream() {
        let stream = LoudnessStart::Stream.spec();
        let voice = LoudnessStart::Voice.spec();
        assert_eq!(
            stream.makeup_db - voice.makeup_db,
            stream.target_lufs - voice.target_lufs
        );
        assert_eq!(stream.makeup_db - voice.makeup_db, 2.0);
        assert_eq!(stream.threshold_db, voice.threshold_db);
        assert_eq!(stream.ratio, voice.ratio);
        assert_eq!(stream.attack_ms, voice.attack_ms);
        assert_eq!(stream.release_ms, voice.release_ms);
        assert_eq!(stream.knee_db, voice.knee_db);
        assert_eq!(stream.ceiling_dbtp, voice.ceiling_dbtp);
        assert_eq!(stream.lookahead_ms, voice.lookahead_ms);
    }

    #[test]
    fn applied_master_round_trips_through_toml() {
        for start in LoudnessStart::ALL {
            let mut scene = Scene::empty("x");
            scene.strips.push(Strip::new(
                1,
                "mic",
                crate::route::SourceKind::DefaultSource,
            ));
            start.apply(&mut scene.master).unwrap();
            let text = scene_to_toml(&scene).unwrap();
            let loaded = scene_from_toml(&text).unwrap();
            assert_eq!(loaded.master, scene.master);
            assert_eq!(loaded.strips, scene.strips);
            let again = scene_to_toml(&loaded).unwrap();
            assert_eq!(again, text);
        }
    }

    #[test]
    fn list_index_dispatch() {
        assert_eq!(
            LoudnessStart::from_list_index(2, 0),
            Some(LoudnessStart::Stream)
        );
        assert_eq!(
            LoudnessStart::from_list_index(2, 1),
            Some(LoudnessStart::Voice)
        );
        assert_eq!(LoudnessStart::from_list_index(5, 0), None);
        assert_eq!(LoudnessStart::from_list_index(5, 1), None);
        assert_eq!(LoudnessStart::from_list_index(5, 2), None);
        assert_eq!(
            LoudnessStart::from_list_index(5, 3),
            Some(LoudnessStart::Stream)
        );
        assert_eq!(
            LoudnessStart::from_list_index(5, 4),
            Some(LoudnessStart::Voice)
        );
        assert_eq!(LoudnessStart::from_list_index(5, 5), None);
        assert_eq!(LoudnessStart::from_list_index(1, 0), None);
        assert_eq!(LoudnessStart::from_list_index(0, 0), None);
    }

    #[test]
    fn with_built_ins_appends_after_user_names() {
        let builtin = LoudnessStart::Stream.label();
        let user = vec!["a".to_string(), builtin.to_string(), "c".to_string()];
        let names = with_built_ins(user.clone());
        assert_eq!(&names[..3], user.as_slice());
        assert_eq!(names[3], LoudnessStart::Stream.label());
        assert_eq!(names[4], LoudnessStart::Voice.label());
        assert_eq!(LoudnessStart::from_list_index(3, 0), None);
    }
}
