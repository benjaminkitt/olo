//! Admit the same arguments from menus, the keymap, Lua and client.perform.
//! A command carries the public name separately from its native handler.

use olo_rex_term::copy_mode::{CharFindKind, CopyCommand};
use serde_json::{Map, Value, json};

use super::{CommandSpec, action_spec, parse_send_key};

#[derive(Debug, Clone, PartialEq)]
pub struct Command {
    pub id: &'static str,
    pub provider: &'static str,
    pub args: Option<Value>,
}

impl Command {
    pub fn copy_command(&self) -> Result<CopyCommand, String> {
        let args = self.args.as_ref().unwrap_or(&Value::Null);
        let direction = || args["direction"].as_str().ok_or_else(|| "Missing search direction.".to_owned());
        use CopyCommand::*;
        Ok(match self.id {
            "pane.copy_mode.enter" => Enter,
            "pane.copy_mode.exit" => Exit,
            "pane.copy_mode.move" => Move {
                to: serde_json::from_value(args["to"].clone()).map_err(|e| e.to_string())?,
                count: args.get("count").map(|n| serde_json::from_value(n.clone())).transpose().map_err(|e| e.to_string())?,
                select: args["select"].as_bool().unwrap_or(false),
            },
            "pane.copy_mode.select" => Select(serde_json::from_value(args["mode"].clone()).map_err(|e| e.to_string())?),
            "pane.copy_mode.swap_ends" => SwapEnds,
            "pane.copy_mode.yank" => Yank,
            "pane.copy_mode.copy_to_line_end" => CopyToLineEnd,
            "pane.copy_mode.search" => Search { forward: direction()? == "forward" },
            "pane.copy_mode.search_again" => SearchAgain { opposite: direction()? == "opposite" },
            "pane.copy_mode.find" => Find(match (direction()? == "forward", args["till"].as_bool().unwrap_or(false)) {
                (true, false) => CharFindKind::Forward,
                (false, false) => CharFindKind::Backward,
                (true, true) => CharFindKind::TillForward,
                (false, true) => CharFindKind::TillBackward,
            }),
            "pane.copy_mode.find_again" => FindAgain { opposite: direction()? == "opposite" },
            "pane.copy_mode.count" => Count(serde_json::from_value(args["digit"].clone()).map_err(|e| e.to_string())?),
            _ => return Err(format!("{} is not a copy mode command.", self.id)),
        })
    }
}

/// A local command's arguments always form an object. In particular an
/// explicitly supplied null, a string "false" or an unknown field can't
/// silently turn a request into the default operation.
pub(super) fn validate(spec: &CommandSpec, args: &Map<String, Value>) -> Result<(), String> {
    let id = spec.id;
    let Some(schema) = &spec.args_schema else {
        return if args.is_empty() { Ok(()) } else { Err(format!("{id} takes no arguments.")) };
    };
    if let Some(keys) = schema["required"].as_array() {
        for key in keys.iter().filter_map(Value::as_str) {
            if !args.contains_key(key) {
                return Err(format!("{id} requires {key}."));
            }
        }
    }
    if schema["minProperties"].as_u64().is_some_and(|min| (args.len() as u64) < min) {
        return Err(format!("{id} needs at least one argument."));
    }
    for (name, value) in args {
        let Some(field) = schema["properties"].get(name) else {
            return Err(format!("{id} has no argument named {name}."));
        };
        let valid = match field["type"].as_str() {
            Some("boolean") => value.is_boolean(),
            Some("integer") => value.as_i64().is_some_and(|n| field["minimum"].as_i64().is_none_or(|min| n >= min) && field["maximum"].as_i64().is_none_or(|max| n <= max)),
            Some("number") => value.as_f64().is_some_and(|n| n.is_finite() && field["exclusiveMinimum"].as_f64().is_none_or(|min| n > min)),
            Some("string") => value.as_str().is_some_and(|s| name == "value" || !s.trim().is_empty()),
            _ => false,
        };
        if !valid || field["enum"].as_array().is_some_and(|choices| !choices.contains(value)) {
            return Err(format!("Invalid {name} for {id}."));
        }
    }
    match id {
        "client.tab.goto" if !matches!(args["index"].as_i64(), Some(-1 | 1..)) => return Err("A tab index starts at 1. Use -1 for the last tab.".into()),
        "pane.copy_mode.count" if !matches!(args["digit"].as_u64(), Some(0..=9)) => return Err("Expected a digit from 0 to 9.".into()),
        "pane.copy_mode.move" if args.get("count").is_some_and(|n| !n.as_u64().is_some_and(|v| (1..=u64::from(u32::MAX)).contains(&v))) => {
            return Err("The movement count must be a positive integer in range.".into());
        }
        "client.theme.import" if !args["path"].as_str().is_some_and(|path| std::path::Path::new(path).is_absolute()) => {
            return Err("Choose the theme file by its absolute path.".into());
        }
        "pane.send_key" => {
            parse_send_key(args["key"].as_str().ok_or("Missing key.")?)?;
        }
        _ => {}
    }
    Ok(())
}

pub fn decode_action(id: &str, args: Option<Value>) -> Result<Command, String> {
    let spec = action_spec(id).ok_or_else(|| format!("Unknown Rex command {id}."))?;
    if !spec.supported {
        return Err(format!("{id} is unavailable in this client."));
    }
    if matches!(spec.result, super::catalog::ResultKind::Setting) {
        let args = args.unwrap_or_else(|| json!({}));
        check_setting(spec.id, &args)?;
        return Ok(Command { id: spec.id, provider: spec.provider, args: Some(args) });
    }
    let mut args = match args {
        Some(Value::Object(map)) => map,
        None => Map::new(),
        _ => return Err(format!("{id} expects an object of arguments.")),
    };
    if spec.id == "client.mode.enter"
        && let Some(mode) = args.remove("mode")
    {
        if args.get("name").is_some_and(|name| *name != mode) {
            return Err("The name and mode refer to different key modes.".into());
        }
        args.insert("name".into(), mode);
    }
    if let Some(index) = id.strip_prefix("window.select_") {
        if !args.is_empty() {
            return Err(format!("{id} takes no arguments."));
        }
        args.insert("index".into(), json!(index.parse::<u32>().map_err(|_| "Invalid tab index.")?));
    }
    validate(spec, &args)?;
    if matches!(spec.provider, "pane.split" | "pane.focus" | "pane.move" | "client.tab.move") && spec.id != spec.provider {
        let (_, direction) = spec.id.rsplit_once('.').ok_or("Missing direction.")?;
        args.insert("direction".into(), Value::String(direction.to_owned()));
    }
    let args = (!args.is_empty()).then_some(Value::Object(args));
    Ok(Command { id: spec.id, provider: spec.provider, args })
}

// Use the setting's actual argument rules, including its step range.
// Only the provider applies the operation to the live value.
pub(super) fn check_setting(id: &str, args: &Value) -> Result<(), String> {
    let setting = crate::settings::otalk::SETTINGS.iter().find(|s| s.id == id).ok_or("Unknown Rex setting.")?;
    setting.proposed(&setting.default_value(), args)?;
    Ok(())
}
