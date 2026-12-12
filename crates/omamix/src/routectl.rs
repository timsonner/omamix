use std::path::Path;

use omamix_pw::ControlClient;

pub fn run(args: &[&str], socket: &Path) -> Result<String, String> {
    match args {
        ["list"] => list(socket),
        _ => Err("usage: omactl auto-route list".to_string()),
    }
}

fn list(socket: &Path) -> Result<String, String> {
    let mut client =
        ControlClient::connect(socket).map_err(|err| format!("{err}. No Mix Mic was published"))?;
    let scene = client.hello().map_err(|err| err.to_string())?;
    if scene.auto_route.is_empty() {
        return Ok("no auto-route rules\n".to_string());
    }
    let mut text = String::new();
    for (index, rule) in scene.auto_route.iter().enumerate() {
        let state = if rule.enabled { "enabled" } else { "disabled" };
        let route = if rule.route_to_omamix {
            "true"
        } else {
            "false"
        };
        let n = index + 1;
        text.push_str(&format!(
            "{n}\t{state}\tapplication_name={}\tbinary={}\tnode_name={}\tstrip_name={}\troute {route}\n",
            rule.application_name, rule.binary, rule.node_name, rule.strip_name
        ));
    }
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::run;
    use omamix_core::auto_route::AutoRouteRule;
    use omamix_core::graph::Scene;
    use omamix_pw::{ControlServer, ControlState};
    use std::sync::Arc;

    struct Socket {
        path: std::path::PathBuf,
        state: Arc<ControlState>,
        server: ControlServer,
    }

    impl Socket {
        fn open(label: &str, scene: Scene) -> Self {
            let dir = omamix_core::test_temp_dir(label);
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let path = dir.join("omamix.sock");
            let state = ControlState::new(scene, omamix_pw::rt::CommandQueue::new().sender());
            let server = ControlServer::bind(&path, Arc::clone(&state)).unwrap();
            Self {
                path,
                state,
                server,
            }
        }
    }

    fn close(socket: Socket) {
        let dir = socket.path.parent().map(std::path::Path::to_path_buf);
        let _held = socket.server;
        drop(_held);
        drop(socket.state);
        if let Some(dir) = dir {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn list_prints_rules_in_order_and_an_empty_scene() {
        let mut scene = Scene::empty("service");
        let mut named = AutoRouteRule::for_app("Player", "player-bin");
        named.strip_name = "desk".into();
        named.route_to_omamix = false;
        scene.auto_route.push(named);
        let mut broad = AutoRouteRule::for_app("", "");
        broad.application_name.clear();
        broad.binary = "browser-bin".into();
        broad.node_name = "out-a".into();
        broad.enabled = false;
        scene.auto_route.push(broad);
        let socket = Socket::open("routectl-list", scene);
        let text = run(&["list"], &socket.path).unwrap();
        assert_eq!(
            text,
            "\
1\tenabled\tapplication_name=Player\tbinary=player-bin\tnode_name=\tstrip_name=desk\troute false
2\tdisabled\tapplication_name=\tbinary=browser-bin\tnode_name=out-a\tstrip_name=\troute true
"
        );
        assert!(socket.state.scene().strips.is_empty());
        assert_eq!(socket.state.scene().auto_route.len(), 2);
        close(socket);

        let socket = Socket::open("routectl-empty", Scene::empty("service"));
        let text = run(&["list"], &socket.path).unwrap();
        assert_eq!(text, "no auto-route rules\n");
        close(socket);
    }

    #[test]
    fn a_missing_socket_errors_and_an_unknown_verb_prints_usage() {
        let dir = omamix_core::test_temp_dir("routectl-missing");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("omamix.sock");
        let err = run(&["list"], &path).unwrap_err();
        assert!(err.contains("no engine is listening"), "{err}");
        assert!(!path.exists());
        let err = run(&["add"], &path).unwrap_err();
        assert!(err.contains("omactl auto-route list"), "{err}");
        assert!(!path.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
