#[cfg(test)]
use std::cell::RefCell;
#[cfg(test)]
use std::collections::BTreeSet;

use egui::Response;

pub const HEADER_MIC_OFF: &str = "Mic mute";
pub const HEADER_MIC_ON: &str = "Mic muted";
pub const MASTER_FADER_TITLE: &str = "Master";

const TOOLTIP_ABOVE_ALIGN: egui::RectAlign = egui::RectAlign::TOP_START;
const TOOLTIP_ABOVE_ALTERNATIVES: &[egui::RectAlign] = &[
    egui::RectAlign::TOP_END,
    egui::RectAlign::TOP,
    egui::RectAlign::RIGHT,
    egui::RectAlign::LEFT,
];

#[cfg(test)]
thread_local! {
    static REGISTERED: RefCell<BTreeSet<Control>> = const { RefCell::new(BTreeSet::new()) };
}

#[cfg(test)]
pub fn clear_registered() {
    REGISTERED.with(|set| set.borrow_mut().clear());
}

#[cfg(test)]
pub fn take_registered() -> BTreeSet<Control> {
    REGISTERED.with(|set| std::mem::take(&mut *set.borrow_mut()))
}

pub fn tooltip_aligns_above() -> (egui::RectAlign, &'static [egui::RectAlign]) {
    (TOOLTIP_ABOVE_ALIGN, TOOLTIP_ABOVE_ALTERNATIVES)
}

fn register(control: Control) {
    #[cfg(test)]
    REGISTERED.with(|set| {
        set.borrow_mut().insert(control);
    });
    #[cfg(not(test))]
    let _ = control;
}

pub fn hint(response: Response, control: Control) -> Response {
    register(control);
    let text = tooltip(control);
    response.on_hover_text(text).on_disabled_hover_text(text)
}

fn show_tooltip_above(response: &Response, text: &'static str, disabled: bool) {
    if response.dragged() || response.drag_started() {
        return;
    }
    let (align, alternatives) = tooltip_aligns_above();
    let mut tip = if disabled {
        egui::Tooltip::for_disabled(response)
    } else {
        egui::Tooltip::for_enabled(response)
    };
    tip.popup = tip.popup.align(align).align_alternatives(alternatives);
    tip.show(|ui| {
        ui.set_max_width(ui.spacing().tooltip_width);
        ui.add(egui::Label::new(text));
    });
}

pub fn hint_above(response: Response, control: Control) -> Response {
    register(control);
    let text = tooltip(control);
    show_tooltip_above(&response, text, false);
    show_tooltip_above(&response, text, true);
    response
}

pub fn hint_above_enabled(response: Response, control: Control) -> Response {
    register(control);
    show_tooltip_above(&response, tooltip(control), false);
    response
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug, Hash)]
pub enum Control {
    HeaderMic,
    HeaderMicPick,
    PresetName,
    SavePreset,
    PresetList,
    LoadPreset,
    RefreshPresets,
    RefreshSources,
    Source,
    AddStrip,
    StripLevel,
    StripTrim,
    DbReadout,
    Pan,
    Mute,
    Solo,
    RemoveStrip,
    RouteToOmamix,
    AutoRoute,
    DuckExclude,
    MixMinusExclude,
    ListenExclude,
    Effects,
    NoiseReduction,
    NrAmount,
    StripGainReduction,
    Eq,
    Flat,
    HighPass,
    HighPassCutoff,
    EqBand,
    Compressor,
    CompThreshold,
    CompRatio,
    CompAttack,
    CompRelease,
    CompMakeup,
    Lufs,
    Scope,
    Spectrum,
    AppOffer,
    AppOfferAdd,
    AppOfferAddRoute,
    AppOfferDismiss,
    Listen,
    ListenOn,
    ListenVolume,
    MixMinus,
    Record,
    Ducking,
    DuckTrigger,
    DuckThreshold,
    DuckDepth,
    DuckAttack,
    DuckRelease,
    DuckHold,
    MasterLevel,
    ResetIntegrated,
    MasterEq,
    ChainBypass,
    ChainUp,
    ChainDown,
    LimitCeiling,
    LimitLookahead,
    ResetCeiling,
    ResetLookahead,
    TypeDb,
    TypeOk,
    TypeCancel,
    SetupMic,
    SetupListen,
    SetupListenOn,
    SetupOther,
    SetupHighpass,
    SetupConfirm,
    SetupSkip,
    Engine,
    Attached,
    MixMicClients,
    Xruns,
    ListenCounters,
    TapCounters,
    StripMeter,
    MasterMeter,
    StripClip,
    MasterClip,
    SourceMuted,
    LufsReading,
    MasterGainReduction,
    Latency,
    RouteStatus,
    DoubleCapture,
    PeerRate,
    ListenRateFault,
    RouteSilent,
    StripWave,
    MasterWave,
    MasterSpectrum,
    LimiterHeading,
    ChainHeading,
    NobodyListening,
    RoutedApps,
    ListenPick,
    ListeningOn,
    ListenHardware,
    ListenSpeaker,
    ListenBluetooth,
}

