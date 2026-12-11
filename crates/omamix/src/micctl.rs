use std::path::Path;

use omamix_core::graph::{MicResolveError, Strip, resolve_mic_strip, strip_role_label};
use omamix_core::params::StripParamUpdate;
use omamix_pw::{ControlClient, EngineCommand, Levels};

enum Verb {
    Status,
    Mute,
    Unmute,
    Toggle,
}

struct Request {
    verb: Verb,
    strip: Option<String>,
}

pub fn run(args: &[&str], socket: &Path) -> Result<String, String> {
    let request = parse(args)?;
    let mut client =
        ControlClient::connect(socket).map_err(|err| format!("{err}. No Mix Mic was published"))?;
    let scene = client.hello().map_err(|err| err.to_string())?;
    let index = resolve_mic_strip(&scene.strips, request.strip.as_deref()).map_err(|err| {
        match err {
            MicResolveError::None => {
                "no mic strip is in the scene. Nothing was changed".to_string()
            }
            MicResolveError::Ambiguous => {
                "more than one mic strip. Pass --strip with the strip id or the strip name. Nothing was changed"
                    .to_string()
            }
            MicResolveError::Missing => format!(
                "no strip matches {}. Nothing was changed",
                request.strip.as_deref().unwrap_or("")
            ),
        }
    })?;
    let strip = &scene.strips[index];
    let mute = match request.verb {
        Verb::Mute => true,
        Verb::Unmute => false,
        Verb::Toggle => !strip.mute,
        Verb::Status => {
            let levels = client.levels().map_err(|err| err.to_string())?;
            return Ok(format_status(strip, &levels));
        }
    };
    if strip.mute == mute {
        return Ok(String::new());
    }
    let levels = client.levels().map_err(|err| err.to_string())?;
    match slot_for(index, strip.id.0, &levels) {
        Some(slot) => {
            client
                .submit(EngineCommand::SetStripParam {
                    slot,
                    update: StripParamUpdate::Mute(mute),
                })
                .map_err(|err| err.to_string())?;
        }
        None => {
            let mut next = scene;
            next.strips[index].mute = mute;
            client
                .submit(EngineCommand::ReplaceScene(Box::new(next)))
                .map_err(|err| err.to_string())?;
        }
    }
    Ok(String::new())
}

fn format_status(strip: &Strip, levels: &Levels) -> String {
    let muted = if strip.mute { "true" } else { "false" };
    let mut text = format!(
        "muted {muted}\nid {}\nrole {}\nname {}\nnull_cycles {}\nshort_cycles {}\nnonfinite {}\nquantum_changes {}\nquantum {}\n",
        strip.id.0,
        strip_role_label(&strip.source),
        strip.name,
        levels.null_cycles,
        levels.short_cycles,
        levels.nonfinite,
        levels.quantum_changes,
        levels.quantum
    );
    for app in &levels.double_capture {
        text.push_str(&format!("double_capture: {app}\n"));
    }
    text
}

fn slot_for(index: usize, id: u64, levels: &Levels) -> Option<u16> {
    if let Some((_, slot)) = levels
        .strip_slots
        .iter()
        .find(|(strip_id, _)| *strip_id == id)
    {
        return Some(*slot);
    }
    let index = u16::try_from(index).ok()?;
    if levels.strip_slots.iter().any(|(_, slot)| *slot == index) {
        return None;
    }
    Some(index)
}

fn parse(args: &[&str]) -> Result<Request, String> {
    let mut verb = None;
    let mut strip = None;
    let mut index = 0;
    while index < args.len() {
        match args[index] {
            "status" => verb = Some(take_verb(verb, Verb::Status)?),
            "mute" => verb = Some(take_verb(verb, Verb::Mute)?),
            "unmute" => verb = Some(take_verb(verb, Verb::Unmute)?),
            "toggle-mute" => verb = Some(take_verb(verb, Verb::Toggle)?),
            "--strip" => {
                index += 1;
                let value = args.get(index).copied().unwrap_or("");
                if value.is_empty() || value.starts_with('-') {
                    return Err("--strip needs a strip id or a strip name".to_string());
                }
                strip = Some(value.to_string());
            }
            other => {
                return Err(format!(
                    "unknown argument {other}. Usage: omactl status|mute|unmute|toggle-mute|presets|preset|load-preset NAME [--strip ID|NAME]"
                ));
            }
        }
        index += 1;
    }
    let Some(verb) = verb else {
        return Err(
            "usage: omactl status|mute|unmute|toggle-mute|presets|preset|load-preset NAME [--strip ID|NAME]"
                .to_string(),
        );
    };
    Ok(Request { verb, strip })
}

fn take_verb(current: Option<Verb>, next: Verb) -> Result<Verb, String> {
    if current.is_some() {
        Err("one verb only".to_string())
    } else {
        Ok(next)
    }
}
