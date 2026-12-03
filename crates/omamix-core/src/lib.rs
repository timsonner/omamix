//! Mixer model that does not link PipeWire.
//!
//! Levels, routing keys, and the DSP chain live here so `cargo test` can run
//! with no PipeWire daemon and no libpipewire.

pub mod comp;
pub mod db;
pub mod dsp;
pub mod duck;
pub mod effect;
pub mod eq;
pub mod fader;
pub mod graph;
pub mod limit;
pub mod link;
pub mod live_cap;
pub mod loudness;
pub mod metadata;
pub mod meter;
pub mod nr;
pub mod params;
pub mod route;
pub mod scene_file;
pub mod scope;

#[cfg(test)]
mod scene_check;
#[cfg(test)]
mod test_alloc;

/// Print one measured line with the Cargo profile and where it ran.
///
/// `debug_assertions` is on for the test profile and off for `--release`.
/// The machine token is `OMAMIX_MACHINE`, or `unlabelled` when that variable
/// is unset or empty. Timing lines stay report-only.
#[cfg(test)]
pub(crate) fn measured(message: &str) {
    let profile = if cfg!(debug_assertions) {
        "debug"
    } else {
        "release"
    };
    let machine = std::env::var("OMAMIX_MACHINE").unwrap_or_default();
    let machine = if machine.is_empty() {
        "unlabelled"
    } else {
        machine.as_str()
    };
    eprintln!("{message} profile {profile} machine {machine}");
}

pub fn test_temp_dir(label: &str) -> std::path::PathBuf {
    std::env::temp_dir().join(format!("omamix-{label}-{}", std::process::id()))
}

pub fn ensure_dir(path: &std::path::Path) -> std::io::Result<()> {
    let mut current = std::path::PathBuf::new();
    for component in path.components() {
        current.push(component);
        if current.as_os_str().is_empty() {
            continue;
        }
        if current.is_dir() {
            grant_owner_traverse(&current)?;
            continue;
        }
        if current.exists() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                "not a directory",
            ));
        }
        match std::fs::create_dir(&current) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(err),
        }
        grant_owner_traverse(&current)?;
    }
    Ok(())
}

fn grant_owner_traverse(path: &std::path::Path) -> std::io::Result<()> {
    let meta = std::fs::metadata(path)?;
    let mode = std::os::unix::fs::PermissionsExt::mode(&meta.permissions());
    if mode & 0o100 != 0 {
        return Ok(());
    }
    let mut perms = meta.permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut perms, (mode & 0o777) | 0o700);
    std::fs::set_permissions(path, perms)
}

pub use comp::static_reduction_db;
pub use db::{cubic_to_db, db_to_cubic, db_to_linear, linear_to_db};
pub use eq::response_db;
pub use graph::{MasterBus, Scene, Strip, StripId, capture_sidechain_role};
pub use route::{PlaybackStream, RouteKey, SourceKind};
pub use scene_file::{
    SceneFileError, default_scene_path, default_scene_preset_path, list_scene_presets,
    load_scene_file, load_scene_preset, load_scene_preset_at, omamix_config_dir,
    sanitize_preset_name, save_scene_file, save_scene_preset, save_scene_preset_at,
    scene_config_path, scene_from_toml, scene_preset_path, scene_to_toml, scenes_config_dir,
};