impl Control {
    #[cfg(test)]
    pub const ALL: &'static [Control] = &[
        Control::HeaderMic,
        Control::HeaderMicPick,
        Control::PresetName,
        Control::SavePreset,
        Control::PresetList,
        Control::LoadPreset,
        Control::RefreshPresets,
        Control::RefreshSources,
        Control::Source,
        Control::AddStrip,
        Control::StripLevel,
        Control::StripTrim,
        Control::DbReadout,
        Control::Pan,
        Control::Mute,
        Control::Solo,
        Control::RemoveStrip,
        Control::RouteToOmamix,
        Control::AutoRoute,
        Control::DuckExclude,
        Control::MixMinusExclude,
        Control::ListenExclude,
        Control::Effects,
        Control::NoiseReduction,
        Control::NrAmount,
        Control::StripGainReduction,
        Control::Eq,
        Control::Flat,
        Control::HighPass,
        Control::HighPassCutoff,
        Control::EqBand,
        Control::Compressor,
        Control::CompThreshold,
        Control::CompRatio,
        Control::CompAttack,
        Control::CompRelease,
        Control::CompMakeup,
        Control::Lufs,
        Control::Scope,
        Control::Spectrum,
        Control::AppOffer,
        Control::AppOfferAdd,
        Control::AppOfferAddRoute,
        Control::AppOfferDismiss,
        Control::Listen,
        Control::ListenOn,
        Control::ListenVolume,
        Control::MixMinus,
        Control::Record,
        Control::Ducking,
        Control::DuckTrigger,
        Control::DuckThreshold,
        Control::DuckDepth,
        Control::DuckAttack,
        Control::DuckRelease,
        Control::DuckHold,
        Control::MasterLevel,
        Control::ResetIntegrated,
        Control::MasterEq,
        Control::ChainBypass,
        Control::ChainUp,
        Control::ChainDown,
        Control::LimitCeiling,
        Control::LimitLookahead,
        Control::ResetCeiling,
        Control::ResetLookahead,
        Control::TypeDb,
        Control::TypeOk,
        Control::TypeCancel,
        Control::SetupMic,
        Control::SetupListen,
        Control::SetupListenOn,
        Control::SetupOther,
        Control::SetupHighpass,
        Control::SetupConfirm,
        Control::SetupSkip,
        Control::Engine,
        Control::Attached,
        Control::MixMicClients,
        Control::Xruns,
        Control::ListenCounters,
        Control::TapCounters,
        Control::StripMeter,
        Control::MasterMeter,
        Control::StripClip,
        Control::MasterClip,
        Control::SourceMuted,
        Control::LufsReading,
        Control::MasterGainReduction,
        Control::Latency,
        Control::RouteStatus,
        Control::DoubleCapture,
        Control::PeerRate,
        Control::ListenRateFault,
        Control::RouteSilent,
        Control::StripWave,
        Control::MasterWave,
        Control::MasterSpectrum,
        Control::LimiterHeading,
        Control::ChainHeading,
        Control::NobodyListening,
        Control::RoutedApps,
        Control::ListenPick,
        Control::ListeningOn,
        Control::ListenHardware,
        Control::ListenSpeaker,
        Control::ListenBluetooth,
    ];
}

