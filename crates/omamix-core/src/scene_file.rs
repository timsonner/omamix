use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::auto_route::AutoRouteRule;
use crate::comp::{
    COMP_ATTACK_DEFAULT_MS, COMP_KNEE_DEFAULT_DB, COMP_MAKEUP_DEFAULT_DB, COMP_RATIO_DEFAULT,
    COMP_RELEASE_DEFAULT_MS, COMP_THRESHOLD_DEFAULT_DB, CompSettings,
};
use crate::duck::{
    DUCK_ATTACK_DEFAULT_MS, DUCK_DEPTH_DEFAULT_DB, DUCK_HOLD_DEFAULT_MS, DUCK_RELEASE_DEFAULT_MS,
    DUCK_THRESHOLD_DEFAULT_DB, Ducking,
};
use crate::effect::{EffectBlock, EffectKind, EffectParams, MasterChain};
use crate::eq::{EQ_BANDS, EqSettings, HPF_DEFAULT_HZ};
use crate::fader;
use crate::graph::{MasterBus, Scene, Strip};
use crate::limit::{LIMIT_CEILING_DEFAULT_DB, LIMIT_LOOKAHEAD_DEFAULT_MS, LimitSettings};
use crate::route::{RouteKey, SourceKind, parse_strip_request};

const SCENE_NAME: &str = "scene.toml";
const SCENES_DIR: &str = "scenes";

fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Debug)]
pub enum SceneFileError {
    Missing,
    NoHome,
    Io(std::io::Error),
    Format(String),
    InvalidPresetName,
}

impl SceneFileError {
    pub fn is_missing(&self) -> bool {
        matches!(self, SceneFileError::Missing)
    }
}

impl std::fmt::Display for SceneFileError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SceneFileError::Missing => write!(f, "scene file is missing"),
            SceneFileError::NoHome => {
                write!(f, "XDG_CONFIG_HOME and HOME are unset")
            }
            SceneFileError::Io(err) => write!(f, "{err}"),
            SceneFileError::Format(err) => write!(f, "scene file is invalid: {err}"),
            SceneFileError::InvalidPresetName => write!(f, "scene preset name is invalid"),
        }
    }
}

impl std::error::Error for SceneFileError {}

pub fn default_scene_path() -> Result<PathBuf, SceneFileError> {
    scene_config_path(
        std::env::var_os("XDG_CONFIG_HOME").as_deref(),
        std::env::var_os("HOME").as_deref(),
    )
}

pub fn omamix_config_dir(
    xdg_config_home: Option<&std::ffi::OsStr>,
    home: Option<&std::ffi::OsStr>,
) -> Result<PathBuf, SceneFileError> {
    if let Some(xdg) = xdg_config_home.filter(|value| !value.is_empty()) {
        return Ok(PathBuf::from(xdg).join("omamix"));
    }
    let Some(home) = home.filter(|value| !value.is_empty()) else {
        return Err(SceneFileError::NoHome);
    };
    Ok(PathBuf::from(home).join(".config").join("omamix"))
}

pub fn scene_config_path(
    xdg_config_home: Option<&std::ffi::OsStr>,
    home: Option<&std::ffi::OsStr>,
) -> Result<PathBuf, SceneFileError> {
    Ok(omamix_config_dir(xdg_config_home, home)?.join(SCENE_NAME))
}

pub fn scenes_config_dir() -> Result<PathBuf, SceneFileError> {
    scenes_config_dir_with(
        std::env::var_os("XDG_CONFIG_HOME").as_deref(),
        std::env::var_os("HOME").as_deref(),
    )
}

pub fn scenes_config_dir_with(
    xdg_config_home: Option<&std::ffi::OsStr>,
    home: Option<&std::ffi::OsStr>,
) -> Result<PathBuf, SceneFileError> {
    Ok(omamix_config_dir(xdg_config_home, home)?.join(SCENES_DIR))
}

pub fn sanitize_preset_name(name: &str) -> Result<String, SceneFileError> {
    let trimmed = name.trim();
    if trimmed.is_empty()
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.contains('\0')
        || trimmed == "."
        || trimmed == ".."
        || trimmed.contains("..")
    {
        return Err(SceneFileError::InvalidPresetName);
    }
    Ok(trimmed.to_string())
}

pub fn scene_preset_path(
    name: &str,
    xdg_config_home: Option<&std::ffi::OsStr>,
    home: Option<&std::ffi::OsStr>,
) -> Result<PathBuf, SceneFileError> {
    let stem = sanitize_preset_name(name)?;
    let dir = scenes_config_dir_with(xdg_config_home, home)?;
    Ok(dir.join(format!("{stem}.toml")))
}

pub fn default_scene_preset_path(name: &str) -> Result<PathBuf, SceneFileError> {
    scene_preset_path(
        name,
        std::env::var_os("XDG_CONFIG_HOME").as_deref(),
        std::env::var_os("HOME").as_deref(),
    )
}

pub fn save_scene_preset(name: &str, scene: &Scene) -> Result<(), SceneFileError> {
    save_scene_preset_at(
        name,
        scene,
        std::env::var_os("XDG_CONFIG_HOME").as_deref(),
        std::env::var_os("HOME").as_deref(),
    )
}

pub fn save_scene_preset_at(
    name: &str,
    scene: &Scene,
    xdg_config_home: Option<&std::ffi::OsStr>,
    home: Option<&std::ffi::OsStr>,
) -> Result<(), SceneFileError> {
    let path = scene_preset_path(name, xdg_config_home, home)?;
    let mut copy = scene.clone();
    copy.name = sanitize_preset_name(name)?;
    save_scene_file(&path, &copy)
}

pub fn load_scene_preset(name: &str) -> Result<Scene, SceneFileError> {
    load_scene_preset_at(
        name,
        std::env::var_os("XDG_CONFIG_HOME").as_deref(),
        std::env::var_os("HOME").as_deref(),
    )
}

pub fn load_scene_preset_at(
    name: &str,
    xdg_config_home: Option<&std::ffi::OsStr>,
    home: Option<&std::ffi::OsStr>,
) -> Result<Scene, SceneFileError> {
    sanitize_preset_name(name)?;
    let dir = scenes_config_dir_with(xdg_config_home, home)?;
    load_scene_preset_in(&dir, name)
}

pub fn list_scene_presets() -> Result<Vec<String>, SceneFileError> {
    let dir = scenes_config_dir()?;
    list_scene_presets_in(&dir)
}

pub fn list_scene_presets_in(dir: &Path) -> Result<Vec<String>, SceneFileError> {
    if !dir.is_dir() {
        return Ok(Vec::new());
    }
    let mut names = Vec::new();
    for entry in fs::read_dir(dir).map_err(SceneFileError::Io)? {
        let entry = entry.map_err(SceneFileError::Io)?;
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("toml") {
            continue;
        }
        let stem = path
            .file_stem()
            .and_then(|value| value.to_str())
            .unwrap_or_default();
        if stem.is_empty() {
            continue;
        }
        names.push(stem.to_string());
    }
    names.sort();
    names.dedup();
    Ok(names)
}

pub fn load_scene_preset_in(dir: &Path, name: &str) -> Result<Scene, SceneFileError> {
    let stem = sanitize_preset_name(name)?;
    load_scene_file(&dir.join(format!("{stem}.toml")))
}

pub fn save_scene_file(path: &Path, scene: &Scene) -> Result<(), SceneFileError> {
    let body = scene_to_toml(scene)?;
    write_atomic(path, &body)
}

pub fn load_scene_file(path: &Path) -> Result<Scene, SceneFileError> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Err(SceneFileError::Missing);
        }
        Err(err) => return Err(SceneFileError::Io(err)),
    };
    scene_from_toml(&text)
}

pub fn scene_to_toml(scene: &Scene) -> Result<String, SceneFileError> {
    let document = SceneDocument::from_scene(scene);
    toml::to_string_pretty(&document).map_err(|err| SceneFileError::Format(err.to_string()))
}

