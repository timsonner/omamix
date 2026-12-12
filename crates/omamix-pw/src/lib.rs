//! PipeWire boundary.
//!
//! The default build has no libpipewire dependency. `--features pipewire`
//! compiles the filter backend in [`backend`] and [`engine`]. Unit tests do
//! not connect to the daemon. [`run_headless`] and the window engine open a client.

pub mod contract;
pub mod control;
mod display;
mod recorder;
pub mod rt;

#[cfg(feature = "pipewire")]
pub mod backend;
#[cfg(feature = "pipewire")]
mod engine;
#[cfg(feature = "pipewire")]
mod filter;

#[cfg(feature = "pipewire")]
pub use engine::{HeadlessOptions, WindowEngine, run_headless, run_list};

use std::fmt;

use omamix_core::comp::{self, CompWriter, open as open_comp};
use omamix_core::duck::DuckBlock;
use omamix_core::effect::{ChainWriter, MasterChain, open as open_chain};
use omamix_core::eq::{self, EqWriter, open};
use omamix_core::graph::Scene;
use omamix_core::limit::{LimitWriter, open as open_limit};
use omamix_core::params::StripParamBank;

pub use control::{
    ControlClient, ControlError, ControlServer, ControlSession, ControlState, DisplayAsk, Levels,
    PresetSource, bind_sine_demo, default_socket_path, exercise_control_protocol,
    level_drop_is_master_fader,
};
pub use rt::{CommandSender, EngineCommand};

/// What the UI thread is allowed to hold.
///
/// [`AudioEngine::command_sender`] is the only UI entry. Applying commands is
/// the loop thread ([`NullEngine::drive`] in tests, the PipeWire timer when
/// the headless backend is running). `process()` does not drain the channel.
pub trait AudioEngine: Send {
    fn name(&self) -> &'static str;
    fn command_sender(&self) -> CommandSender;
}

/// Engine used by tests and by the UI shell. It does not open a PipeWire client.
pub struct NullEngine {
    queue: rt::CommandQueue,
    shut_down: bool,
    strips: StripParamBank,
    eq: EqWriter,
    comp: CompWriter,
    limit: LimitWriter,
    chain: ChainWriter,
    duck: DuckBlock,
}

impl NullEngine {
    pub fn new() -> Self {
        Self {
            queue: rt::CommandQueue::new(),
            shut_down: false,
            strips: StripParamBank::new(),
            eq: open().0,
            comp: open_comp().0,
            limit: open_limit().0,
            chain: open_chain().0,
            duck: DuckBlock::bypass(),
        }
    }

    /// Audio-thread side. Drains the queue. The UI does not call this.
    pub fn drive(&mut self) -> Result<(), EngineError> {
        while let Some(command) = self.queue.try_recv() {
            match command {
                EngineCommand::Shutdown => self.shut_down = true,
                EngineCommand::SetMasterFaderDb(_)
                | EngineCommand::SetMonitorMix(_)
                | EngineCommand::SetRecord(_) => {}
                EngineCommand::SetStripParam { slot, update } => {
                    self.strips.apply(slot, update);
                }
                EngineCommand::SetStripEq { slot, update } => {
                    self.eq.apply(slot, update);
                }
                EngineCommand::SetMasterEq(update) => {
                    self.eq.apply_master(update);
                }
                EngineCommand::SetStripComp { slot, update } => {
                    self.comp.apply(slot, update);
                }
                EngineCommand::SetMasterComp(update) => {
                    self.comp.apply_master(update);
                }
                EngineCommand::SetMasterLimit(update) => {
                    self.limit.apply_master(update);
                }
                EngineCommand::SetMasterChain(chain) => {
                    self.apply_chain(&chain);
                }
                EngineCommand::ReplaceScene(scene) => {
                    self.apply_scene(&scene);
                }
            }
        }
        Ok(())
    }

    fn apply_chain(&mut self, chain: &MasterChain) {
        if let Some(mut settings) = chain.compressor_settings() {
            settings.set_sample_rate(self.comp.sample_rate());
            if !comp::same_controls(settings, self.comp.master_settings()) {
                self.comp.apply_master_settings(settings);
            }
        }
        if let Some(mut settings) = chain.limiter_settings() {
            settings.set_sample_rate(self.limit.sample_rate());
            if settings != self.limit.master_settings() {
                self.limit.apply_master_settings(settings);
            }
        }
        self.chain.publish(chain);
    }