pub fn label(control: Control) -> &'static str {
    match control {
        Control::HeaderMic => HEADER_MIC_OFF,
        Control::PresetName => "Preset name",
        Control::SavePreset => "Save preset",
        Control::PresetList => "no presets",
        Control::LoadPreset => "Load preset",
        Control::RefreshPresets => "Refresh presets",
        Control::RefreshSources => "Refresh sources",
        Control::Source => "Source",
        Control::AddStrip => "Add strip",
        Control::StripLevel | Control::MasterLevel => "Level",
        Control::StripTrim => "Trim",
        Control::Pan => "Pan",
        Control::Mute => "M",
        Control::Solo => "S",
        Control::RemoveStrip => "Remove strip",
        Control::RouteToOmamix => "Route to omamix",
        Control::AutoRoute => "Always route this app",
        Control::DuckExclude => "Don't duck",
        Control::MixMinusExclude => "Leave out of Mix Minus",
        Control::ListenExclude => "Leave out of Listen",
        Control::Effects => "Effects",
        Control::NoiseReduction => "Noise reduction",
        Control::NrAmount => "Amount",
        Control::Eq | Control::MasterEq => "EQ",
        Control::Flat => "Flat",
        Control::HighPass => "High-pass",
        Control::HighPassCutoff => "cutoff",
        Control::Compressor => "Compressor",
        Control::CompThreshold | Control::DuckThreshold => "threshold",
        Control::CompRatio => "ratio",
        Control::CompAttack | Control::DuckAttack => "attack",
        Control::CompRelease | Control::DuckRelease => "release",
        Control::CompMakeup => "Makeup gain",
        Control::Lufs => "LUFS",
        Control::Scope => "Scope",
        Control::Spectrum => "Spectrum",
        Control::AppOffer => "New app offer",
        Control::AppOfferAdd => "Add strip",
        Control::AppOfferAddRoute => "Add & route",
        Control::AppOfferDismiss => "Dismiss",
        Control::Listen => "Listen",
        Control::ListenOn => "Listen on",
        Control::ListenVolume => "Listen volume",
        Control::MixMinus => "Mix Minus for calls",
        Control::Record => "Record",
        Control::Ducking => "Ducking",
        Control::DuckTrigger => "Triggered by",
        Control::DuckDepth => "depth",
        Control::DuckHold => "hold",
        Control::ResetIntegrated => "Reset integrated",
        Control::ChainBypass => "Bypass",
        Control::ChainUp => "Up",
        Control::ChainDown => "Down",
        Control::LimitCeiling => "ceiling",
        Control::LimitLookahead => "lookahead",
        Control::ResetCeiling => "Reset ceiling",
        Control::ResetLookahead => "Reset lookahead",
        Control::TypeDb => "Type dB",
        Control::TypeOk => "OK",
        Control::TypeCancel => "Cancel",
        Control::SetupListenOn => "Turn Listen on for the chosen output",
        Control::SetupOther => "Add other desktop audio",
        Control::SetupHighpass => "High-pass the microphone at 80 Hz",
        Control::SetupConfirm => "Confirm",
        Control::SetupSkip => "Skip",
        Control::DbReadout
        | Control::EqBand
        | Control::StripGainReduction
        | Control::SetupMic
        | Control::SetupListen
        | Control::Engine
        | Control::Attached
        | Control::MixMicClients
        | Control::Xruns
        | Control::ListenCounters
        | Control::TapCounters
        | Control::StripMeter
        | Control::MasterMeter
        | Control::StripClip
        | Control::MasterClip
        | Control::SourceMuted
        | Control::HeaderMicPick
        | Control::LufsReading
        | Control::MasterGainReduction
        | Control::Latency
        | Control::RouteStatus
        | Control::DoubleCapture
        | Control::PeerRate
        | Control::ListenRateFault
        | Control::RouteSilent
        | Control::StripWave
        | Control::MasterWave
        | Control::MasterSpectrum
        | Control::LimiterHeading
        | Control::ChainHeading
        | Control::NobodyListening
        | Control::RoutedApps
        | Control::ListenPick
        | Control::ListeningOn
        | Control::ListenHardware
        | Control::ListenSpeaker
        | Control::ListenBluetooth => "",
    }
}

