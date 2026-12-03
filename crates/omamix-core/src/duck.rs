use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

use crate::db;

pub const DUCK_THRESHOLD_DEFAULT_DB: f32 = -24.0;
pub const DUCK_THRESHOLD_MIN_DB: f32 = -60.0;
pub const DUCK_THRESHOLD_MAX_DB: f32 = 0.0;

pub const DUCK_DEPTH_DEFAULT_DB: f32 = 10.0;
pub const DUCK_DEPTH_MIN_DB: f32 = 0.0;
pub const DUCK_DEPTH_MAX_DB: f32 = 24.0;

pub const DUCK_ATTACK_DEFAULT_MS: f32 = 10.0;
pub const DUCK_ATTACK_MIN_MS: f32 = 0.1;
pub const DUCK_ATTACK_MAX_MS: f32 = 500.0;

pub const DUCK_RELEASE_DEFAULT_MS: f32 = 200.0;
pub const DUCK_RELEASE_MIN_MS: f32 = 1.0;
pub const DUCK_RELEASE_MAX_MS: f32 = 2_000.0;

pub const DUCK_HOLD_DEFAULT_MS: f32 = 250.0;
pub const DUCK_HOLD_MIN_MS: f32 = 0.0;
pub const DUCK_HOLD_MAX_MS: f32 = 2_000.0;

pub const DUCK_SIDECHAIN_NONE: u32 = u32::MAX;

const DEPTH_MATCH_DB: f32 = 0.05;
const SINE_MATCH_DB: f32 = 1.0;

#[derive(Clone, Debug, PartialEq)]
pub struct Ducking {
    enabled: bool,
    threshold_db: f32,
    depth_db: f32,
    attack_ms: f32,
    release_ms: f32,
    hold_ms: f32,
    sidechain: String,
}

impl Ducking {
    pub fn off() -> Self {
        Self {
            enabled: false,
            threshold_db: DUCK_THRESHOLD_DEFAULT_DB,
            depth_db: DUCK_DEPTH_DEFAULT_DB,
            attack_ms: DUCK_ATTACK_DEFAULT_MS,
            release_ms: DUCK_RELEASE_DEFAULT_MS,
            hold_ms: DUCK_HOLD_DEFAULT_MS,
            sidechain: String::new(),
        }
    }

    pub fn enabled(&self) -> bool {
        self.enabled
    }

    pub fn threshold_db(&self) -> f32 {
        self.threshold_db
    }

    pub fn depth_db(&self) -> f32 {
        self.depth_db
    }

    pub fn attack_ms(&self) -> f32 {
        self.attack_ms
    }

    pub fn release_ms(&self) -> f32 {
        self.release_ms
    }

    pub fn hold_ms(&self) -> f32 {
        self.hold_ms
    }

    pub fn sidechain(&self) -> &str {
        &self.sidechain
    }

    pub fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
    }

    pub fn set_threshold_db(&mut self, threshold_db: f32) {
        self.threshold_db = sanitize_range(
            threshold_db,
            DUCK_THRESHOLD_MIN_DB,
            DUCK_THRESHOLD_MAX_DB,
            DUCK_THRESHOLD_DEFAULT_DB,
        );
    }

    pub fn set_depth_db(&mut self, depth_db: f32) {
        self.depth_db = sanitize_range(
            depth_db,
            DUCK_DEPTH_MIN_DB,
            DUCK_DEPTH_MAX_DB,
            DUCK_DEPTH_DEFAULT_DB,
        );
    }

    pub fn set_attack_ms(&mut self, attack_ms: f32) {
        self.attack_ms = sanitize_range(
            attack_ms,
            DUCK_ATTACK_MIN_MS,
            DUCK_ATTACK_MAX_MS,
            DUCK_ATTACK_DEFAULT_MS,
        );
    }

    pub fn set_release_ms(&mut self, release_ms: f32) {
        self.release_ms = sanitize_range(
            release_ms,
            DUCK_RELEASE_MIN_MS,
            DUCK_RELEASE_MAX_MS,
            DUCK_RELEASE_DEFAULT_MS,
        );
    }

    pub fn set_hold_ms(&mut self, hold_ms: f32) {
        self.hold_ms = sanitize_range(
            hold_ms,
            DUCK_HOLD_MIN_MS,
            DUCK_HOLD_MAX_MS,
            DUCK_HOLD_DEFAULT_MS,
        );
    }

    pub fn set_sidechain(&mut self, role: &str) {
        let role = role.trim();
        if role.chars().any(|ch| ch.is_control()) {
            self.sidechain.clear();
            return;
        }
        self.sidechain = role.chars().take(256).collect();
    }

    pub fn to_block(&self, sidechain_slot: u32, exclude_mask: u64) -> DuckBlock {
        DuckBlock {
            enabled: self.enabled,
            threshold_db: self.threshold_db,
            depth_db: self.depth_db,
            attack_ms: self.attack_ms,
            release_ms: self.release_ms,
            hold_ms: self.hold_ms,
            sidechain_slot,
            exclude_mask,
        }
    }
}

