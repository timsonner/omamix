use std::path::Path;

use omamix_pw::ControlClient;

#[derive(Debug)]
enum Request {
    Presets,
    Preset,
    Load(String),
}

pub fn handles(first: Option<&str>) -> bool {
    matches!(first, Some("presets" | "preset" | "load-preset"))
}

pub fn run(args: &[&str], socket: &Path) -> Result<String, String> {
    let request = parse(args)?;
    let mut client =
        ControlClient::connect(socket).map_err(|err| format!("{err}. Nothing was changed"))?;
    match request {
        Request::Presets => {
            let names = client.presets().map_err(|err| err.to_string())?;
            let mut text = String::new();
            for name in names {
                text.push_str(&name);
                text.push('\n');
            }
            Ok(text)
        }
        Request::Preset => {
            let scene = client.hello().map_err(|err| err.to_string())?;
            Ok(format!("{}\n", scene.name))
        }
        Request::Load(name) => {
            client
                .load_preset(&name)
                .map_err(|err| map_load_reply(&err.to_string()))?;
            Ok(String::new())
        }
    }
}

pub fn map_load_reply(message: &str) -> String {
    if message == "unknown control request" {
        "the running service does not support presets. Update omamix and restart the service. Nothing was changed"
            .to_string()
    } else {
        message.to_string()
    }
}

fn parse(args: &[&str]) -> Result<Request, String> {
    let usage = "omactl presets|preset|load-preset NAME";
    match args {
        ["presets"] => Ok(Request::Presets),
        ["preset"] => Ok(Request::Preset),
        ["load-preset"] => Err("load-preset needs a preset name".to_string()),
        ["load-preset", name] => {
            let trimmed = name.trim();
            if trimmed.is_empty() {
                Err("load-preset needs a preset name".to_string())
            } else {
                Ok(Request::Load(trimmed.to_string()))
            }
        }
        ["presets", extra, ..] | ["preset", extra, ..] | ["load-preset", _, extra, ..] => {
            Err(format!("unknown argument {extra}. Usage: {usage}"))
        }
        [other, ..] => Err(format!("unknown argument {other}. Usage: {usage}")),
        [] => Err(format!("usage: {usage}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_presets_preset_and_load_preset() {
        assert!(matches!(parse(&["presets"]).unwrap(), Request::Presets));
        assert!(matches!(parse(&["preset"]).unwrap(), Request::Preset));
        match parse(&["load-preset", "Stream"]).unwrap() {
            Request::Load(name) => assert_eq!(name, "Stream"),
            Request::Presets | Request::Preset => panic!("load-preset parsed as a list"),
        }
        match parse(&["load-preset", "Two Words"]).unwrap() {
            Request::Load(name) => assert_eq!(name, "Two Words"),
            Request::Presets | Request::Preset => panic!("spaced name was not one argument"),
        }
        match parse(&["load-preset", "--strip"]).unwrap() {
            Request::Load(name) => assert_eq!(name, "--strip"),
            Request::Presets | Request::Preset => panic!("a dashed name was not passed through"),
        }
        assert_eq!(
            parse(&["load-preset"]).unwrap_err(),
            "load-preset needs a preset name"
        );
        assert_eq!(
            parse(&["load-preset", "   "]).unwrap_err(),
            "load-preset needs a preset name"
        );
        let extra = parse(&["presets", "nope"]).unwrap_err();
        assert!(extra.contains("unknown argument nope"), "{extra}");
        assert!(
            extra.contains("Usage: omactl presets|preset|load-preset NAME"),
            "{extra}"
        );
        let extra = parse(&["load-preset", "Stream", "again"]).unwrap_err();
        assert!(extra.contains("unknown argument again"), "{extra}");
        assert!(handles(Some("presets")));
        assert!(handles(Some("preset")));
        assert!(handles(Some("load-preset")));
        assert!(!handles(Some("status")));
        assert!(!handles(Some("mute")));
        assert!(!handles(Some("toggle-mute")));
        assert!(!handles(Some("auto-route")));
        assert!(!handles(None));
        assert!(!handles(Some("")));
    }

    #[test]
    fn an_unknown_control_request_asks_for_an_update() {
        assert_eq!(
            map_load_reply("unknown control request"),
            "the running service does not support presets. Update omamix and restart the service. Nothing was changed"
        );
        assert_eq!(
            map_load_reply("no preset named Stream. Nothing was changed"),
            "no preset named Stream. Nothing was changed"
        );
    }
}
