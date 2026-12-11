use std::process::ExitCode;

mod micctl;
mod presetctl;
mod routectl;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let socket = match omamix_pw::default_socket_path() {
        Ok(path) => path,
        Err(err) => {
            eprintln!("omactl: {err}. No Mix Mic was published");
            return ExitCode::FAILURE;
        }
    };
    let borrowed: Vec<&str> = args.iter().map(String::as_str).collect();
    let result = if presetctl::handles(borrowed.first().copied()) {
        presetctl::run(&borrowed, &socket)
    } else if borrowed.first().copied() == Some("auto-route") {
        routectl::run(&borrowed[1..], &socket)
    } else {
        micctl::run(&borrowed, &socket)
    };
    match result {
        Ok(text) => {
            if !text.is_empty() {
                print!("{text}");
            }
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("omactl: {err}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{micctl, presetctl};
    use omamix_core::graph::Scene;
    use omamix_core::route::SourceKind;
    use omamix_pw::{ControlClient, ControlServer, ControlState};
    use std::sync::Arc;

    struct Socket {
        path: std::path::PathBuf,
        state: Arc<ControlState>,
        server: ControlServer,
        queue: omamix_pw::rt::CommandQueue,
    }

    impl Socket {
        fn open(label: &str, scene: Scene) -> Self {
            let dir = omamix_core::test_temp_dir(label);
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let path = dir.join("omamix.sock");
            let queue = omamix_pw::rt::CommandQueue::new();
            let state = ControlState::new(scene, queue.sender());
            let server = ControlServer::bind(&path, Arc::clone(&state)).unwrap();
            Self {
                path,
                state,
                server,
                queue,
            }
        }
    }

    fn close(socket: Socket) {
        let dir = socket.path.parent().map(std::path::Path::to_path_buf);
        drop(socket.queue);
        drop(socket.server);
        drop(socket.state);
        if let Some(dir) = dir {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    fn voice_scene() -> Scene {
        let mut scene = Scene::empty("service");
        scene.strips.push(omamix_core::Strip::new(
            4,
            "voice",
            SourceKind::DefaultSource,
        ));
        scene
    }

    fn two_captures() -> Scene {
        let mut scene = Scene::empty("service");
        scene.strips.push(omamix_core::Strip::new(
            1,
            "left",
            SourceKind::CaptureDevice {
                node_name: "node-a".into(),
            },
        ));
        scene.strips.push(omamix_core::Strip::new(
            2,
            "right",
            SourceKind::CaptureDevice {
                node_name: "node-b".into(),
            },
        ));
        scene
    }

    #[test]
    fn toggle_mute_then_unmute_restores_the_default_source() {
        let socket = Socket::open("omactl-toggle", voice_scene());
        micctl::run(&["toggle-mute"], &socket.path).unwrap();
        assert!(socket.state.scene().strips[0].mute);
        let mut client = ControlClient::connect(&socket.path).unwrap();
        assert!(client.hello().unwrap().strips[0].mute);
        micctl::run(&["unmute"], &socket.path).unwrap();
        assert!(!socket.state.scene().strips[0].mute);
        assert!(!client.hello().unwrap().strips[0].mute);
        drop(client);
        close(socket);
    }

    #[test]
    fn two_capture_strips_without_a_selector_change_nothing() {
        let socket = Socket::open("omactl-ambiguous", two_captures());
        let err = micctl::run(&["toggle-mute"], &socket.path).unwrap_err();
        assert!(err.contains("more than one mic strip"), "{err}");
        assert!(err.contains("Nothing was changed"), "{err}");
        let scene = socket.state.scene();
        assert!(!scene.strips[0].mute);
        assert!(!scene.strips[1].mute);
        micctl::run(&["mute", "--strip", "left"], &socket.path).unwrap();
        let scene = socket.state.scene();
        assert!(scene.strips[0].mute);
        assert!(!scene.strips[1].mute);
        close(socket);
    }

    #[test]
    fn status_prints_the_role_and_not_the_node_name() {
        let mut scene = Scene::empty("service");
        scene.strips.push(omamix_core::Strip::new(
            8,
            "voice",
            SourceKind::CaptureDevice {
                node_name: "node-a".into(),
            },
        ));
        let socket = Socket::open("omactl-status", scene);
        let text = micctl::run(&["status"], &socket.path).unwrap();
        assert!(text.contains("muted false"), "{text}");
        assert!(text.contains("id 8"), "{text}");
        assert!(text.contains("role CaptureDevice"), "{text}");
        assert!(text.contains("name voice"), "{text}");
        assert!(!text.contains("node-a"), "{text}");
        assert!(text.contains("null_cycles 0"), "{text}");
        close(socket);
    }

    #[test]
    fn status_prints_delivery_counters_and_double_capture() {
        let mut scene = Scene::empty("service");
        scene.strips.push(omamix_core::Strip::new(
            8,
            "voice",
            SourceKind::CaptureDevice {
                node_name: "node-a".into(),
            },
        ));
        let socket = Socket::open("omactl-counters", scene);
        let mut levels = omamix_pw::Levels::silent();
        levels.null_cycles = 2;
        levels.short_cycles = 1;
        levels.quantum_changes = 4;
        levels.quantum = 512;
        levels.double_capture = vec!["Recorder".to_string()];
        socket.state.publish(socket.state.scene(), levels);
        let text = micctl::run(&["status"], &socket.path).unwrap();
        assert!(text.contains("null_cycles 2"), "{text}");
        assert!(text.contains("short_cycles 1"), "{text}");
        assert!(text.contains("quantum_changes 4"), "{text}");
        assert!(text.contains("quantum 512"), "{text}");
        assert!(text.contains("double_capture: Recorder"), "{text}");
        assert!(!text.contains("node-a"), "{text}");
        close(socket);
    }

    #[test]
    fn a_missing_socket_fails_and_does_not_publish() {
        let dir = omamix_core::test_temp_dir("omactl-missing");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("omamix.sock");
        let err = micctl::run(&["toggle-mute"], &path).unwrap_err();
        assert!(err.contains("no engine is listening"), "{err}");
        assert!(err.contains("No Mix Mic was published"), "{err}");
        assert!(!path.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn preset_file(dir: &std::path::Path, name: &str, scene: Scene) {
        let mut stored = scene;
        stored.name = name.to_string();
        omamix_core::save_scene_file(&dir.join(format!("{name}.toml")), &stored).unwrap();
    }

    #[test]
    fn load_preset_then_preset_and_presets_follow_the_service() {
        let socket = Socket::open("omactl-preset-load", voice_scene());
        let dir = omamix_core::test_temp_dir("omactl-preset-files");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        preset_file(&dir, "Late night", voice_scene());
        let mut stream = Scene::empty("Stream");
        stream.strips.push(omamix_core::Strip::new(
            4,
            "voice",
            SourceKind::DefaultSource,
        ));
        preset_file(&dir, "Stream", stream);
        socket
            .state
            .set_preset_source(Some(omamix_pw::PresetSource {
                dir: dir.clone(),
                auto_attach_default: false,
            }));
        assert_eq!(
            presetctl::run(&["load-preset", "Stream"], &socket.path).unwrap(),
            ""
        );
        assert_eq!(socket.state.scene().name, "Stream");
        let mut client = ControlClient::connect(&socket.path).unwrap();
        assert_eq!(client.hello().unwrap().name, "Stream");
        drop(client);
        assert_eq!(
            presetctl::run(&["preset"], &socket.path).unwrap(),
            "Stream\n"
        );
        let listed = presetctl::run(&["presets"], &socket.path).unwrap();
        assert_eq!(listed, "Late night\nStream\n");
        let err = presetctl::run(&["load-preset", "nope"], &socket.path).unwrap_err();
        assert!(err.contains("no preset named nope"), "{err}");
        assert!(err.contains("Nothing was changed"), "{err}");
        assert_eq!(socket.state.scene().name, "Stream");
        presetctl::run(&["load-preset", "Stream"], &socket.path).unwrap();
        micctl::run(&["toggle-mute"], &socket.path).unwrap();
        assert!(socket.state.scene().strips[0].mute);
        assert_eq!(socket.state.scene().name, "Stream");
        close(socket);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn preset_commands_fail_when_no_engine_is_listening() {
        let dir = omamix_core::test_temp_dir("omactl-preset-missing");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("omamix.sock");
        let load = presetctl::run(&["load-preset", "Stream"], &path).unwrap_err();
        assert!(load.contains("no engine is listening"), "{load}");
        assert!(load.contains("Nothing was changed"), "{load}");
        assert!(!load.contains("Mix Mic"), "{load}");
        assert!(!path.exists());
        let list = presetctl::run(&["presets"], &path).unwrap_err();
        assert!(list.contains("no engine is listening"), "{list}");
        assert!(list.contains("Nothing was changed"), "{list}");
        assert!(!list.contains("Mix Mic"), "{list}");
        assert!(!path.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