impl Default for Ducking {
    fn default() -> Self {
        Self::off()
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DuckBlock {
    enabled: bool,
    threshold_db: f32,
    depth_db: f32,
    attack_ms: f32,
    release_ms: f32,
    hold_ms: f32,
    sidechain_slot: u32,
    exclude_mask: u64,
}

impl DuckBlock {
    pub fn bypass() -> Self {
        Ducking::off().to_block(DUCK_SIDECHAIN_NONE, 0)
    }

    pub fn enabled(self) -> bool {
        self.enabled
    }

    pub fn threshold_db(self) -> f32 {
        self.threshold_db
    }

    pub fn depth_db(self) -> f32 {
        self.depth_db
    }

    pub fn attack_ms(self) -> f32 {
        self.attack_ms
    }

    pub fn release_ms(self) -> f32 {
        self.release_ms
    }

    pub fn hold_ms(self) -> f32 {
        self.hold_ms
    }

    pub fn sidechain_slot(self) -> u32 {
        self.sidechain_slot
    }

    pub fn exclude_mask(self) -> u64 {
        self.exclude_mask
    }

    pub fn latency_samples(self) -> u32 {
        0
    }
}

impl Default for DuckBlock {
    fn default() -> Self {
        Self::bypass()
    }
}

pub struct DuckControl {
    enabled: AtomicBool,
    threshold: AtomicU32,
    depth: AtomicU32,
    attack: AtomicU32,
    release: AtomicU32,
    hold: AtomicU32,
    sidechain: AtomicU32,
    exclude: AtomicU64,
}

impl DuckControl {
    pub fn new() -> Self {
        Self::from_block(DuckBlock::bypass())
    }

    fn from_block(block: DuckBlock) -> Self {
        Self {
            enabled: AtomicBool::new(block.enabled),
            threshold: AtomicU32::new(block.threshold_db.to_bits()),
            depth: AtomicU32::new(block.depth_db.to_bits()),
            attack: AtomicU32::new(block.attack_ms.to_bits()),
            release: AtomicU32::new(block.release_ms.to_bits()),
            hold: AtomicU32::new(block.hold_ms.to_bits()),
            sidechain: AtomicU32::new(block.sidechain_slot),
            exclude: AtomicU64::new(block.exclude_mask),
        }
    }

    pub fn store(&self, block: DuckBlock) {
        self.threshold
            .store(block.threshold_db.to_bits(), Ordering::Relaxed);
        self.depth
            .store(block.depth_db.to_bits(), Ordering::Relaxed);
        self.attack
            .store(block.attack_ms.to_bits(), Ordering::Relaxed);
        self.release
            .store(block.release_ms.to_bits(), Ordering::Relaxed);
        self.hold.store(block.hold_ms.to_bits(), Ordering::Relaxed);
        self.sidechain
            .store(block.sidechain_slot, Ordering::Relaxed);
        self.exclude.store(block.exclude_mask, Ordering::Relaxed);
        self.enabled.store(block.enabled, Ordering::Release);
    }

    pub fn load(&self) -> DuckBlock {
        let enabled = self.enabled.load(Ordering::Acquire);
        let mut settings = Ducking::off();
        settings.set_enabled(enabled);
        settings.set_threshold_db(f32::from_bits(self.threshold.load(Ordering::Relaxed)));
        settings.set_depth_db(f32::from_bits(self.depth.load(Ordering::Relaxed)));
        settings.set_attack_ms(f32::from_bits(self.attack.load(Ordering::Relaxed)));
        settings.set_release_ms(f32::from_bits(self.release.load(Ordering::Relaxed)));
        settings.set_hold_ms(f32::from_bits(self.hold.load(Ordering::Relaxed)));
        settings.to_block(
            self.sidechain.load(Ordering::Relaxed),
            self.exclude.load(Ordering::Relaxed),
        )
    }
}

impl Default for DuckControl {
    fn default() -> Self {
        Self::new()
    }
}

pub fn span_samples(ms: f32, sample_rate: u32, allow_zero: bool) -> u32 {
    let rate = if sample_rate == 0 {
        48_000
    } else {
        sample_rate
    };
    let ms = if ms.is_finite() {
        ms.max(0.0)
    } else if allow_zero {
        0.0
    } else {
        1.0
    };
    let n = (f64::from(ms) * 0.001 * f64::from(rate)).round();
    if !n.is_finite() || n <= 0.0 {
        return if allow_zero { 0 } else { 1 };
    }
    if n >= f64::from(u32::MAX) {
        return u32::MAX;
    }
    let n = n as u32;
    if n == 0 && !allow_zero { 1 } else { n }
}

#[derive(Debug)]
pub(crate) struct DuckFollow {
    block: DuckBlock,
    rate: u32,
    threshold_lin: f32,
    depth: f32,
    attack_span: u32,
    release_span: u32,
    hold_span: u32,
    reduction: f32,
    hold_left: u32,
    attack_taken: u32,
    release_taken: u32,
    release_from: f32,
    attacking: bool,
    releasing: bool,
}

impl DuckFollow {
    pub(crate) fn new() -> Self {
        let mut follow = Self {
            block: DuckBlock::bypass(),
            rate: 0,
            threshold_lin: 0.0,
            depth: 0.0,
            attack_span: 1,
            release_span: 1,
            hold_span: 0,
            reduction: 0.0,
            hold_left: 0,
            attack_taken: 0,
            release_taken: 0,
            release_from: 0.0,
            attacking: false,
            releasing: false,
        };
        follow.adopt(DuckBlock::bypass(), 48_000);
        follow
    }

    pub(crate) fn adopt(&mut self, block: DuckBlock, sample_rate: u32) {
        let rate = if sample_rate == 0 {
            48_000
        } else {
            sample_rate
        };
        if self.block == block && self.rate == rate {
            return;
        }
        let enable_edge = block.enabled() && !self.block.enabled();
        self.block = block;
        self.rate = rate;
        self.depth = block.depth_db();
        self.threshold_lin = db::db_to_linear(block.threshold_db());
        self.attack_span = span_samples(block.attack_ms(), rate, false);
        self.release_span = span_samples(block.release_ms(), rate, false);
        self.hold_span = span_samples(block.hold_ms(), rate, true);
        if !block.enabled() || enable_edge {
            self.reset_envelope();
            return;
        }
        if self.reduction > self.depth {
            self.reduction = self.depth;
        }
        self.attacking = false;
        self.releasing = false;
    }

    pub(crate) fn note_rate(&mut self, sample_rate: u32) {
        let rate = if sample_rate == 0 {
            48_000
        } else {
            sample_rate
        };
        if self.rate == rate {
            return;
        }
        self.rate = rate;
        self.attack_span = span_samples(self.block.attack_ms(), rate, false);
        self.release_span = span_samples(self.block.release_ms(), rate, false);
        self.hold_span = span_samples(self.block.hold_ms(), rate, true);
        self.attacking = false;
        self.releasing = false;
    }

    pub(crate) fn tick(&mut self, level: f32) -> f32 {
        if !self.block.enabled() {
            return 1.0;
        }
        let open = level.is_finite() && level > self.threshold_lin;
        if open {
            self.hold_left = self.hold_span;
            if self.releasing {
                self.releasing = false;
                self.attacking = false;
            }
            self.step_attack();
        } else if self.hold_left > 0 {
            self.hold_left -= 1;
            if self.releasing {
                self.releasing = false;
                self.attacking = false;
            }
            self.step_attack();
        } else {
            self.attacking = false;
            self.step_release();
        }
        if self.reduction <= 0.0 {
            1.0
        } else {
            db::db_to_linear(-self.reduction)
        }
    }

    pub(crate) fn ducks(&self, slot: usize) -> bool {
        if !self.block.enabled() || slot >= 64 {
            return false;
        }
        let slot = slot as u32;
        if self.block.sidechain_slot == slot {
            return false;
        }
        self.block.exclude_mask & (1_u64 << slot) == 0
    }

    pub(crate) fn sidechain_slot(&self) -> u32 {
        self.block.sidechain_slot
    }

    pub(crate) fn active(&self) -> bool {
        self.block.enabled()
    }

    fn reset_envelope(&mut self) {
        self.reduction = 0.0;
        self.hold_left = 0;
        self.attack_taken = 0;
        self.release_taken = 0;
        self.release_from = 0.0;
        self.attacking = false;
        self.releasing = false;
    }

    fn step_attack(&mut self) {
        if self.depth <= 0.0 {
            self.reduction = 0.0;
            self.attack_taken = 0;
            self.attacking = true;
            return;
        }
        if !self.attacking {
            self.attacking = true;
            self.attack_taken = self.pos_from_reduction();
        }
        if self.attack_taken >= self.attack_span {
            self.reduction = self.depth;
            return;
        }
        self.attack_taken = self.attack_taken.saturating_add(1);
        if self.attack_taken >= self.attack_span {
            self.reduction = self.depth;
            return;
        }
        self.reduction = self.depth * (self.attack_taken as f32 / self.attack_span as f32);
    }

    fn step_release(&mut self) {
        if self.reduction <= 0.0 {
            self.reduction = 0.0;
            self.releasing = false;
            return;
        }
        if !self.releasing {
            self.releasing = true;
            self.release_from = self.reduction;
            self.release_taken = 0;
        }
        self.release_taken = self.release_taken.saturating_add(1);
        if self.release_taken >= self.release_span {
            self.reduction = 0.0;
            self.releasing = false;
            return;
        }
        let remain = 1.0 - (self.release_taken as f32 / self.release_span as f32);
        self.reduction = self.release_from * remain;
    }

    fn pos_from_reduction(&self) -> u32 {
        if self.depth <= 0.0 || self.attack_span == 0 {
            return 0;
        }
        let frac = (self.reduction / self.depth).clamp(0.0, 1.0);
        let pos = (frac * self.attack_span as f32).round();
        if pos.is_finite() && pos > 0.0 {
            pos.min(self.attack_span as f32) as u32
        } else {
            0
        }
    }
}

fn sanitize_range(value: f32, min: f32, max: f32, fallback: f32) -> f32 {
    if !value.is_finite() {
        return fallback;
    }
    value.clamp(min, max)
}

pub fn depth_matches(actual_db: f32, depth_db: f32) -> bool {
    actual_db.is_finite() && depth_db.is_finite() && (actual_db - depth_db).abs() <= DEPTH_MATCH_DB
}

pub fn sine_depth_matches(actual_db: f32, depth_db: f32) -> bool {
    actual_db.is_finite() && depth_db.is_finite() && (actual_db - depth_db).abs() <= SINE_MATCH_DB
}

pub fn same_bits(left: &[f32], right: &[f32]) -> bool {
    left.len() == right.len()
        && left
            .iter()
            .zip(right)
            .all(|(a, b)| a.to_bits() == b.to_bits())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::comp::CompReader;
    use crate::eq::EqReader;
    use crate::graph::{Scene, Strip};
    use crate::limit::LimitReader;
    use crate::params::{
        StripBlockInput, StripMeterBank, StripMixer, StripParamBank, StripParamUpdate,
    };
    use crate::route::{RouteKey, SourceKind};
    use crate::scope::ScopeBank;

    fn near(actual: f32, expected: f32, tol: f32) {
        assert!(
            (actual - expected).abs() <= tol,
            "{actual} != {expected} (tol {tol})"
        );
    }

    fn control_for(settings: &Ducking, sidechain: u32, exclude: u64) -> DuckControl {
        let control = DuckControl::new();
        control.store(settings.to_block(sidechain, exclude));
        control
    }

    fn render(
        mixer: &mut StripMixer,
        bank: &StripParamBank,
        inputs: &[Option<StripBlockInput<'_>>],
        frames: usize,
        rate: u32,
    ) -> (Vec<f32>, Vec<f32>, StripMeterBank) {
        let mut eq = EqReader::flat();
        let mut comp = CompReader::bypassed();
        let mut limit = LimitReader::bypassed();
        let meters = StripMeterBank::new();
        let mut scopes = ScopeBank::with_capacity(frames.max(1));
        let mut left = vec![0.0; frames];
        let mut right = vec![0.0; frames];
        mixer.process(
            bank,
            &mut eq,
            &mut comp,
            &mut limit,
            &meters,
            &mut scopes,
            inputs,
            &mut left,
            &mut right,
            rate,
        );
        (left, right, meters)
    }

    fn hard_pan(bank: &StripParamBank, slot: u16, pan: f32) {
        assert!(bank.apply(slot, StripParamUpdate::Pan(pan)));
    }

    fn constant_mix(
        settings: &Ducking,
        sidechain: u32,
        exclude: u64,
        side_amp: f32,
        target_amp: f32,
        frames: usize,
        rate: u32,
    ) -> (Vec<f32>, Vec<f32>) {
        let bank = StripParamBank::new();
        hard_pan(&bank, 0, -1.0);
        hard_pan(&bank, 1, 1.0);
        let mut mixer = StripMixer::new(rate);
        mixer.align_to_targets(&bank, 2);
        let control = control_for(settings, sidechain, exclude);
        mixer.load_duck(&control);
        let side = vec![side_amp; frames];
        let target = vec![target_amp; frames];
        let inputs = [
            Some(StripBlockInput {
                left: side.as_slice(),
                right: side.as_slice(),
            }),
            Some(StripBlockInput {
                left: target.as_slice(),
                right: target.as_slice(),
            }),
        ];
        let (left, right, _) = render(&mut mixer, &bank, &inputs, frames, rate);
        (left, right)
    }

    #[test]
    fn span_samples_match_the_generic_times() {
        assert_eq!(span_samples(10.0, 48_000, false), 480);
        assert_eq!(span_samples(10.0, 44_100, false), 441);
        assert_eq!(span_samples(250.0, 48_000, true), 12_000);
        assert_eq!(span_samples(200.0, 48_000, false), 9_600);
        assert_eq!(span_samples(0.0, 48_000, true), 0);
        assert_eq!(span_samples(0.0, 48_000, false), 1);
    }

    #[test]
    fn depth_check_rejects_a_one_decibel_miss() {
        assert!(depth_matches(10.0, 10.0));
        assert!(depth_matches(10.04, 10.0));
        assert!(!depth_matches(9.0, 10.0));
        assert!(!depth_matches(11.0, 10.0));
        assert!(sine_depth_matches(9.2, 10.0));
        assert!(!sine_depth_matches(8.0, 10.0));
        assert!(!sine_depth_matches(12.5, 10.0));
    }

    #[test]
    fn same_bits_rejects_one_changed_sample() {
        let block = [0.25f32, -0.5, 0.0, -0.0];
        assert!(same_bits(&block, &block));
        let mut nudged = block;
        nudged[0] = f32::from_bits(nudged[0].to_bits() + 1);
        assert!(!same_bits(&block, &nudged));
    }

    #[test]
    fn disabled_mix_matches_a_mixer_without_the_feature_path() {
        for rate in [44_100, 48_000] {
            let bank = StripParamBank::new();
            let samples_l = [0.2f32, -0.0, 0.5, -0.25, 0.0, 0.125, -1.0, 0.003];
            let samples_r = [-0.1f32, 0.25, -0.5, 0.125, 0.5, -1.0, 0.0, 0.003];
            let inputs = [Some(StripBlockInput {
                left: &samples_l,
                right: &samples_r,
            })];
            let mut plain = StripMixer::new(rate);
            let (plain_l, plain_r, _) = render(&mut plain, &bank, &inputs, samples_l.len(), rate);
            let mut ducked = StripMixer::new(rate);
            let control = DuckControl::new();
            let mut settings = Ducking::off();
            settings.set_threshold_db(f32::NAN);
            settings.set_depth_db(f32::INFINITY);
            control.store(settings.to_block(0, 0));
            ducked.load_duck(&control);
            let (off_l, off_r, _) = render(&mut ducked, &bank, &inputs, samples_l.len(), rate);
            assert!(same_bits(&plain_l, &off_l));
            assert!(same_bits(&plain_r, &off_r));
            settings.set_enabled(true);
            settings.set_threshold_db(-12.0);
            control.store(settings.to_block(0, 0));
            ducked.load_duck(&control);
            let quiet = vec![db::db_to_linear(-40.0); 32];
            let quiet_in = [Some(StripBlockInput {
                left: quiet.as_slice(),
                right: quiet.as_slice(),
            })];
            let mut reference = StripMixer::new(rate);
            let (ref_l, ref_r, _) = render(&mut reference, &bank, &quiet_in, quiet.len(), rate);
            let (low_l, low_r, _) = render(&mut ducked, &bank, &quiet_in, quiet.len(), rate);
            assert!(same_bits(&ref_l, &low_l));
            assert!(same_bits(&ref_r, &low_r));
        }
    }

    #[test]
    fn a_tone_above_threshold_reaches_depth_and_a_user_threshold_moves() {
        for rate in [44_100, 48_000] {
            let mut settings = Ducking::off();
            settings.set_enabled(true);
            settings.set_threshold_db(-24.0);
            settings.set_depth_db(10.0);
            settings.set_attack_ms(10.0);
            let frames = span_samples(10.0, rate, false) as usize;
            let (left, right) = constant_mix(&settings, 0, 0, 0.5, 0.25, frames, rate);
            near(left[frames - 1], 0.5, 1.0e-6);
            let gain = right[frames - 1] / 0.25;
            let reduction = -db::linear_to_db(gain);
            assert!(
                depth_matches(reduction, 10.0),
                "reduction {reduction} at {rate}"
            );
            near(gain, db::db_to_linear(-10.0), 1.0e-5);
            assert!((gain - db::db_to_linear(-9.0)).abs() > 1.0e-3);
        }

        let mut settings = Ducking::off();
        settings.set_enabled(true);
        settings.set_threshold_db(-12.0);
        settings.set_depth_db(6.0);
        settings.set_attack_ms(10.0);
        let frames = span_samples(10.0, 48_000, false) as usize;
        let under = db::db_to_linear(-18.0);
        let (_left, right) = constant_mix(&settings, 0, 0, under, 0.2, frames, 48_000);
        assert!(same_bits(&right, &vec![0.2; frames]));
        let over = db::db_to_linear(-6.0);
        let (_left, right) = constant_mix(&settings, 0, 0, over, 0.2, frames, 48_000);
        let reduction = -db::linear_to_db(right[frames - 1] / 0.2);
        assert!(depth_matches(reduction, 6.0), "reduction {reduction}");

        let exact = db::db_to_linear(-24.0);
        let mut settings = Ducking::off();
        settings.set_enabled(true);
        let (_left, right) = constant_mix(&settings, 0, 0, exact, 0.2, frames, 48_000);
        assert!(same_bits(&right, &vec![0.2; frames]));
    }

    #[test]
    fn hold_keeps_the_dip_and_release_returns_to_unity() {
        let rate = 48_000;
        let mut settings = Ducking::off();
        settings.set_enabled(true);
        settings.set_threshold_db(-24.0);
        settings.set_depth_db(10.0);
        settings.set_attack_ms(10.0);
        settings.set_hold_ms(250.0);
        settings.set_release_ms(200.0);
        let bank = StripParamBank::new();
        hard_pan(&bank, 0, -1.0);
        hard_pan(&bank, 1, 1.0);
        let mut mixer = StripMixer::new(rate);
        mixer.align_to_targets(&bank, 2);
        mixer.load_duck(&control_for(&settings, 0, 0));
        let attack = span_samples(10.0, rate, false) as usize;
        let hold = span_samples(250.0, rate, true) as usize;
        let release = span_samples(200.0, rate, false) as usize;
        let side = vec![0.5f32; attack];
        let target = vec![0.25f32; attack];
        let inputs = [
            Some(StripBlockInput {
                left: side.as_slice(),
                right: side.as_slice(),
            }),
            Some(StripBlockInput {
                left: target.as_slice(),
                right: target.as_slice(),
            }),
        ];
        let (_left, right, _) = render(&mut mixer, &bank, &inputs, attack, rate);
        near(right[attack - 1], 0.25 * db::db_to_linear(-10.0), 1.0e-5);

        let silence = vec![0.0f32; hold];
        let held_target = vec![0.25f32; hold];
        let inputs = [
            Some(StripBlockInput {
                left: silence.as_slice(),
                right: silence.as_slice(),
            }),
            Some(StripBlockInput {
                left: held_target.as_slice(),
                right: held_target.as_slice(),
            }),
        ];
        let (_left, right, _) = render(&mut mixer, &bank, &inputs, hold, rate);
        near(right[0], 0.25 * db::db_to_linear(-10.0), 1.0e-5);
        near(right[hold - 1], 0.25 * db::db_to_linear(-10.0), 1.0e-5);

        let one = [0.0f32; 1];
        let one_target = [0.25f32; 1];
        let inputs = [
            Some(StripBlockInput {
                left: &one,
                right: &one,
            }),
            Some(StripBlockInput {
                left: &one_target,
                right: &one_target,
            }),
        ];
        let (_left, right, _) = render(&mut mixer, &bank, &inputs, 1, rate);
        let full = 0.25 * db::db_to_linear(-10.0);
        assert!(
            right[0] > full,
            "release did not start after the hold: {}",
            right[0]
        );
        assert!(right[0] < full + 1.0e-3);

        let rest = vec![0.0f32; release - 1];
        let rest_target = vec![0.25f32; release - 1];
        let inputs = [
            Some(StripBlockInput {
                left: rest.as_slice(),
                right: rest.as_slice(),
            }),
            Some(StripBlockInput {
                left: rest_target.as_slice(),
                right: rest_target.as_slice(),
            }),
        ];
        let (_left, right, _) = render(&mut mixer, &bank, &inputs, release - 1, rate);
        assert_eq!(right[release - 2].to_bits(), 0.25f32.to_bits());
    }

    #[test]
    fn an_excluded_strip_stays_at_unity_while_the_target_dips() {
        let rate = 48_000;
        let frames = span_samples(10.0, rate, false) as usize;
        let mut settings = Ducking::off();
        settings.set_enabled(true);
        settings.set_depth_db(10.0);
        settings.set_attack_ms(10.0);
        let bank = StripParamBank::new();
        hard_pan(&bank, 0, -1.0);
        hard_pan(&bank, 1, 1.0);
        hard_pan(&bank, 2, 1.0);
        let mut mixer = StripMixer::new(rate);
        mixer.align_to_targets(&bank, 3);
        mixer.load_duck(&control_for(&settings, 0, 1_u64 << 2));
        let side = vec![0.5f32; frames];
        let target = vec![0.25f32; frames];
        let kept = vec![0.125f32; frames];
        let inputs = [
            Some(StripBlockInput {
                left: side.as_slice(),
                right: side.as_slice(),
            }),
            Some(StripBlockInput {
                left: target.as_slice(),
                right: target.as_slice(),
            }),
            Some(StripBlockInput {
                left: kept.as_slice(),
                right: kept.as_slice(),
            }),
        ];
        let (left, right, meters) = render(&mut mixer, &bank, &inputs, frames, rate);
        near(left[frames - 1], 0.5, 1.0e-6);
        let ducked = 0.25 * db::db_to_linear(-10.0);
        near(right[frames - 1], ducked + 0.125, 1.0e-5);
        let (kept_peak, _) = meters.load(2);
        let (dry_peak, _) = {
            let mut dry = StripMixer::new(rate);
            dry.align_to_targets(&bank, 3);
            let (_l, _r, meters) = render(&mut dry, &bank, &inputs, frames, rate);
            meters.load(2)
        };
        assert_eq!(kept_peak.to_bits(), dry_peak.to_bits());
        let settle = 64usize;
        let side = vec![0.5f32; settle];
        let target = vec![0.25f32; settle];
        let kept = vec![0.125f32; settle];
        let inputs = [
            Some(StripBlockInput {
                left: side.as_slice(),
                right: side.as_slice(),
            }),
            Some(StripBlockInput {
                left: target.as_slice(),
                right: target.as_slice(),
            }),
            Some(StripBlockInput {
                left: kept.as_slice(),
                right: kept.as_slice(),
            }),
        ];
        let (_left, right, meters) = render(&mut mixer, &bank, &inputs, settle, rate);
        near(right[settle - 1], ducked + 0.125, 1.0e-5);
        let (target_peak, _) = meters.load(1);
        let dry_target = db::linear_to_db(0.25);
        assert!(
            dry_target - target_peak > 1.0,
            "target peak {target_peak} is not more than 1 dB under {dry_target}"
        );
        assert!(depth_matches(dry_target - target_peak, 10.0));
        let (kept_settled, _) = meters.load(2);
        let (dry_kept, _) = {
            let mut dry = StripMixer::new(rate);
            dry.align_to_targets(&bank, 3);
            let (_l, _r, meters) = render(&mut dry, &bank, &inputs, settle, rate);
            meters.load(2)
        };
        assert_eq!(kept_settled.to_bits(), dry_kept.to_bits());
    }

    #[test]
    fn a_sine_above_threshold_dips_and_one_below_does_not() {
        let rate = 48_000u32;
        let attack = span_samples(10.0, rate, false) as usize;
        let mut settings = Ducking::off();
        settings.set_enabled(true);
        settings.set_threshold_db(-24.0);
        settings.set_depth_db(10.0);
        settings.set_attack_ms(10.0);
        let bank = StripParamBank::new();
        hard_pan(&bank, 0, -1.0);
        hard_pan(&bank, 1, 1.0);
        let mut mixer = StripMixer::new(rate);
        mixer.align_to_targets(&bank, 2);
        mixer.load_duck(&control_for(&settings, 0, 0));
        let n = attack + 480;
        let side = sine(rate, 1_000.0, 0.5, n);
        let target = sine(rate, 440.0, 0.3, n);
        let inputs = [
            Some(StripBlockInput {
                left: side.as_slice(),
                right: side.as_slice(),
            }),
            Some(StripBlockInput {
                left: target.as_slice(),
                right: target.as_slice(),
            }),
        ];
        let (_left, right, _) = render(&mut mixer, &bank, &inputs, n, rate);
        let tail = &right[attack..];
        let in_tail = &target[attack..];
        let out_peak = tail
            .iter()
            .fold(0.0f32, |peak, sample| peak.max(sample.abs()));
        let in_peak = in_tail
            .iter()
            .fold(0.0f32, |peak, sample| peak.max(sample.abs()));
        let reduction = -db::linear_to_db(out_peak / in_peak);
        assert!(
            sine_depth_matches(reduction, 10.0),
            "sine reduction {reduction}"
        );
        assert!(!sine_depth_matches(reduction - 2.0, 10.0));

        let quiet = db::db_to_linear(-40.0);
        let side = sine(rate, 1_000.0, quiet, 64);
        let target = sine(rate, 440.0, 0.3, 64);
        let mut mixer = StripMixer::new(rate);
        mixer.align_to_targets(&bank, 2);
        mixer.load_duck(&control_for(&settings, 0, 0));
        let inputs = [
            Some(StripBlockInput {
                left: side.as_slice(),
                right: side.as_slice(),
            }),
            Some(StripBlockInput {
                left: target.as_slice(),
                right: target.as_slice(),
            }),
        ];
        let (_left, right, _) = render(&mut mixer, &bank, &inputs, 64, rate);
        assert!(same_bits(&right, &target));
    }

    #[test]
    fn ducking_process_allocates_nothing_and_adds_no_latency() {
        let rate = 48_000;
        let frames = 256;
        let mut settings = Ducking::off();
        settings.set_enabled(true);
        settings.set_attack_ms(10.0);
        settings.set_depth_db(10.0);
        let bank = StripParamBank::new();
        let mut mixer = StripMixer::new(rate);
        mixer.align_to_targets(&bank, 2);
        let control = control_for(&settings, 0, 0);
        mixer.load_duck(&control);
        let side = vec![0.5f32; frames];
        let target = vec![0.25f32; frames];
        let inputs = [
            Some(StripBlockInput {
                left: side.as_slice(),
                right: side.as_slice(),
            }),
            Some(StripBlockInput {
                left: target.as_slice(),
                right: target.as_slice(),
            }),
        ];
        let mut eq = EqReader::flat();
        let mut comp = CompReader::bypassed();
        let mut limit = LimitReader::bypassed();
        let meters = StripMeterBank::new();
        let mut scopes = ScopeBank::with_capacity(frames);
        let mut left = vec![0.0; frames];
        let mut right = vec![0.0; frames];
        mixer.process(
            &bank,
            &mut eq,
            &mut comp,
            &mut limit,
            &meters,
            &mut scopes,
            &inputs,
            &mut left,
            &mut right,
            rate,
        );
        crate::test_alloc::arm();
        mixer.load_duck(&control);
        mixer.process(
            &bank,
            &mut eq,
            &mut comp,
            &mut limit,
            &meters,
            &mut scopes,
            &inputs,
            &mut left,
            &mut right,
            rate,
        );
        let allocations = crate::test_alloc::disarm();
        std::hint::black_box((&left, &right, &mixer));
        assert_eq!(allocations, 0, "ducking process allocated {allocations}");
        assert!(
            left.iter()
                .chain(right.iter())
                .any(|sample| sample.abs() > 1.0e-4)
        );
        let chain = crate::effect::MasterChain::standard();
        let latency = chain.latency_samples(rate, frames as u32);
        assert_eq!(settings.to_block(0, 0).latency_samples(), 0);
        settings.set_enabled(false);
        assert_eq!(settings.to_block(0, 0).latency_samples(), 0);
        assert_eq!(chain.latency_samples(rate, frames as u32), latency);
    }

    #[test]
    fn defaults_are_the_generic_numbers_and_nan_falls_back() {
        let duck = Ducking::off();
        assert!(!duck.enabled());
        assert_eq!(duck.threshold_db(), -24.0);
        assert_eq!(duck.depth_db(), 10.0);
        assert_eq!(duck.attack_ms(), 10.0);
        assert_eq!(duck.release_ms(), 200.0);
        assert_eq!(duck.hold_ms(), 250.0);
        assert!(duck.sidechain().is_empty());
        let mut duck = Ducking::off();
        duck.set_threshold_db(f32::NAN);
        duck.set_depth_db(f32::NEG_INFINITY);
        duck.set_attack_ms(10_000.0);
        duck.set_release_ms(-4.0);
        duck.set_hold_ms(f32::INFINITY);
        duck.set_sidechain("device:node\nname");
        assert_eq!(duck.threshold_db(), DUCK_THRESHOLD_DEFAULT_DB);
        assert_eq!(duck.depth_db(), DUCK_DEPTH_DEFAULT_DB);
        assert_eq!(duck.attack_ms(), DUCK_ATTACK_MAX_MS);
        assert_eq!(duck.release_ms(), DUCK_RELEASE_MIN_MS);
        assert_eq!(duck.hold_ms(), DUCK_HOLD_DEFAULT_MS);
        assert!(duck.sidechain().is_empty());
        duck.set_sidechain("  device:node-a  ");
        assert_eq!(duck.sidechain(), "device:node-a");
    }

    #[test]
    fn the_sidechain_route_prefers_a_named_capture_then_the_default() {
        let mut scene = Scene::empty("t");
        scene
            .strips
            .push(Strip::new(1, "mic", SourceKind::DefaultSource));
        scene.strips.push(Strip::new(
            2,
            "player",
            SourceKind::Application(RouteKey::new("player", "player")),
        ));
        scene.strips.push(Strip::new(
            4,
            "box",
            SourceKind::CaptureDevice {
                node_name: "node-a".into(),
            },
        ));
        let slots = [(1u64, 3u32), (2, 1), (4, 5)];
        let block = scene.duck_block(&slots);
        assert!(!block.enabled());
        assert_eq!(block.sidechain_slot(), 3);
        assert_eq!(block.latency_samples(), 0);
        scene.ducking.set_sidechain("device:node-a");
        scene.strips[1].duck_exclude = true;
        let block = scene.duck_block(&slots);
        assert_eq!(block.sidechain_slot(), 5);
        assert_eq!(block.exclude_mask(), 1_u64 << 1);
        scene.ducking.set_sidechain("app:player:player");
        let block = scene.duck_block(&slots);
        assert_eq!(block.sidechain_slot(), 3);
        scene.strips.clear();
        scene.strips.push(Strip::new(
            8,
            "box",
            SourceKind::CaptureDevice {
                node_name: "node-b".into(),
            },
        ));
        scene.ducking.set_sidechain("");
        let block = scene.duck_block(&[(8, 2)]);
        assert_eq!(block.sidechain_slot(), 2);
        scene.strips.clear();
        let block = scene.duck_block(&[]);
        assert_eq!(block.sidechain_slot(), DUCK_SIDECHAIN_NONE);
    }

    fn sine(rate: u32, hz: f32, amp: f32, n: usize) -> Vec<f32> {
        (0..n)
            .map(|index| (index as f32 * hz / rate as f32 * std::f32::consts::TAU).sin() * amp)
            .collect()
    }
}