pub fn setup_marked_done(text: &str) -> bool {
    let Ok(value) = toml::from_str::<toml::Value>(text) else {
        return true;
    };
    match value.get("setup_done") {
        Some(toml::Value::Boolean(done)) => *done,
        _ => true,
    }
}

pub fn scene_from_toml(text: &str) -> Result<Scene, SceneFileError> {
    let mut value: toml::Value =
        toml::from_str(text).map_err(|err| SceneFileError::Format(err.to_string()))?;
    supply_nr_defaults(&mut value);
    supply_display_defaults(&mut value);
    let document =
        SceneDocument::deserialize(value).map_err(|err| SceneFileError::Format(err.to_string()))?;
    document.into_scene()
}

fn supply_nr_defaults(value: &mut toml::Value) {
    let toml::Value::Table(root) = value else {
        return;
    };
    let Some(toml::Value::Array(strips)) = root.get_mut("strips") else {
        return;
    };
    for strip in strips {
        let toml::Value::Table(table) = strip else {
            continue;
        };
        table
            .entry("nr_enabled")
            .or_insert(toml::Value::Boolean(false));
        table.entry("nr_mix").or_insert(toml::Value::Float(1.0));
    }
}

fn supply_display_defaults(value: &mut toml::Value) {
    let toml::Value::Table(root) = value else {
        return;
    };
    let Some(toml::Value::Table(master)) = root.get_mut("master") else {
        return;
    };
    master
        .entry("show_lufs")
        .or_insert(toml::Value::Boolean(false));
    master
        .entry("show_scope")
        .or_insert(toml::Value::Boolean(false));
}

fn write_atomic(path: &Path, body: &str) -> Result<(), SceneFileError> {
    let parent = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
        _ => PathBuf::from("."),
    };
    crate::ensure_dir(&parent).map_err(SceneFileError::Io)?;
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(SCENE_NAME);
    let tmp = parent.join(format!(".{file_name}.tmp-{}", std::process::id()));
    let write_result = (|| -> Result<(), SceneFileError> {
        let mut file = File::create(&tmp).map_err(SceneFileError::Io)?;
        file.write_all(body.as_bytes())
            .map_err(SceneFileError::Io)?;
        file.sync_all().map_err(SceneFileError::Io)?;
        Ok(())
    })();
    if let Err(err) = write_result {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    if let Err(err) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(SceneFileError::Io(err));
    }
    Ok(())
}

fn default_version() -> u32 {
    1
}

fn default_rate() -> u32 {
    48_000
}

fn default_hpf() -> f32 {
    HPF_DEFAULT_HZ
}

fn default_threshold() -> f32 {
    COMP_THRESHOLD_DEFAULT_DB
}

fn default_ratio() -> f32 {
    COMP_RATIO_DEFAULT
}

fn default_attack() -> f32 {
    COMP_ATTACK_DEFAULT_MS
}

fn default_release() -> f32 {
    COMP_RELEASE_DEFAULT_MS
}

fn default_knee() -> f32 {
    COMP_KNEE_DEFAULT_DB
}

fn default_makeup() -> f32 {
    COMP_MAKEUP_DEFAULT_DB
}

fn default_ceiling() -> f32 {
    LIMIT_CEILING_DEFAULT_DB
}

fn default_lookahead() -> f32 {
    LIMIT_LOOKAHEAD_DEFAULT_MS
}

fn default_enabled() -> bool {
    true
}

fn default_route_to_omamix() -> bool {
    true
}

fn default_setup_done() -> bool {
    true
}

fn default_duck_threshold() -> f32 {
    DUCK_THRESHOLD_DEFAULT_DB
}

fn default_duck_depth() -> f32 {
    DUCK_DEPTH_DEFAULT_DB
}

fn default_duck_attack() -> f32 {
    DUCK_ATTACK_DEFAULT_MS
}

fn default_duck_release() -> f32 {
    DUCK_RELEASE_DEFAULT_MS
}