pub fn tooltip(control: Control) -> &'static str {
    match control {
        Control::HeaderMic => {
            "Mutes your mic strip everywhere omamix sends it. Click again to unmute."
        }
        Control::HeaderMicPick => {
            "No single mic strip was found. Mute your mic with its strip's M button."
        }
        Control::PresetName => "Name for the preset you are about to save.",
        Control::SavePreset => {
            "Saves the current mixer as a named preset. Your live settings keep autosaving as usual."
        }
        Control::PresetList => {
            "Pick a saved preset or a built-in loudness start, then press Load preset."
        }
        Control::LoadPreset => {
            "Saved presets replace the mixer. A loudness start sets only the master compressor, limiter, and LUFS."
        }
        Control::RefreshPresets => {
            "Rereads the preset folder, for presets saved by another window."
        }
        Control::RefreshSources => "Rescans audio devices and apps that are playing sound.",
        Control::Source => "The device or app the next strip will carry.",
        Control::AddStrip => "Adds a strip for the picked source to the mixer.",
        Control::StripLevel => {
            "Strip level in the mix. Default 0 dB. Ctrl-click to type, double-click for 0 dB."
        }
        Control::StripTrim => {
            "Boosts or cuts the input before effects and fader. Default 0 dB. Keep meter peaks out of the red."
        }
        Control::DbReadout => "Click to type an exact value in dB.",
        Control::Pan => "Moves this strip left or right. Default center. Double-click to center.",
        Control::Mute => "Mute: silences this strip in every output.",
        Control::Solo => "Solo: plays only soloed strips, so you can check one source alone.",
        Control::RemoveStrip => {
            "Removes this strip from the mixer. The app or device itself is not touched."
        }
        Control::RouteToOmamix => {
            "Moves this app's sound into omamix, so you hear it only through Listen."
        }
        Control::AutoRoute => {
            "Adds a rule. Whenever this app plays and has no strip, omamix adds one and routes it. Strips you already have are never changed. Untick to remove the rule."
        }
        Control::DuckExclude => {
            "Keeps this strip at full volume when Ducking lowers the others. It only applies while Ducking is on."
        }
        Control::MixMinusExclude => {
            "Callers will not hear this strip while Mix Minus for calls is on. Tick it on the call app."
        }
        Control::ListenExclude => {
            "This strip stays in Mix Mic and recordings. Soloing an excluded strip silences Listen."
        }
        Control::Effects => "Noise reduction, EQ and compressor for this strip only.",
        Control::NoiseReduction => {
            "Removes steady background noise like fans and hiss. Adds about 20 ms of delay. Default off."
        }
        Control::NrAmount => "How much cleaned sound to use. Default 1.0, fully cleaned.",
        Control::StripGainReduction => {
            "How much the compressor is turning this strip down right now."
        }
        Control::Eq => "Turns the equalizer on. Moving any band turns it on for you. Default off.",
        Control::Flat => "Sets every EQ band back to 0 dB.",
        Control::HighPass => {
            "Cuts rumble below the cutoff, like desk bumps and breath pops. Default off."
        }
        Control::HighPassCutoff => {
            "Sounds below this frequency are cut. Default 80 Hz, which suits most voices."
        }
        Control::EqBand => {
            "Boosts or cuts around this frequency. Default 0 dB. Ctrl-click to type, double-click for 0 dB."
        }
        Control::Compressor => {
            "Evens out loud and quiet parts so the level stays steady. Default off."
        }
        Control::CompThreshold => {
            "Level where compression starts. Default -18 dB; lower compresses more."
        }
        Control::CompRatio => {
            "How hard it turns down. Default 4:1: 4 dB over the threshold comes out as 1 dB."
        }
        Control::CompAttack => "How fast it reacts when sound gets loud. Default 10 ms.",
        Control::CompRelease => "How fast it lets go after sound gets quiet. Default 100 ms.",
        Control::CompMakeup => "Turns the result back up after compressing. Default 0 dB.",
        Control::Lufs => {
            "Shows loudness in LUFS, the unit streaming sites use. Around -14 to -16 suits streams."
        }
        Control::Scope => "Shows the live waveform, a scope, on the master and on each strip.",
        Control::Spectrum => "Shows a live FFT spectrum of the master output below the scope.",
        Control::AppOffer => "A new app started playing. You can add it as a strip from here.",
        Control::AppOfferAdd => "Adds this app as a new strip without routing it to omamix.",
        Control::AppOfferAddRoute => "Adds this app as a strip and turns on Route to omamix.",
        Control::AppOfferDismiss => "Hides this offer until you restart omamix or the app leaves.",
        Control::Listen => "Plays the mix to your headphones so you hear what Mix Mic sends.",
        Control::ListenOn => "Which headphones or speakers Listen plays to.",
        Control::ListenVolume => {
            "Headphone volume only. Default 0 dB. Mix Mic and recordings do not change."
        }
        Control::MixMinus => {
            "Adds a second mic, Mix Minus, for call apps. It is the mix without strips you leave out."
        }
        Control::Record => "Record the master output to a WAV file in the omamix recordings folder",
        Control::Ducking => {
            "Lowers the other strips while you talk, like a radio DJ, then brings them back. Default off."
        }
        Control::DuckTrigger => {
            "The strip whose sound makes the others duck. Default Auto uses your mic."
        }
        Control::DuckThreshold => {
            "How loud the trigger must be before ducking starts. Default -24 dB."
        }
        Control::DuckDepth => "How far the other strips drop while ducking. Default 10 dB.",
        Control::DuckAttack => "How fast the others drop once you start talking. Default 10 ms.",
        Control::DuckRelease => "How fast the others come back after you stop. Default 200 ms.",
        Control::DuckHold => {
            "How long to wait after you stop before the others come back. Default 250 ms."
        }
        Control::MasterLevel => {
            "Overall mix level before the limiter. Default 0 dB. Affects Mix Mic and Mix Minus."
        }
        Control::ResetIntegrated => "Starts the long-term loudness reading over.",
        Control::MasterEq => "Equalizer for the whole mix.",
        Control::ChainBypass => "Skips this master effect without losing its settings.",
        Control::ChainUp => "Moves this effect earlier in the master chain.",
        Control::ChainDown => "Moves this effect later in the master chain.",
        Control::LimitCeiling => "The loudest the mix can get. Default -1 dBTP.",
        Control::LimitLookahead => {
            "How far ahead the limiter looks. Default 5 ms; more is smoother but adds delay."
        }
        Control::ResetCeiling => "Sets the ceiling back to -1 dBTP.",
        Control::ResetLookahead => "Sets the lookahead back to 5 ms.",
        Control::TypeDb => "Type a level like -6 or +3, then press Enter.",
        Control::TypeOk => "Applies the typed value.",
        Control::TypeCancel => "Closes without changing the level.",
        Control::SetupMic => "The mic omamix uses for your voice strip.",
        Control::SetupListen => "Where you hear the mix. Headphones avoid echo into your mic.",
        Control::SetupListenOn => "Start with Listen on, so you hear the mix right away.",
        Control::SetupOther => {
            "Adds one strip for sound from apps that have no strip of their own."
        }
        Control::SetupHighpass => "Cuts low rumble from your mic. Good for most voices.",
        Control::SetupConfirm => "Saves these choices and opens the mixer.",
        Control::SetupSkip => "Opens the mixer with defaults and saves nothing.",
        Control::Engine => "Which audio engine omamix is running on.",
        Control::Attached => "This window controls the omamix service running in the background.",
        Control::MixMicClients => "How many apps are using Mix Mic as their microphone right now.",
        Control::Xruns => {
            "Times the audio was late. A few at startup are normal; a rising count means dropouts."
        }
        Control::ListenCounters => {
            "Listen buffer health. Underruns or overruns rising means clicks in your headphones."
        }
        Control::TapCounters => {
            "Counts null taps, short cycles, bad samples, quantum changes, and the last quantum."
        }
        Control::StripMeter => "Live level of this strip. Keep peaks out of the red.",
        Control::MasterMeter => "Live level of the whole mix.",
        Control::StripClip => "Clipping. Turn this strip down. Click to clear.",
        Control::MasterClip => "Clipping. Turn the master down. Click to clear.",
        Control::SourceMuted => "This device is muted in the system mixer, outside omamix.",
        Control::LufsReading => "Loudness now, over 3 seconds, and since the last reset.",
        Control::MasterGainReduction => {
            "How much the compressor and the limiter are turning the mix down right now."
        }
        Control::Latency => "Delay the master chain adds before sound reaches Mix Mic.",
        Control::RouteStatus => "Whether omamix has moved this app's sound in yet.",
        Control::DoubleCapture => {
            "This app records both Mix Mic and the Listen output, so the mix is recorded twice and will sound phasey. Capture only Mix Mic."
        }
        Control::PeerRate => "This strip's source rate, and the mix rate when they differ.",
        Control::ListenRateFault => {
            "Listen is silent because its rate does not match the mix and cannot be resampled."
        }
        Control::RouteSilent => {
            "Listen is off, so you will not hear this app. Mix Mic still gets it."
        }
        Control::StripWave => "Live waveform of this strip.",
        Control::MasterWave => "Live waveform of the whole mix.",
        Control::MasterSpectrum => "Live FFT of the whole mix, one bar per frequency band.",
        Control::LimiterHeading => "The last master effect. It holds peaks to the ceiling.",
        Control::ChainHeading => {
            "Ordered master effects. Bypass skips one without losing its settings."
        }
        Control::NobodyListening => "No app is using Mix Mic yet. Turn on Listen to hear the mix.",
        Control::RoutedApps => "Routed apps are heard only through Listen.",
        Control::ListenPick => "Choose headphones or speakers before Listen can play.",
        Control::ListeningOn => "Names the headphones or speakers Listen is playing to.",
        Control::ListenHardware => {
            "If this device has hardware mic monitoring, set it to playback so you do not hear your voice twice."
        }
        Control::ListenSpeaker => "This output looks like speakers. A live mic can pick it up.",
        Control::ListenBluetooth => {
            "This Bluetooth link may drop to low-quality mono while the mic is in use."
        }
    }
}