    fn apply_scene(&mut self, scene: &Scene) {
        for (index, strip) in scene.strips.iter().enumerate() {
            let Ok(slot) = u16::try_from(index) else {
                continue;
            };
            if let Some(current) = self.eq.settings(index)
                && let Some(next) = eq::audible_if_changed(current, strip.eq_enabled, strip.eq)
            {
                let _ = self.eq.apply_settings(slot, next);
            }
            if let Some(current) = self.comp.settings(index)
                && !comp::same_controls(current, strip.comp)
            {
                let _ = self.comp.apply_settings(slot, strip.comp);
            }
        }
        if let Some(next) = eq::audible_if_changed(
            self.eq.master_settings(),
            scene.master.eq_enabled,
            scene.master.eq,
        ) {
            self.eq.apply_master_settings(next);
        }
        if !comp::same_controls(self.comp.master_settings(), scene.master.comp) {
            self.comp.apply_master_settings(scene.master.comp);
        }
        self.apply_chain(&scene.master.chain);
        let slots: Vec<(u64, u32)> = scene
            .strips
            .iter()
            .enumerate()
            .map(|(index, strip)| (strip.id.0, index as u32))
            .collect();
        self.duck = scene.duck_block(&slots);
    }

    pub fn is_shut_down(&self) -> bool {
        self.shut_down
    }

    /// Parameters applied by [`Self::drive`]. Defaults are neutral.
    pub fn strips(&self) -> &StripParamBank {
        &self.strips
    }

    /// EQ applied by [`Self::drive`]. Defaults are flat.
    ///
    /// The handle is not `Sync`. Publishing happens in [`Self::drive`], which
    /// has `&mut self`.
    pub fn eq(&self) -> &EqWriter {
        &self.eq
    }

    /// Compressor applied by [`Self::drive`]. Defaults are bypassed.
    ///
    /// The handle is not `Sync`. Publishing happens in [`Self::drive`], which
    /// has `&mut self`.
    pub fn comp(&self) -> &CompWriter {
        &self.comp
    }

    /// Master limiter applied by [`Self::drive`]. It starts on, at -1 dBTP, with 5 ms of lookahead.
    ///
    /// The handle is not `Sync`. Publishing happens in [`Self::drive`], which
    /// has `&mut self`.
    pub fn limit(&self) -> &LimitWriter {
        &self.limit
    }

    pub fn duck(&self) -> DuckBlock {
        self.duck
    }
}

impl Default for NullEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl AudioEngine for NullEngine {
    fn name(&self) -> &'static str {
        "null"
    }

    fn command_sender(&self) -> CommandSender {
        self.queue.sender()
    }
}

#[derive(Debug)]
pub enum EngineError {
    /// The feature is compiled, but no client has been opened.
    NotConnected,
    PipeWire(String),
    Usage(String),
}

impl fmt::Display for EngineError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            EngineError::NotConnected => write!(f, "PipeWire client is not connected"),
            EngineError::PipeWire(message) => write!(f, "PipeWire error: {message}"),
            EngineError::Usage(message) => write!(f, "{message}"),
        }
    }
}

impl std::error::Error for EngineError {}

#[cfg(test)]
mod tests {
    use super::*;
    use omamix_core::comp::CompUpdate;
    use omamix_core::eq::EqUpdate;
    use omamix_core::params::StripParamUpdate;

    #[test]
    fn ui_submit_does_not_run_the_engine_until_drive() {
        let mut engine = NullEngine::new();
        assert_eq!(engine.name(), "null");
        engine.command_sender().submit(EngineCommand::Shutdown);
        assert!(!engine.is_shut_down());
        engine.drive().unwrap();
        assert!(engine.is_shut_down());
        engine.drive().unwrap();
    }

    #[test]
    fn strip_params_apply_on_drive_not_on_submit() {
        let mut engine = NullEngine::new();
        assert!(engine.strips().enabled(1));
        assert!(!engine.strips().mute(1));
        engine
            .command_sender()
            .submit(EngineCommand::SetStripParam {
                slot: 1,
                update: StripParamUpdate::Mute(true),
            });
        assert!(!engine.strips().mute(1));
        engine.drive().unwrap();
        assert!(engine.strips().mute(1));
        assert!(engine.strips().enabled(1));
        assert_eq!(engine.strips().fader_db(1), 0.0);
    }

    #[test]
    fn eq_applies_on_drive_and_starts_flat() {
        let mut engine = NullEngine::new();
        let before = engine.eq().settings(0).unwrap();
        assert!(!before.hpf_enabled());
        assert_eq!(before.band_db(), [0.0; 10]);
        engine.command_sender().submit(EngineCommand::SetStripEq {
            slot: 0,
            update: EqUpdate::Band {
                index: 4,
                gain_db: 6.0,
            },
        });
        assert_eq!(engine.eq().settings(0).unwrap().band_db()[4], 0.0);
        engine.drive().unwrap();
        assert!((engine.eq().settings(0).unwrap().band_db()[4] - 6.0).abs() < 1.0e-6);
        engine
            .command_sender()
            .submit(EngineCommand::SetMasterEq(EqUpdate::HighPassEnabled(true)));
        engine.drive().unwrap();
        assert!(engine.eq().master_settings().hpf_enabled());
    }

