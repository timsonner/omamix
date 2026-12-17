//! Mixer model that does not link PipeWire.
//!
//! Levels, routing keys, and the DSP chain live here so `cargo test` can run
//! with no PipeWire daemon and no libpipewire.

pub mod app_offer;
pub mod auto_route;
pub mod capture_warn;
pub mod comp;
pub mod db;
pub mod desktop_route;
pub mod device_role;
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
pub mod loudness_preset;
pub mod metadata;
pub mod meter;
pub mod nr;
pub mod params;
pub mod record;
pub mod route;
pub mod scene_file;
pub mod scope;
pub mod setup;
pub mod spectrum;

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
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                if !current.is_dir() {
                    return Err(err);
                }
            }
            Err(err) => return Err(err),
        }
        grant_owner_traverse(&current)?;
    }
    Ok(())
}

fn grant_owner_traverse(path: &std::path::Path) -> std::io::Result<()> {
    let meta = std::fs::symlink_metadata(path)?;
    if !meta.is_dir() {
        return Ok(());
    }
    let mode = std::os::unix::fs::PermissionsExt::mode(&meta.permissions());
    if mode & 0o100 != 0 {
        return Ok(());
    }
    let mut perms = meta.permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut perms, (mode & 0o7777) | 0o100);
    match std::fs::set_permissions(path, perms) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied => Ok(()),
        Err(err) => Err(err),
    }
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
    setup_marked_done,
};

#[cfg(test)]
mod ensure_dir_tests {
    use super::{ensure_dir, grant_owner_traverse, test_temp_dir};
    use std::os::unix::fs::PermissionsExt;

    fn mode_bits(path: &std::path::Path) -> u32 {
        std::fs::symlink_metadata(path)
            .unwrap()
            .permissions()
            .mode()
            & 0o7777
    }

    fn set_mode(path: &std::path::Path, mode: u32) {
        let mut perms = std::fs::symlink_metadata(path).unwrap().permissions();
        perms.set_mode(mode);
        std::fs::set_permissions(path, perms).unwrap();
    }

    #[test]
    fn ensure_dir_keeps_setgid_and_adds_only_owner_execute() {
        let dir = test_temp_dir("ensure-dir-setgid");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir(&dir).unwrap();
        set_mode(&dir, 0o3070);
        ensure_dir(&dir).unwrap();
        let mode = mode_bits(&dir);
        assert!(mode == 0o3170, "mode {mode:05o}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ensure_dir_keeps_the_sticky_bit_and_adds_only_owner_execute() {
        let dir = test_temp_dir("ensure-dir-sticky");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir(&dir).unwrap();
        set_mode(&dir, 0o1000);
        ensure_dir(&dir).unwrap();
        let mode = mode_bits(&dir);
        assert!(mode == 0o1100, "mode {mode:05o}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ensure_dir_rejects_a_file_and_keeps_its_mode() {
        let dir = test_temp_dir("ensure-dir-file");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("note");
        std::fs::write(&path, b"x").unwrap();
        set_mode(&path, 0o644);
        let err = ensure_dir(&path).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
        grant_owner_traverse(&path).unwrap();
        let mode = mode_bits(&path);
        assert!(mode == 0o644, "mode {mode:05o}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ensure_dir_walk_keeps_setuid_and_setgid_on_an_existing_ancestor() {
        let root = test_temp_dir("ensure-dir-walk-setuid-setgid");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir(&root).unwrap();
        set_mode(&root, 0o6250);
        let nested = root.join("a").join("b");
        ensure_dir(&nested).unwrap();
        let root_mode = mode_bits(&root);
        assert!(root_mode == 0o6350, "mode {root_mode:05o}");
        let a = root.join("a");
        let b = root.join("a").join("b");
        assert!(a.is_dir());
        assert!(b.is_dir());
        let a_mode = mode_bits(&a);
        let b_mode = mode_bits(&b);
        assert!(a_mode & 0o100 != 0, "mode {a_mode:05o}");
        assert!(b_mode & 0o100 != 0, "mode {b_mode:05o}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn grant_owner_traverse_leaves_a_symlinked_directory_alone() {
        let base = test_temp_dir("grant-traverse-symlink");
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir(&base).unwrap();
        let target = base.join("target");
        std::fs::create_dir(&target).unwrap();
        set_mode(&target, 0o2600);
        let link = base.join("link");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        grant_owner_traverse(&link).unwrap();
        let mode = mode_bits(&target);
        assert!(mode == 0o2600, "mode {mode:05o}");
        let _ = std::fs::remove_dir_all(&base);
    }
}
