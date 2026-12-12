use omamix_core::duck::DUCK_THRESHOLD_DEFAULT_DB;
use omamix_core::effect::MasterChain;
use omamix_core::graph::StripId;
use omamix_core::route::SourceKind;
use omamix_core::scene_file::{scene_from_toml, scene_to_toml};

const V1: &str = include_str!("fixtures/scene-v1-92f4a09.toml");

#[test]
fn golden_v1_scene_loads_with_safe_defaults() {
    let scene = scene_from_toml(V1).unwrap();
    assert_eq!(scene.strips.len(), 4);
    assert_eq!(scene.strips[0].id, StripId(4));
    assert_eq!(scene.strips[1].id, StripId(5));
    assert_eq!(scene.strips[2].id, StripId(6));
    assert_eq!(scene.strips[3].id, StripId(7));
    assert!(scene.master.monitor_mix);
    assert_eq!(scene.master.chain.kind_ids(), ["compressor", "limiter"]);
    assert_eq!(
        scene.master.chain,
        MasterChain::from_settings(scene.master.comp, scene.master.limit)
    );
    let strip = &scene.strips[0];
    assert_eq!(strip.input_gain_db, 2.0);
    assert_eq!(strip.pan, -0.5);
    assert!(!strip.enabled);
    assert!(strip.mute);
    assert!(strip.solo);
    assert!(!strip.nr_enabled);
    assert_eq!(strip.nr_mix, 1.0);
    assert!(!strip.route_to_omamix);
    assert!(!strip.mix_minus_exclude);
    assert!(!strip.listen_exclude);
    assert!(!strip.eq_enabled);
    assert!(strip.eq.hpf_enabled());
    assert_eq!(strip.eq.hpf_hz(), 80.0);
    assert_eq!(strip.eq.band_db()[1], -6.0);
    assert_eq!(strip.comp.threshold_db(), -12.0);
    assert_eq!(strip.comp.ratio(), 4.0);
    assert!(!scene.ducking.enabled());
    assert_eq!(scene.ducking.threshold_db(), DUCK_THRESHOLD_DEFAULT_DB);
    assert!(!scene.master.show_lufs);
    assert!(!scene.master.show_scope);
    assert_eq!(scene.master.listen_trim_db(), 0.0);
    assert!(!scene.master.publish_mix_minus);
    assert_eq!(scene.master.fader_db(), -6.0);
    assert_eq!(scene.master.limiter_ceiling_dbtp, -2.0);
    assert_eq!(scene.master.comp.threshold_db(), -24.0);
    assert!(scene.master.eq.hpf_enabled());
    assert_eq!(scene.master.eq.hpf_hz(), 100.0);
    assert_eq!(scene.master.eq.band_db()[4], 3.0);
    assert!(matches!(
        scene.strips[0].source,
        SourceKind::CaptureDevice { ref node_name } if node_name == "node-a"
    ));
    assert!(matches!(scene.strips[1].source, SourceKind::DefaultSource));
    assert!(matches!(
        &scene.strips[2].source,
        SourceKind::Application(key)
            if key.application_name == "player" && key.binary == "player-bin"
    ));
    assert!(matches!(
        scene.strips[3].source,
        SourceKind::OtherDesktopAudio
    ));
}

#[test]
fn golden_v1_scene_resave_is_stable() {
    assert!(V1.contains("monitor_headphones"));
    assert!(!V1.contains("setup_done"));
    let scene = scene_from_toml(V1).unwrap();
    let saved = scene_to_toml(&scene).unwrap();
    assert!(saved.contains("setup_done = true"));
    assert!(!saved.contains("monitor_headphones"));
    let loaded = scene_from_toml(&saved).unwrap();
    assert_eq!(loaded, scene);
    let saved_again = scene_to_toml(&loaded).unwrap();
    assert_eq!(saved_again, saved);
}