    #[test]
    fn compressor_applies_on_drive_and_starts_bypassed() {
        let mut engine = NullEngine::new();
        assert!(!engine.comp().settings(0).unwrap().enabled());
        assert!(!engine.comp().master_settings().enabled());
        assert_eq!(engine.comp().gain_reduction_db(0), 0.0);
        engine.command_sender().submit(EngineCommand::SetStripComp {
            slot: 0,
            update: CompUpdate::Enabled(true),
        });
        assert!(!engine.comp().settings(0).unwrap().enabled());
        engine.drive().unwrap();
        assert!(engine.comp().settings(0).unwrap().enabled());
        assert_eq!(engine.comp().settings(0).unwrap().ratio(), 4.0);
        engine
            .command_sender()
            .submit(EngineCommand::SetMasterComp(CompUpdate::ThresholdDb(-24.0)));
        engine.drive().unwrap();
        assert!(!engine.comp().master_settings().enabled());
        assert!((engine.comp().master_settings().threshold_db() - (-24.0)).abs() < 1.0e-5);
    }

    #[test]
    fn master_limiter_applies_on_drive_and_starts_on() {
        use omamix_core::limit::LimitUpdate;
        let mut engine = NullEngine::new();
        assert!(engine.limit().master_settings().enabled());
        assert!((engine.limit().master_settings().ceiling_db() - (-1.0)).abs() < 1.0e-5);
        assert!((engine.limit().master_settings().lookahead_ms() - 5.0).abs() < 1.0e-5);
        engine
            .command_sender()
            .submit(EngineCommand::SetMasterLimit(LimitUpdate::LookaheadMs(
                20.0,
            )));
        assert!((engine.limit().master_settings().lookahead_ms() - 5.0).abs() < 1.0e-5);
        engine.drive().unwrap();
        assert!((engine.limit().master_settings().lookahead_ms() - 20.0).abs() < 1.0e-5);
    }

    #[test]
    fn replace_scene_publishes_an_enabled_eq_and_a_disabled_eq_stays_flat() {
        use omamix_core::graph::{Scene, Strip};
        use omamix_core::route::SourceKind;

        let mut engine = NullEngine::new();
        let flat = Scene::empty("window");
        engine
            .command_sender()
            .submit(EngineCommand::ReplaceScene(Box::new(flat)));
        engine.drive().unwrap();
        assert_eq!(engine.eq().master_settings().band_db(), [0.0; 10]);
        assert!(!engine.comp().master_settings().enabled());

        let mut scene = Scene::empty("window");
        let mut strip = Strip::new(1, "mic", SourceKind::DefaultSource);
        strip.eq_enabled = true;
        assert!(strip.eq.set_band(3, 4.5));
        strip.comp.set_enabled(true);
        strip.comp.set_threshold_db(-30.0);
        scene.strips.push(strip);
        scene.master.eq_enabled = true;
        assert!(scene.master.eq.set_band(0, -3.0));
        scene.master.comp.set_enabled(true);
        scene.master.sync_chain_params();
        engine
            .command_sender()
            .submit(EngineCommand::ReplaceScene(Box::new(scene)));
        engine.drive().unwrap();
        assert!((engine.eq().settings(0).unwrap().band_db()[3] - 4.5).abs() < 1.0e-5);
        assert!(engine.comp().settings(0).unwrap().enabled());
        assert!((engine.comp().settings(0).unwrap().threshold_db() - (-30.0)).abs() < 1.0e-4);
        assert!((engine.eq().master_settings().band_db()[0] - (-3.0)).abs() < 1.0e-5);
        assert!(engine.comp().master_settings().enabled());

        let mut off = Scene::empty("window");
        let mut strip = Strip::new(1, "mic", SourceKind::DefaultSource);
        assert!(strip.eq.set_band(3, 4.5));
        off.strips.push(strip);
        assert!(off.master.eq.set_band(0, -3.0));
        engine
            .command_sender()
            .submit(EngineCommand::ReplaceScene(Box::new(off)));
        engine.drive().unwrap();
        assert_eq!(engine.eq().settings(0).unwrap().band_db(), [0.0; 10]);
        assert_eq!(engine.eq().master_settings().band_db(), [0.0; 10]);
        assert!(!engine.comp().settings(0).unwrap().enabled());
    }

    #[test]
    fn replace_scene_publishes_ducking_without_adding_latency() {
        use omamix_core::graph::{Scene, Strip};
        use omamix_core::route::SourceKind;

        let mut engine = NullEngine::new();
        assert!(!engine.duck().enabled());
        assert_eq!(engine.duck().latency_samples(), 0);
        let mut scene = Scene::empty("window");
        scene
            .strips
            .push(Strip::new(7, "mic", SourceKind::DefaultSource));
        scene.ducking.set_enabled(true);
        scene.ducking.set_threshold_db(-30.0);
        engine
            .command_sender()
            .submit(EngineCommand::ReplaceScene(Box::new(scene)));
        assert!(!engine.duck().enabled());
        engine.drive().unwrap();
        assert!(engine.duck().enabled());
        assert_eq!(engine.duck().sidechain_slot(), 0);
        assert!((engine.duck().threshold_db() - (-30.0)).abs() < 1.0e-5);
        assert_eq!(engine.duck().latency_samples(), 0);
    }
}