pub fn listen_line_control(line: &str) -> Option<Control> {
    if line == "Pick an output." {
        Some(Control::ListenPick)
    } else if line.starts_with("Listening on ") {
        Some(Control::ListeningOn)
    } else if line.starts_with("If this device has hardware mic monitoring") {
        Some(Control::ListenHardware)
    } else if line.starts_with("This output looks like speakers") {
        Some(Control::ListenSpeaker)
    } else if line.starts_with("This Bluetooth link may drop") {
        Some(Control::ListenBluetooth)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_control_has_a_short_plain_tooltip() {
        let mut seen = BTreeSet::new();
        for control in Control::ALL {
            let text = tooltip(*control);
            assert!(!text.is_empty(), "{control:?}");
            let cap = if *control == Control::AutoRoute {
                160
            } else {
                140
            };
            assert!(
                text.chars().count() <= cap,
                "{control:?} {}",
                text.chars().count()
            );
            assert!(!text.contains('\u{2014}'), "{control:?}");
            assert!(!text.contains('\u{2013}'), "{control:?}");
            assert!(seen.insert(*control), "duplicate {control:?}");
        }
        assert_eq!(seen.len(), Control::ALL.len());
    }

    #[test]
    fn tooltip_aligns_above_the_widget() {
        let (align, alternatives) = tooltip_aligns_above();
        assert_eq!(align, egui::RectAlign::TOP_START);
        assert!(!alternatives.is_empty());
        for candidate in alternatives {
            assert_ne!(*candidate, egui::RectAlign::BOTTOM);
            assert_ne!(*candidate, egui::RectAlign::BOTTOM_START);
            assert_ne!(*candidate, egui::RectAlign::BOTTOM_END);
        }
    }

    #[test]
    fn value_control_tooltips_name_the_default() {
        let controls = [
            Control::StripLevel,
            Control::MasterLevel,
            Control::StripTrim,
            Control::ListenVolume,
            Control::Pan,
            Control::NrAmount,
            Control::HighPassCutoff,
            Control::EqBand,
            Control::CompThreshold,
            Control::CompRatio,
            Control::CompAttack,
            Control::CompRelease,
            Control::CompMakeup,
            Control::DuckThreshold,
            Control::DuckDepth,
            Control::DuckAttack,
            Control::DuckRelease,
            Control::DuckHold,
            Control::DuckTrigger,
            Control::LimitCeiling,
            Control::LimitLookahead,
        ];
        for control in controls {
            let text = tooltip(control);
            assert!(
                text.contains("Default"),
                "{control:?} tooltip is missing Default: {text}"
            );
        }
    }
}