fn default_duck_hold() -> f32 {
    DUCK_HOLD_DEFAULT_MS
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct SceneDocument {
    #[serde(default = "default_version")]
    version: u32,
    #[serde(default)]
    name: String,
    #[serde(default)]
    master: MasterDocument,
    #[serde(default)]
    strips: Vec<StripDocument>,
    #[serde(default)]
    ducking: DuckDocument,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    auto_route: Vec<AutoRouteDocument>,
    #[serde(default = "default_setup_done")]
    setup_done: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct AutoRouteDocument {
    #[serde(default)]
    application_name: String,
    #[serde(default)]
    binary: String,
    #[serde(default)]
    node_name: String,
    #[serde(default)]
    strip_name: String,
    #[serde(default = "default_route_to_omamix")]
    route_to_omamix: bool,
    #[serde(default = "default_enabled")]
    enabled: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct MasterDocument {
    #[serde(default)]
    fader_db: f32,
    #[serde(default)]
    listen_trim_db: f32,
    #[serde(default)]
    eq_enabled: bool,
    #[serde(default)]
    compressor_enabled: bool,
    #[serde(default = "default_enabled")]
    limiter_enabled: bool,
    #[serde(default = "default_ceiling")]
    limiter_ceiling_dbtp: f32,
    #[serde(default)]
    monitor_mix: bool,
    #[serde(default)]
    monitor_sink: String,
    show_lufs: bool,
    show_scope: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    show_spectrum: bool,
    #[serde(default)]
    eq: EqDocument,
    #[serde(default)]
    compressor: CompDocument,
    #[serde(default)]
    limiter: LimitDocument,
    /// Absent on a scene written before the chain. Load builds the default.
    #[serde(default)]
    chain: Option<Vec<ChainEntryDocument>>,
    #[serde(default)]
    publish_mix_minus: bool,
}

impl Default for MasterDocument {
    fn default() -> Self {
        Self {
            fader_db: 0.0,
            listen_trim_db: 0.0,
            eq_enabled: false,
            compressor_enabled: false,
            limiter_enabled: true,
            limiter_ceiling_dbtp: LIMIT_CEILING_DEFAULT_DB,
            monitor_mix: false,
            monitor_sink: String::new(),
            show_lufs: false,
            show_scope: false,
            show_spectrum: false,
            eq: EqDocument::default(),
            compressor: CompDocument::default(),
            limiter: LimitDocument::default(),
            chain: None,
            publish_mix_minus: false,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct StripDocument {
    role: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    id: u64,
    #[serde(default)]
    fader_db: f32,
    #[serde(default)]
    trim_db: f32,
    #[serde(default)]
    mute: bool,
    #[serde(default)]
    solo: bool,
    #[serde(default)]
    pan: f32,
    #[serde(default = "default_enabled")]
    enabled: bool,
    #[serde(default, skip_serializing)]
    monitor_headphones: bool,
    #[serde(default)]
    route_to_omamix: bool,
    #[serde(default)]
    eq_enabled: bool,
    #[serde(default)]
    eq: EqDocument,
    #[serde(default)]
    compressor: CompDocument,
    #[serde(default)]
    duck_exclude: bool,
    #[serde(default)]
    mix_minus_exclude: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    listen_exclude: bool,
    nr_enabled: bool,
    nr_mix: f32,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct EqDocument {
    #[serde(default = "default_rate")]
    sample_rate: u32,
    #[serde(default)]
    hpf_enabled: bool,
    #[serde(default = "default_hpf")]
    hpf_hz: f32,
    #[serde(default)]
    bands: [f32; EQ_BANDS],
}

impl Default for EqDocument {
    fn default() -> Self {
        Self::from_settings(EqSettings::flat(48_000))
    }
}

impl EqDocument {
    fn from_settings(settings: EqSettings) -> Self {
        Self {
            sample_rate: settings.sample_rate(),
            hpf_enabled: settings.hpf_enabled(),
            hpf_hz: settings.hpf_hz(),
            bands: settings.band_db(),
        }
    }

    fn into_settings(self) -> EqSettings {
        let mut settings = EqSettings::flat(self.sample_rate);
        settings.set_hpf_enabled(self.hpf_enabled);
        settings.set_hpf_hz(self.hpf_hz);
        for (index, gain) in self.bands.into_iter().enumerate() {
            let _ = settings.set_band(index, gain);
        }
        settings
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct CompDocument {
    #[serde(default = "default_rate")]
    sample_rate: u32,
    #[serde(default)]
    enabled: bool,
    #[serde(default = "default_threshold")]
    threshold_db: f32,
    #[serde(default = "default_ratio")]
    ratio: f32,
    #[serde(default = "default_attack")]
    attack_ms: f32,
    #[serde(default = "default_release")]
    release_ms: f32,
    #[serde(default = "default_knee")]
    knee_db: f32,
    #[serde(default = "default_makeup")]
    makeup_db: f32,
}

impl Default for CompDocument {
    fn default() -> Self {
        Self::from_settings(CompSettings::bypass(48_000))
    }
}

impl CompDocument {
    fn from_settings(settings: CompSettings) -> Self {
        Self {
            sample_rate: settings.sample_rate(),
            enabled: settings.enabled(),
            threshold_db: settings.threshold_db(),
            ratio: settings.ratio(),
            attack_ms: settings.attack_ms(),
            release_ms: settings.release_ms(),
            knee_db: settings.knee_db(),
            makeup_db: settings.makeup_db(),
        }
    }

    fn into_settings(self) -> CompSettings {
        let mut settings = CompSettings::bypass(self.sample_rate);
        settings.set_enabled(self.enabled);
        settings.set_threshold_db(self.threshold_db);
        settings.set_ratio(self.ratio);
        settings.set_attack_ms(self.attack_ms);
        settings.set_release_ms(self.release_ms);
        settings.set_knee_db(self.knee_db);
        settings.set_makeup_db(self.makeup_db);
        settings
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct LimitDocument {
    #[serde(default = "default_rate")]
    sample_rate: u32,
    #[serde(default = "default_enabled")]
    enabled: bool,
    #[serde(default = "default_ceiling")]
    ceiling_db: f32,
    #[serde(default = "default_lookahead")]
    lookahead_ms: f32,
}

impl Default for LimitDocument {
    fn default() -> Self {
        Self::from_settings(LimitSettings::master(48_000))
    }
}

impl LimitDocument {
    fn from_settings(settings: LimitSettings) -> Self {
        Self {
            sample_rate: settings.sample_rate(),
            enabled: settings.enabled(),
            ceiling_db: settings.ceiling_db(),
            lookahead_ms: settings.lookahead_ms(),
        }
    }

    fn into_settings(self) -> LimitSettings {
        let mut settings = LimitSettings::bypass(self.sample_rate);
        settings.set_enabled(self.enabled);
        settings.set_ceiling_db(self.ceiling_db);
        settings.set_lookahead_ms(self.lookahead_ms);
        settings
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct ChainEntryDocument {
    kind: String,
    #[serde(default)]
    bypass: bool,
    #[serde(default)]
    params: Option<toml::Value>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct GainParamDocument {
    #[serde(default)]
    gain_db: f32,
}

impl Default for GainParamDocument {
    fn default() -> Self {
        Self { gain_db: 0.0 }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct DuckDocument {
    #[serde(default)]
    enabled: bool,
    #[serde(default = "default_duck_threshold")]
    threshold_db: f32,
    #[serde(default = "default_duck_depth")]
    depth_db: f32,
    #[serde(default = "default_duck_attack")]
    attack_ms: f32,
    #[serde(default = "default_duck_release")]
    release_ms: f32,
    #[serde(default = "default_duck_hold")]
    hold_ms: f32,
    #[serde(default)]
    sidechain: String,
}

impl Default for DuckDocument {
    fn default() -> Self {
        Self::from_ducking(&Ducking::off())
    }
}

impl DuckDocument {
    fn from_ducking(ducking: &Ducking) -> Self {
        Self {
            enabled: ducking.enabled(),
            threshold_db: ducking.threshold_db(),
            depth_db: ducking.depth_db(),
            attack_ms: ducking.attack_ms(),
            release_ms: ducking.release_ms(),
            hold_ms: ducking.hold_ms(),
            sidechain: ducking.sidechain().to_string(),
        }
    }

    fn into_ducking(self) -> Ducking {
        let mut ducking = Ducking::off();
        ducking.set_enabled(self.enabled);
        ducking.set_threshold_db(self.threshold_db);
        ducking.set_depth_db(self.depth_db);
        ducking.set_attack_ms(self.attack_ms);
        ducking.set_release_ms(self.release_ms);
        ducking.set_hold_ms(self.hold_ms);
        ducking.set_sidechain(&self.sidechain);
        ducking
    }
}

impl SceneDocument {
    fn from_scene(scene: &Scene) -> Self {
        Self {
            version: default_version(),
            name: scene.name.clone(),
            master: MasterDocument::from_master(&scene.master),
            strips: scene.strips.iter().map(StripDocument::from_strip).collect(),
            ducking: DuckDocument::from_ducking(&scene.ducking),
            auto_route: scene.auto_route.iter().map(document_from_rule).collect(),
            setup_done: true,
        }
    }

    fn into_scene(self) -> Result<Scene, SceneFileError> {
        let mut scene = Scene::empty(self.name);
        scene.master = self.master.into_master()?;
        scene.ducking = self.ducking.into_ducking();
        for (index, doc) in self.auto_route.into_iter().enumerate() {
            scene.auto_route.push(rule_from_document(doc, index));
        }
        for (index, strip) in self.strips.into_iter().enumerate() {
            scene.strips.push(strip.into_strip(index)?);
        }
        Ok(scene)
    }
}

impl MasterDocument {
    fn from_master(master: &MasterBus) -> Self {
        Self {
            fader_db: finite_fader(master.fader_db()),
            listen_trim_db: master.listen_trim_db(),
            eq_enabled: master.eq_enabled,
            compressor_enabled: master.compressor_enabled,
            limiter_enabled: master.limiter_enabled,
            limiter_ceiling_dbtp: master.limiter_ceiling_dbtp,
            monitor_mix: master.monitor_mix,
            monitor_sink: master.monitor_sink.clone(),
            show_lufs: master.show_lufs,
            show_scope: master.show_scope,
            show_spectrum: master.show_spectrum,
            eq: EqDocument::from_settings(master.eq),
            compressor: CompDocument::from_settings(master.comp),
            limiter: LimitDocument::from_settings(master.limit),
            chain: Some(chain_entries(&master.chain)),
            publish_mix_minus: master.publish_mix_minus,
        }
    }

    fn into_master(self) -> Result<MasterBus, SceneFileError> {
        let mut master = MasterBus::default();
        master.set_fader_db(self.fader_db);
        master.set_listen_trim_db(self.listen_trim_db);
        master.eq_enabled = self.eq_enabled;
        master.compressor_enabled = self.compressor_enabled;
        master.limiter_enabled = self.limiter_enabled;
        master.limiter_ceiling_dbtp = self.limiter_ceiling_dbtp;
        master.monitor_mix = self.monitor_mix;
        master.monitor_sink = self.monitor_sink;
        master.show_lufs = self.show_lufs;
        master.show_scope = self.show_scope;
        master.show_spectrum = self.show_spectrum;
        master.publish_mix_minus = self.publish_mix_minus;
        master.eq = self.eq.into_settings();
        master.comp = self.compressor.into_settings();
        master.limit = self.limiter.into_settings();
        match self.chain {
            None => master.chain = MasterChain::from_settings(master.comp, master.limit),
            Some(entries) => {
                let (chain, warnings) = chain_from_entries(&entries)?;
                for warning in &warnings {
                    eprintln!("omamix: warning: master chain {warning}");
                }
                if let Some(settings) = chain.compressor_settings() {
                    master.comp = settings;
                    master.compressor_enabled = settings.enabled();
                }
                if let Some(settings) = chain.limiter_settings() {
                    master.limit = settings;
                    master.limiter_enabled = settings.enabled();
                    master.limiter_ceiling_dbtp = settings.ceiling_db();
                }
                master.chain = chain;
            }
        }
        Ok(master)
    }
}

fn document_value<T: Serialize>(value: &T) -> toml::Value {
    toml::to_string(value)
        .ok()
        .and_then(|text| toml::from_str(&text).ok())
        .unwrap_or_else(|| toml::Value::Table(toml::map::Map::new()))
}

fn document_from_value<T>(value: Option<&toml::Value>) -> Result<T, SceneFileError>
where
    T: serde::de::DeserializeOwned + Default,
{
    let Some(value) = value else {
        return Ok(T::default());
    };
    T::deserialize(value.clone()).map_err(|err| SceneFileError::Format(err.to_string()))
}

fn chain_entries(chain: &MasterChain) -> Vec<ChainEntryDocument> {
    chain
        .blocks()
        .iter()
        .map(|block| {
            let params = match block.params() {
                EffectParams::Compressor { .. } => block
                    .comp_settings()
                    .map(|settings| document_value(&CompDocument::from_settings(settings))),
                EffectParams::Limiter { .. } => block
                    .limit_settings()
                    .map(|settings| document_value(&LimitDocument::from_settings(settings))),
                EffectParams::Gain { gain_db } => {
                    Some(document_value(&GainParamDocument { gain_db }))
                }
            };
            ChainEntryDocument {
                kind: block.kind_id().to_string(),
                bypass: block.bypassed(),
                params,
            }
        })
        .collect()
}

fn chain_from_entries(
    entries: &[ChainEntryDocument],
) -> Result<(MasterChain, Vec<String>), SceneFileError> {
    let mut warnings = Vec::new();
    let mut blocks = Vec::new();
    for entry in entries {
        let Some(kind) = EffectKind::parse(&entry.kind) else {
            warnings.push(format!("skipped unknown effect '{}'", entry.kind));
            continue;
        };
        let mut block = match kind {
            EffectKind::Compressor => {
                let doc = document_from_value::<CompDocument>(entry.params.as_ref())?;
                EffectBlock::compressor(doc.into_settings())
            }
            EffectKind::Limiter => {
                let doc = document_from_value::<LimitDocument>(entry.params.as_ref())?;
                EffectBlock::limiter(doc.into_settings())
            }
            EffectKind::Gain => {
                let doc = document_from_value::<GainParamDocument>(entry.params.as_ref())?;
                EffectBlock::gain(doc.gain_db)
            }
        };
        block.set_bypass(entry.bypass);
        blocks.push(block);
    }
    let (chain, more) = MasterChain::from_blocks(&blocks);
    warnings.extend(more);
    Ok((chain, warnings))
}

impl StripDocument {
    fn from_strip(strip: &Strip) -> Self {
        Self {
            role: role_token(&strip.source),
            name: strip.name.clone(),
            id: strip.id.0,
            fader_db: finite_fader(strip.fader_db),
            trim_db: strip.input_gain_db,
            mute: strip.mute,
            solo: strip.solo,
            pan: finite_pan(strip.pan),
            enabled: strip.enabled,
            monitor_headphones: false,
            route_to_omamix: strip.route_to_omamix,
            eq_enabled: strip.eq_enabled,
            eq: EqDocument::from_settings(strip.eq),
            compressor: CompDocument::from_settings(strip.comp),
            duck_exclude: strip.duck_exclude,
            mix_minus_exclude: strip.mix_minus_exclude,
            listen_exclude: strip.listen_exclude,
            nr_enabled: strip.nr_enabled,
            nr_mix: strip.nr_mix,
        }
    }

    fn into_strip(self, index: usize) -> Result<Strip, SceneFileError> {
        let source = source_from_role(&self.role)?;
        let id = if self.id == 0 {
            (index + 1) as u64
        } else {
            self.id
        };
        let mut strip = Strip::new(id, self.name, source);
        strip.fader_db = finite_fader(self.fader_db);
        strip.set_input_gain_db(self.trim_db);
        strip.mute = self.mute;
        strip.solo = self.solo;
        strip.pan = finite_pan(self.pan);
        strip.enabled = self.enabled;
        let _ = self.monitor_headphones;
        strip.route_to_omamix = self.route_to_omamix;
        strip.eq_enabled = self.eq_enabled;
        strip.eq = self.eq.into_settings();
        strip.comp = self.compressor.into_settings();
        strip.duck_exclude = self.duck_exclude;
        strip.mix_minus_exclude = self.mix_minus_exclude;
        strip.listen_exclude = self.listen_exclude;
        strip.nr_enabled = self.nr_enabled;
        strip.set_nr_mix(self.nr_mix);
        Ok(strip)
    }
}

fn document_from_rule(rule: &AutoRouteRule) -> AutoRouteDocument {
    AutoRouteDocument {
        application_name: rule.application_name.clone(),
        binary: rule.binary.clone(),
        node_name: rule.node_name.clone(),
        strip_name: rule.strip_name.clone(),
        route_to_omamix: rule.route_to_omamix,
        enabled: rule.enabled,
    }
}

fn rule_from_document(doc: AutoRouteDocument, index: usize) -> AutoRouteRule {
    let rule = AutoRouteRule {
        application_name: doc.application_name.trim().to_string(),
        binary: doc.binary.trim().to_string(),
        node_name: doc.node_name.trim().to_string(),
        strip_name: doc.strip_name.trim().to_string(),
        route_to_omamix: doc.route_to_omamix,
        enabled: doc.enabled,
    };
    if !rule.is_valid() {
        let n = index + 1;
        eprintln!("omamix: warning: auto-route rule {n} has no match field and does nothing");
    }
    rule
}

fn role_token(source: &SourceKind) -> String {
    match source {
        SourceKind::DefaultSource => "default".to_string(),
        SourceKind::OtherDesktopAudio => "other".to_string(),
        SourceKind::CaptureDevice { node_name } => format!("device:{node_name}"),
        SourceKind::Application(key) => {
            format!("app:{}:{}", key.application_name, key.binary)
        }
    }
}

fn source_from_role(role: &str) -> Result<SourceKind, SceneFileError> {
    match parse_strip_request(role).map_err(SceneFileError::Format)? {
        crate::route::StripRequest::Other => Ok(SourceKind::OtherDesktopAudio),
        crate::route::StripRequest::Default => Ok(SourceKind::DefaultSource),
        crate::route::StripRequest::Device(node_name) => {
            Ok(SourceKind::CaptureDevice { node_name })
        }
        crate::route::StripRequest::App { name, binary } => {
            Ok(SourceKind::Application(RouteKey::new(name, binary)))
        }
    }
}

fn finite_fader(db: f32) -> f32 {
    fader::sanitize_fader_db(db)
}

fn finite_pan(pan: f32) -> f32 {
    if pan.is_finite() {
        pan.clamp(-1.0, 1.0)
    } else {
        0.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::StripId;

    fn sample_scene() -> Scene {
        let mut scene = Scene::empty("desk");
        scene.master.set_fader_db(-6.0);
        scene.master.eq_enabled = true;
        scene.master.compressor_enabled = true;
        scene.master.limiter_enabled = true;
        scene.master.limiter_ceiling_dbtp = -2.0;
        scene.master.monitor_mix = true;
        scene.master.monitor_sink = "default".to_string();
        scene.master.eq.set_hpf_enabled(true);
        scene.master.eq.set_hpf_hz(100.0);
        assert!(scene.master.eq.set_band(4, 3.0));
        scene.master.comp.set_enabled(true);
        scene.master.comp.set_threshold_db(-24.0);
        scene.master.comp.set_ratio(2.0);
        scene.master.comp.set_attack_ms(20.0);
        scene.master.comp.set_release_ms(200.0);
        scene.master.comp.set_knee_db(6.0);
        scene.master.comp.set_makeup_db(1.0);
        scene.master.limit.set_enabled(true);
        scene.master.limit.set_ceiling_db(-2.0);
        scene.master.limit.set_lookahead_ms(10.0);
        scene.master.sync_chain_params();

        let mut device = Strip::new(
            4,
            "mic",
            SourceKind::CaptureDevice {
                node_name: "node-a".into(),
            },
        );
        device.fader_db = -3.0;
        device.set_input_gain_db(2.0);
        device.mute = true;
        device.solo = true;
        device.pan = -0.5;
        device.enabled = false;
        device.eq_enabled = true;
        device.eq.set_hpf_enabled(true);
        assert!(device.eq.set_band(1, -6.0));
        device.comp.set_enabled(true);
        device.comp.set_threshold_db(-12.0);
        scene.strips.push(device);
        scene
            .strips
            .push(Strip::new(5, "default", SourceKind::DefaultSource));
        scene.strips.push(Strip::new(
            6,
            "player",
            SourceKind::Application(RouteKey::new("player", "player-bin")),
        ));
        scene
            .strips
            .push(Strip::new(7, "other", SourceKind::OtherDesktopAudio));
        scene
    }

    #[test]
    fn scene_toml_round_trips() {
        let scene = sample_scene();
        let text = scene_to_toml(&scene).unwrap();
        assert!(text.contains("role = \"device:node-a\""));
        assert!(text.contains("role = \"default\""));
        assert!(text.contains("role = \"app:player:player-bin\""));
        assert!(text.contains("role = \"other\""));
        assert!(text.contains("eq_enabled = true"));
        assert!(text.contains("hpf_hz"));
        assert!(text.contains("threshold_db"));
        assert!(!text.contains("node_id"));
        let loaded = scene_from_toml(&text).unwrap();
        assert_eq!(loaded, scene);
        let again = scene_from_toml(&scene_to_toml(&loaded).unwrap()).unwrap();
        assert_eq!(again, scene);
        noise_reduction_keys_round_trip_and_stay_off_when_omitted();
    }

    #[test]
    fn route_to_omamix_round_trips_and_absent_key_loads_false() {
        let mut scene = sample_scene();
        scene.strips[2].route_to_omamix = true;
        let text = scene_to_toml(&scene).unwrap();
        let loaded = scene_from_toml(&text).unwrap();
        assert!(loaded.strips[2].route_to_omamix);
        assert!(!loaded.strips[0].route_to_omamix);
        let bare = text
            .lines()
            .filter(|line| !line.contains("route_to_omamix"))
            .collect::<Vec<_>>()
            .join("\n");
        let old = scene_from_toml(&bare).unwrap();
        assert!(old.strips.iter().all(|strip| !strip.route_to_omamix));
    }

    #[test]
    fn mix_minus_flags_round_trip_and_absent_keys_load_false() {
        let mut scene = sample_scene();
        scene.master.publish_mix_minus = true;
        scene.strips[1].mix_minus_exclude = true;
        let text = scene_to_toml(&scene).unwrap();
        assert!(text.contains("publish_mix_minus = true"));
        assert!(text.contains("mix_minus_exclude = true"));
        let loaded = scene_from_toml(&text).unwrap();
        assert!(loaded.master.publish_mix_minus);
        assert!(loaded.strips[1].mix_minus_exclude);
        assert!(!loaded.strips[0].mix_minus_exclude);
        let bare = text
            .lines()
            .filter(|line| {
                !line.contains("publish_mix_minus") && !line.contains("mix_minus_exclude")
            })
            .collect::<Vec<_>>()
            .join("\n");
        let old = scene_from_toml(&bare).unwrap();
        assert!(!old.master.publish_mix_minus);
        assert!(old.strips.iter().all(|strip| !strip.mix_minus_exclude));
    }

    #[test]
    fn listen_exclude_round_trips_and_false_is_omitted() {
        let mut scene = sample_scene();
        scene.strips[1].listen_exclude = true;
        let text = scene_to_toml(&scene).unwrap();
        assert!(text.contains("listen_exclude = true"));
        let loaded = scene_from_toml(&text).unwrap();
        assert!(loaded.strips[1].listen_exclude);
        assert!(!loaded.strips[0].listen_exclude);
        let bare = text
            .lines()
            .filter(|line| !line.contains("listen_exclude"))
            .collect::<Vec<_>>()
            .join("\n");
        let old = scene_from_toml(&bare).unwrap();
        assert!(old.strips.iter().all(|strip| !strip.listen_exclude));
        scene.strips[1].listen_exclude = false;
        let quiet = scene_to_toml(&scene).unwrap();
        assert!(!quiet.contains("listen_exclude"));
    }

    fn noise_reduction_keys_round_trip_and_stay_off_when_omitted() {
        let mut scene = Scene::empty("voice");
        let mut mic = Strip::new(
            3,
            "mic",
            SourceKind::CaptureDevice {
                node_name: "node-a".into(),
            },
        );
        mic.nr_enabled = true;
        mic.set_nr_mix(0.35);
        scene.strips.push(mic);
        let mut player = Strip::new(
            4,
            "player",
            SourceKind::Application(RouteKey::new("player", "player-bin")),
        );
        player.nr_enabled = false;
        player.set_nr_mix(f32::NAN);
        scene.strips.push(player);
        let text = scene_to_toml(&scene).unwrap();
        assert!(text.contains("nr_enabled = true"));
        assert!(text.contains("nr_mix = 0.35"));
        let loaded = scene_from_toml(&text).unwrap();
        assert!(loaded.strips[0].nr_enabled);
        assert_eq!(loaded.strips[0].nr_mix, 0.35);
        assert!(!loaded.strips[1].nr_enabled);
        assert_eq!(loaded.strips[1].nr_mix, 1.0);
        let bare = "\
version = 1
name = \"voice\"

[[strips]]
role = \"app:player:player-bin\"
";
        let bare = scene_from_toml(bare).unwrap();
        assert!(!bare.strips[0].nr_enabled);
        assert_eq!(bare.strips[0].nr_mix, 1.0);
        assert!(matches!(bare.strips[0].source, SourceKind::Application(_)));
    }

    #[test]
    fn a_route_key_pid_is_not_stored() {
        let mut scene = Scene::empty("desk");
        let mut key = RouteKey::new("player", "player-bin");
        key.pid = Some(424_242);
        key.object_serial = Some(99);
        key.media_name = "tab".into();
        scene
            .strips
            .push(Strip::new(1, "player", SourceKind::Application(key)));
        let text = scene_to_toml(&scene).unwrap();
        assert!(!text.contains("424242"));
        assert!(!text.contains("424_242"));
        assert!(text.contains("app:player:player-bin"));
        let loaded = scene_from_toml(&text).unwrap();
        match &loaded.strips[0].source {
            SourceKind::Application(key) => {
                assert!(key.pid.is_none());
                assert!(key.object_serial.is_none());
                assert!(key.media_name.is_empty());
                assert_eq!(key.application_name, "player");
                assert_eq!(key.binary, "player-bin");
            }
            other => panic!("role became {other:?}"),
        }
    }

    #[test]
    fn listen_trim_round_trips_and_clamps() {
        let mut scene = Scene::empty("listen");
        scene.master.set_listen_trim_db(6.0);
        let text = scene_to_toml(&scene).unwrap();
        assert!(text.contains("listen_trim_db"));
        let loaded = scene_from_toml(&text).unwrap();
        assert_eq!(loaded.master.listen_trim_db(), 6.0);
        scene.master.set_listen_trim_db(40.0);
        assert_eq!(
            scene.master.listen_trim_db(),
            crate::graph::LISTEN_TRIM_MAX_DB
        );
        scene.master.set_listen_trim_db(-80.0);
        assert_eq!(
            scene.master.listen_trim_db(),
            crate::graph::LISTEN_TRIM_MIN_DB
        );
        scene.master.set_listen_trim_db(f32::NAN);
        assert_eq!(scene.master.listen_trim_db(), 0.0);
        let bare = scene_from_toml("version = 1\nname = \"old\"\n").unwrap();
        assert_eq!(bare.master.listen_trim_db(), 0.0);
    }

    #[test]
    fn an_old_scene_with_the_headphones_flag_loads_and_spawns_no_cue() {
        let text = r#"
version = 1
name = "old"
[[strips]]
role = "app:player:player"
name = "player"
monitor_headphones = true
"#;
        let scene = scene_from_toml(text).unwrap();
        assert_eq!(scene.strips.len(), 1);
        assert!(!scene.strips[0].route_to_omamix);
        let saved = scene_to_toml(&scene).unwrap();
        assert!(!saved.contains("monitor_headphones"));
        assert!(!saved.contains("listen_exclude"));
        assert!(!scene.strips[0].listen_exclude);
        assert!(!saved.contains("cue_trim_db"));
        for output in scene.owned_outputs() {
            for (_, value) in crate::graph::owned_output_properties(&output) {
                assert!(!value.contains("headphone"), "{value}");
            }
        }
    }

    #[test]
    fn an_invalid_scene_file_is_an_error() {
        let err = scene_from_toml("{{{ not a scene").unwrap_err();
        assert!(matches!(err, SceneFileError::Format(_)));
        let err = scene_from_toml("version = \"nope\"\n").unwrap_err();
        assert!(matches!(err, SceneFileError::Format(_)));
        let err = scene_from_toml("version = 1\n[[strips]]\nrole = \"nope\"\n").unwrap_err();
        assert!(matches!(err, SceneFileError::Format(_)));
    }

    #[test]
    fn a_newer_version_and_unknown_fields_still_load() {
        let text = r#"
version = 9
name = "later"
extra = true

[master]
fader_db = -6.0
spare = 1

[[strips]]
role = "device:node-a"
fader_db = -3.0
trim_db = 2.0
mute = true
future = "ok"

[[strips]]
role = "default"

[[strips]]
role = "app:player:player-bin"

[[strips]]
role = "other"
"#;
        let scene = scene_from_toml(text).unwrap();
        assert!(scene.auto_route.is_empty());
        assert_eq!(scene.name, "later");
        assert_eq!(scene.master.fader_db(), -6.0);
        assert_eq!(scene.master.listen_trim_db(), 0.0);
        assert_eq!(scene.strips.len(), 4);
        assert_eq!(scene.strips[0].id, StripId(1));
        assert_eq!(scene.strips[0].fader_db, -3.0);
        assert_eq!(scene.strips[0].input_gain_db, 2.0);
        assert!(scene.strips[0].mute);
        assert!(matches!(
            scene.strips[0].source,
            SourceKind::CaptureDevice { ref node_name } if node_name == "node-a"
        ));
        assert!(matches!(scene.strips[1].source, SourceKind::DefaultSource));
        assert!(matches!(scene.strips[2].source, SourceKind::Application(_)));
        assert!(matches!(
            scene.strips[3].source,
            SourceKind::OtherDesktopAudio
        ));
        assert_eq!(scene.strips[1].eq, EqSettings::flat(48_000));
        assert_eq!(scene.strips[1].comp, CompSettings::bypass(48_000));
        assert!(!scene.strips[0].eq_enabled);
        assert!(!scene.strips[0].eq.hpf_enabled());
        assert_eq!(scene.strips[0].eq.hpf_hz(), HPF_DEFAULT_HZ);
        assert_eq!(scene.strips[0].eq.band_db(), [0.0; EQ_BANDS]);
        assert_eq!(scene.strips[0].comp, CompSettings::bypass(48_000));
        assert!(!scene.master.eq_enabled);
        assert_eq!(scene.master.eq, EqSettings::flat(48_000));
        assert!(!scene.master.eq.hpf_enabled());
        assert_eq!(scene.master.eq.hpf_hz(), HPF_DEFAULT_HZ);
        assert_eq!(scene.master.comp, CompSettings::bypass(48_000));
        assert_eq!(scene.master.chain, MasterChain::standard());
        assert_eq!(scene.master.limit, LimitSettings::master(48_000));
        assert!(!scene.ducking.enabled());
        assert_eq!(scene.ducking.threshold_db(), DUCK_THRESHOLD_DEFAULT_DB);
        assert!(!scene.strips[0].duck_exclude);
        assert!(!scene.strips[0].nr_enabled);
        assert_eq!(scene.strips[0].nr_mix, 1.0);
        assert!(!scene.strips[2].nr_enabled);
        assert!(scene.master.monitor_sink.is_empty());
        assert!(!scene.master.monitor_mix);
        assert!(!scene.master.show_lufs);
        assert!(!scene.master.show_scope);
        let bare = "\
version = 1
name = \"old\"

[master]
fader_db = -3.0
";
        let scene = scene_from_toml(bare).unwrap();
        assert!(!scene.master.show_lufs);
        assert!(!scene.master.show_scope);
        assert_eq!(scene.master.fader_db(), -3.0);
        let mut scene = scene;
        scene.master.show_lufs = true;
        scene.master.show_scope = true;
        let text = scene_to_toml(&scene).unwrap();
        assert!(text.contains("show_lufs = true"));
        assert!(text.contains("show_scope = true"));
        let loaded = scene_from_toml(&text).unwrap();
        assert!(loaded.master.show_lufs);
        assert!(loaded.master.show_scope);
        assert_eq!(loaded.master.fader_db(), -3.0);
    }

    #[test]
    fn show_spectrum_round_trips_and_omits_when_false() {
        let mut scene = Scene::empty("desk");
        assert!(!scene.master.show_spectrum);
        let text = scene_to_toml(&scene).unwrap();
        assert!(!text.contains("show_spectrum"));
        scene.master.show_spectrum = true;
        let text = scene_to_toml(&scene).unwrap();
        assert!(text.contains("show_spectrum = true"));
        let loaded = scene_from_toml(&text).unwrap();
        assert!(loaded.master.show_spectrum);
        let bare = "\
version = 1
name = \"old\"

[master]
fader_db = -3.0
";
        let scene = scene_from_toml(bare).unwrap();
        assert!(!scene.master.show_spectrum);
    }

    #[test]
    fn monitor_sink_round_trips_and_an_empty_sink_does_not_link() {
        use crate::graph::{MonitorLink, MonitorSinkLock};

        let mut scene = Scene::empty("desk");
        scene.master.monitor_mix = true;
        let text = scene_to_toml(&scene).unwrap();
        assert!(text.contains("monitor_mix = true"));
        assert!(text.contains("monitor_sink = \"\""));
        let loaded = scene_from_toml(&text).unwrap();
        assert!(loaded.master.monitor_sink.is_empty());
        let mut lock = MonitorSinkLock::new();
        assert_eq!(
            lock.target(&loaded.master.monitor_sink, Some("speakers")),
            MonitorLink::None
        );

        scene.master.monitor_sink = "default".into();
        let text = scene_to_toml(&scene).unwrap();
        assert!(text.contains("monitor_sink = \"default\""));
        let loaded = scene_from_toml(&text).unwrap();
        assert_eq!(loaded.master.monitor_sink, "default");
        assert_eq!(
            lock.target(&loaded.master.monitor_sink, Some("speakers")),
            MonitorLink::Node("speakers".into())
        );

        scene.master.monitor_sink = "desk-sink".into();
        let loaded = scene_from_toml(&scene_to_toml(&scene).unwrap()).unwrap();
        assert_eq!(loaded.master.monitor_sink, "desk-sink");
        assert_eq!(
            lock.target(&loaded.master.monitor_sink, Some("speakers")),
            MonitorLink::Node("desk-sink".into())
        );
    }

    #[test]
    fn config_path_uses_xdg_then_home() {
        let xdg = scene_config_path(
            Some(std::ffi::OsStr::new("xdg-root")),
            Some(std::ffi::OsStr::new("home-root")),
        )
        .unwrap();
        assert_eq!(xdg, PathBuf::from("xdg-root/omamix/scene.toml"));
        let home = scene_config_path(
            Some(std::ffi::OsStr::new("")),
            Some(std::ffi::OsStr::new("home-root")),
        )
        .unwrap();
        assert_eq!(home, PathBuf::from("home-root/.config/omamix/scene.toml"));
        let unset = scene_config_path(None, Some(std::ffi::OsStr::new("home-root"))).unwrap();
        assert_eq!(unset, home);
        assert!(scene_config_path(None, None).is_err());
        assert!(scene_config_path(Some(std::ffi::OsStr::new("")), None).is_err());
    }

    #[test]
    fn save_replaces_the_file_without_leaving_a_temp_file() {
        let dir = crate::test_temp_dir("scene-save_replaces_the_file_without_leaving_a_temp_file");
        let _ = fs::remove_dir_all(&dir);
        let path = dir.join("scene.toml");
        let scene = sample_scene();
        save_scene_file(&path, &scene).unwrap();
        let loaded = load_scene_file(&path).unwrap();
        assert_eq!(loaded, scene);
        let names: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(names, vec![std::ffi::OsString::from("scene.toml")]);
        fs::write(&path, "{{{").unwrap();
        assert!(load_scene_file(&path).is_err());
        let missing = dir.join("absent.toml");
        assert!(load_scene_file(&missing).unwrap_err().is_missing());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_file_without_ducking_loads_disabled_generic_numbers() {
        let scene = scene_from_toml("version = 1\nname = \"old\"\n").unwrap();
        assert!(!scene.ducking.enabled());
        assert_eq!(scene.ducking.threshold_db(), -24.0);
        assert_eq!(scene.ducking.depth_db(), 10.0);
        assert_eq!(scene.ducking.attack_ms(), 10.0);
        assert_eq!(scene.ducking.release_ms(), 200.0);
        assert_eq!(scene.ducking.hold_ms(), 250.0);
        assert!(scene.ducking.sidechain().is_empty());
        let mut scene = sample_scene();
        scene.ducking.set_enabled(true);
        scene.ducking.set_threshold_db(-30.0);
        scene.ducking.set_depth_db(8.0);
        scene.ducking.set_attack_ms(12.0);
        scene.ducking.set_release_ms(180.0);
        scene.ducking.set_hold_ms(90.0);
        scene.ducking.set_sidechain("default");
        scene.strips[2].duck_exclude = true;
        let text = scene_to_toml(&scene).unwrap();
        assert!(text.contains("[ducking]"));
        assert!(text.contains("enabled = true"));
        assert!(text.contains("threshold_db = -30.0"));
        assert!(text.contains("depth_db = 8.0"));
        assert!(text.contains("attack_ms = 12.0"));
        assert!(text.contains("release_ms = 180.0"));
        assert!(text.contains("hold_ms = 90.0"));
        assert!(text.contains("sidechain = \"default\""));
        assert!(text.contains("duck_exclude = true"));
        let loaded = scene_from_toml(&text).unwrap();
        assert_eq!(loaded.ducking, scene.ducking);
        assert!(loaded.strips[2].duck_exclude);
        assert!(!loaded.strips[0].duck_exclude);
        let dir =
            crate::test_temp_dir("scene-a_file_without_ducking_loads_disabled_generic_numbers");
        let _ = fs::remove_dir_all(&dir);
        let path =
            scene_preset_path("Voice", Some(std::ffi::OsStr::new(dir.as_os_str())), None).unwrap();
        save_scene_file(&path, &scene).unwrap();
        let preset = load_scene_file(&path).unwrap();
        assert_eq!(preset.ducking, scene.ducking);
        assert!(preset.strips[2].duck_exclude);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_scene_without_a_chain_loads_the_default_order() {
        let scene = scene_from_toml("version = 1\nname = \"old\"\n").unwrap();
        assert_eq!(scene.master.chain.kind_ids(), vec!["compressor", "limiter"]);
        assert_eq!(scene.master.chain, MasterChain::standard());
        let text = scene_to_toml(&scene).unwrap();
        assert!(text.contains("kind = \"compressor\""));
        assert!(text.contains("kind = \"limiter\""));
        let loaded = scene_from_toml(&text).unwrap();
        assert_eq!(loaded.master.chain, scene.master.chain);
    }

    #[test]
    fn preset_name_with_spaces_round_trips() {
        let dir = crate::test_temp_dir("scene-preset_name_with_spaces_round_trips");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("scenes")).unwrap();
        let name = "Voice + OST";
        let scene = sample_scene();
        let path =
            scene_preset_path(name, Some(std::ffi::OsStr::new(dir.as_os_str())), None).unwrap();
        assert!(path.ends_with("Voice + OST.toml"));
        save_scene_file(&path, &scene).unwrap();
        let loaded = load_scene_file(&path).unwrap();
        assert_eq!(loaded, scene);
        assert!(sanitize_preset_name(name).unwrap().contains(' '));
        assert!(sanitize_preset_name("../escape").is_err());
        assert!(sanitize_preset_name("foo/bar").is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn loading_a_missing_preset_does_not_remove_the_live_scene_file() {
        let dir = crate::test_temp_dir(
            "scene-loading_a_missing_preset_does_not_remove_the_live_scene_file",
        );
        let _ = fs::remove_dir_all(&dir);
        let live = dir.join("scene.toml");
        let scene = sample_scene();
        save_scene_file(&live, &scene).unwrap();
        let before = fs::read_to_string(&live).unwrap();
        let missing = scene_preset_path("no-such-preset", Some(dir.as_os_str()), None).unwrap();
        let err = load_scene_file(&missing).unwrap_err();
        assert!(err.is_missing());
        let after = fs::read_to_string(&live).unwrap();
        assert_eq!(before, after);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn preset_list_uses_filename_stem_when_inner_name_differs() {
        let dir =
            crate::test_temp_dir("scene-preset_list_uses_filename_stem_when_inner_name_differs");
        let _ = fs::remove_dir_all(&dir);
        let scenes = dir.join("omamix").join("scenes");
        fs::create_dir_all(&scenes).unwrap();
        let mut scene = sample_scene();
        scene.name = "inner label".into();
        let path = scenes.join("file-stem.toml");
        save_scene_file(&path, &scene).unwrap();
        let names = list_scene_presets_in(&scenes).unwrap();
        assert_eq!(names, vec!["file-stem".to_string()]);
        let loaded = load_scene_preset_in(&scenes, "file-stem").unwrap();
        assert_eq!(loaded.name, "inner label");
        assert_eq!(loaded.strips, scene.strips);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn default_preset_save_and_load_uses_scenes_dir() {
        let dir = crate::test_temp_dir("scene-default_preset_save_and_load_uses_scenes_dir");
        let _ = fs::remove_dir_all(&dir);
        let scene = sample_scene();
        let path = scene_preset_path("Strudel live", Some(dir.as_os_str()), None).unwrap();
        let mut stored = scene.clone();
        stored.name = "Strudel live".into();
        save_scene_file(&path, &stored).unwrap();
        assert!(path.is_file());
        let loaded = load_scene_file(&path).unwrap();
        assert_eq!(loaded.name, "Strudel live");
        assert_eq!(loaded.strips, scene.strips);
        assert_eq!(loaded.master, scene.master);
        let names = list_scene_presets_in(&dir.join("omamix").join("scenes")).unwrap();
        assert_eq!(names, vec!["Strudel live".to_string()]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_chain_round_trips_and_an_unknown_kind_is_skipped() {
        let mut scene = Scene::empty("desk");
        let mut comp = CompSettings::bypass(48_000);
        comp.set_enabled(true);
        comp.set_threshold_db(-12.0);
        let gain = EffectBlock::gain(-6.0);
        let (chain, warnings) = MasterChain::from_blocks(&[
            gain,
            EffectBlock::compressor(comp),
            EffectBlock::limiter(LimitSettings::master(48_000)),
        ]);
        assert!(warnings.is_empty());
        scene.master.comp = comp;
        scene.master.compressor_enabled = true;
        scene.master.chain = chain;
        scene.master.sync_chain_params();
        let text = scene_to_toml(&scene).unwrap();
        assert!(text.contains("kind = \"gain\""));
        assert!(text.contains("gain_db = -6.0") || text.contains("gain_db = -6"));
        let loaded = scene_from_toml(&text).unwrap();
        assert_eq!(loaded, scene);

        let odd = r#"
version = 1
name = "odd"

[[master.chain]]
kind = "gain"

[master.chain.params]
gain_db = 3.0

[[master.chain]]
kind = "plate"

[[master.chain]]
kind = "limiter"
bypass = true
"#;
        let scene = scene_from_toml(odd).unwrap();
        assert_eq!(scene.master.chain.kind_ids(), vec!["gain", "limiter"]);
        assert!(scene.master.chain.blocks()[1].bypassed());
        assert!(scene.master.limiter_enabled);

        #[derive(Deserialize)]
        struct Wrap {
            chain: Vec<ChainEntryDocument>,
        }
        let wrap: Wrap = toml::from_str("[[chain]]\nkind = \"plate\"\n").unwrap();
        let (chain, warnings) = chain_from_entries(&wrap.chain).unwrap();
        assert!(chain.is_empty());
        assert!(
            warnings
                .iter()
                .any(|line| line.contains("plate") && line.contains("unknown effect"))
        );
    }

    #[test]
    fn a_scene_file_without_setup_done_counts_as_done() {
        let text = "version = 1\nname = \"kept\"\n";
        assert!(setup_marked_done(text));
        let scene = scene_from_toml(text).unwrap();
        assert_eq!(scene.name, "kept");
        assert!(scene.strips.is_empty());
        let written = scene_to_toml(&scene).unwrap();
        assert!(setup_marked_done(&written));
        assert!(written.contains("setup_done = true"));
        assert!(setup_marked_done("not toml"));
        assert!(!setup_marked_done("setup_done = false\n"));
    }

    #[test]
    fn load_scene_preset_in_reads_a_saved_name_and_rejects_a_bad_one() {
        let dir = crate::test_temp_dir("scene-load_scene_preset_in");
        let _ = fs::remove_dir_all(&dir);
        let scene = sample_scene();
        save_scene_preset_at(
            "Late night",
            &scene,
            Some(std::ffi::OsStr::new(dir.as_os_str())),
            None,
        )
        .unwrap();
        let scenes = dir.join("omamix").join("scenes");
        let loaded = load_scene_preset_in(&scenes, "Late night").unwrap();
        assert_eq!(loaded.name, "Late night");
        assert_eq!(loaded.strips, scene.strips);
        let via = load_scene_preset_at(
            "Late night",
            Some(std::ffi::OsStr::new(dir.as_os_str())),
            None,
        )
        .unwrap();
        assert_eq!(via, loaded);
        assert!(matches!(
            load_scene_preset_in(&scenes, "../x").unwrap_err(),
            SceneFileError::InvalidPresetName
        ));
        assert!(matches!(
            load_scene_preset_in(&scenes, "a/b").unwrap_err(),
            SceneFileError::InvalidPresetName
        ));
        assert!(matches!(
            load_scene_preset_in(&scenes, "  ").unwrap_err(),
            SceneFileError::InvalidPresetName
        ));
        assert!(
            load_scene_preset_in(&scenes, "missing")
                .unwrap_err()
                .is_missing()
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn auto_route_rules_round_trip_every_field() {
        let mut scene = Scene::empty("desk");
        scene.auto_route.push(crate::auto_route::AutoRouteRule {
            application_name: "Player".into(),
            binary: "player-bin".into(),
            node_name: "out-a".into(),
            strip_name: "desk".into(),
            route_to_omamix: false,
            enabled: false,
        });
        scene.auto_route.push(crate::auto_route::AutoRouteRule {
            application_name: String::new(),
            binary: "browser-bin".into(),
            node_name: String::new(),
            strip_name: "browser".into(),
            route_to_omamix: true,
            enabled: true,
        });
        let loaded = scene_from_toml(&scene_to_toml(&scene).unwrap()).unwrap();
        assert_eq!(loaded.auto_route, scene.auto_route);
        assert_eq!(
            scene_from_toml(&scene_to_toml(&loaded).unwrap())
                .unwrap()
                .auto_route,
            scene.auto_route
        );
    }

    #[test]
    fn old_scenes_load_with_no_rules_and_save_without_the_key() {
        let fixtures = [
            "version = 1\nname = \"old\"\n",
            "version = 1\nname = \"old\"\n\n[master]\nfader_db = -3.0\n",
            "version = 1\nname = \"old\"\n[[strips]]\nrole = \"app:player:player-bin\"\nname = \"player\"\n",
            "version = 1\nname = \"old\"\n[[strips]]\nrole = \"app:player:player\"\nname = \"player\"\nmonitor_headphones = true\n",
        ];
        for text in fixtures {
            let scene = scene_from_toml(text).unwrap();
            assert!(scene.auto_route.is_empty(), "{text}");
            let saved = scene_to_toml(&scene).unwrap();
            assert!(!saved.contains("auto_route"), "{saved}");
        }
    }

    #[test]
    fn a_partial_rule_defaults_and_an_inert_rule_stays_inert() {
        use crate::auto_route::{self, AutoRouteMemory};
        use crate::route::ListedKind;
        let partial = "\
version = 1
name = \"desk\"

[[auto_route]]
binary = \"player-bin\"
spare = true
";
        let scene = scene_from_toml(partial).unwrap();
        assert_eq!(scene.auto_route.len(), 1);
        let rule = &scene.auto_route[0];
        assert_eq!(rule.binary, "player-bin");
        assert!(rule.application_name.is_empty());
        assert!(rule.node_name.is_empty());
        assert!(rule.strip_name.is_empty());
        assert!(rule.route_to_omamix);
        assert!(rule.enabled);

        let inert = "\
version = 1
name = \"desk\"

[[auto_route]]
application_name = \"   \"
binary = \"  \"
node_name = \" \"
strip_name = \" orphan \"
route_to_omamix = false
enabled = false
";
        let scene = scene_from_toml(inert).unwrap();
        assert_eq!(scene.auto_route.len(), 1);
        assert!(!scene.auto_route[0].is_valid());
        assert_eq!(scene.auto_route[0].strip_name, "orphan");
        assert!(!scene.auto_route[0].route_to_omamix);
        assert!(!scene.auto_route[0].enabled);
        let again = scene_from_toml(&scene_to_toml(&scene).unwrap()).unwrap();
        assert_eq!(again.auto_route, scene.auto_route);
        let mut scene = scene;
        let live = [crate::route::ListedNode {
            kind: ListedKind::App,
            node_name: "out".into(),
            description: String::new(),
            application_name: "player".into(),
            binary: "player-bin".into(),
            form_factor: String::new(),
            device_id: String::new(),
            bus: String::new(),
            bluez_profile: String::new(),
        }];
        assert!(auto_route::apply(&mut scene, &live, &mut AutoRouteMemory::default()).is_empty());
        assert!(scene.strips.is_empty());
    }
}
