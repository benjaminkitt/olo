//! A setting accepts the same arguments from a shortcut, an agent or the settings window.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use super::{SETTINGS, Setting};

pub(crate) const SOUNDS: &[&str] = &["attention", "warning", "error", "success", "ready", "loading", "tap"];

#[derive(Clone, Copy, Debug)]
pub enum Kind {
    Switch(bool),
    Choice(&'static str, &'static [&'static str]),
    /// Default, minimum, maximum and the amount added by one step.
    Number(f64, f64, f64, f64),
    Text(&'static str),
    Status(&'static str),
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Channels {
    pub tabs: bool,
    pub dock_badge: bool,
    pub notifications: bool,
    pub sound: bool,
    pub sound_name: String,
}

/// The wire schema stays stable when a choice is unavailable on this desktop.
pub fn spec(id: &str) -> Option<Value> {
    let kind = SETTINGS.iter().find(|s| s.id == id)?.kind;
    let properties = match kind {
        Kind::Switch(_) => json!({"value":{"type":"boolean"}}),
        Kind::Choice(_, options) => json!({"value":{"type":"string","enum":options}}),
        Kind::Text(_) => json!({"value":{"type":"string"}}),
        Kind::Number(..) => json!({"value":{"type":"number"},"increase":{"type":"integer"},"decrease":{"type":"integer"},"reset":{"type":"boolean"}}),
        Kind::Status(_) => json!({
            "value":{"type":"boolean"}, "tabs":{"type":"boolean"}, "dock_badge":{"type":"boolean"},
            "notifications":{"type":"boolean"}, "sound":{"type":"boolean"}, "sound_name":{"type":"string","enum":SOUNDS}
        }),
    };
    let required: &[&str] = if matches!(kind, Kind::Text(_)) { &["value"] } else { &[] };
    let mut schema = json!({"type":"object","properties":properties,"required":required,"additionalProperties":false});
    if matches!(kind, Kind::Number(..)) {
        schema["minProperties"] = json!(1);
    }
    if id == super::UNDO_LIMIT {
        schema["properties"]["value"] = json!({"type":"integer", "minimum":0, "maximum":600});
    }
    Some(schema)
}

fn boolean(args: &Map<String, Value>, key: &str) -> Result<Option<bool>, String> {
    args.get(key).map(|v| v.as_bool().ok_or_else(|| format!("{key} must be true or false."))).transpose()
}

fn steps(args: &Map<String, Value>, key: &str) -> Result<f64, String> {
    let Some(value) = args.get(key) else { return Ok(0.) };
    value.as_i64().map(|n| n as f64).or_else(|| value.as_u64().map(|n| n as f64)).ok_or_else(|| format!("{key} must be an integer."))
}

fn finite(value: &Value) -> Result<f64, String> {
    value.as_f64().filter(|n| n.is_finite()).ok_or_else(|| "Enter a finite number.".to_owned())
}

pub(super) fn character_spacing(value: &str) -> Result<(f32, olo_rex_term::settings::SpacingUnit), String> {
    use olo_rex_term::settings::SpacingUnit;
    let value = value.trim();
    let (number, unit, allowed) = if let Some(num) = value.strip_suffix('%') {
        (num, SpacingUnit::Percent, -50.0..=100.0)
    } else if let Some(num) = value.strip_suffix("px") {
        (num, SpacingUnit::Pixels, -2.0..=24.0)
    } else {
        (value, SpacingUnit::Points, -2.0..=24.0)
    };
    let number = number.trim_end().parse::<f32>().ok().filter(|n| allowed.contains(n)).ok_or("Use -2 to 24 points or pixels, or -50% to 100%.")?;
    Ok((number, unit))
}

impl Setting {
    /// Keep the wire schema complete and offer only the options this client can use.
    pub fn choices(&self) -> &'static [&'static str] {
        match self.kind {
            Kind::Choice(_, _) if self.id == "client.setting.remote_hosts.ssh.agent" => &["system", "custom"],
            Kind::Choice(_, choices) => choices,
            _ => &[],
        }
    }

    pub fn default_value(&self) -> Value {
        match self.kind {
            Kind::Switch(b) => json!(b),
            Kind::Text(s) | Kind::Choice(s, _) => json!(s),
            Kind::Number(n, ..) => json!(n),
            Kind::Status(sound) => {
                let alert = sound != "loading";
                json!({"tabs":true, "dock_badge":alert, "notifications":alert, "sound":alert, "sound_name":sound})
            }
        }
    }

    /// Compute the proposed value without changing the file or a live window.
    pub fn proposed(&self, current: &Value, args: &Value) -> Result<Value, String> {
        let args = args.as_object().ok_or("Setting arguments must be an object.")?;
        for key in args.keys() {
            if key != "value"
                && !match self.kind {
                    Kind::Number(..) => matches!(key.as_str(), "increase" | "decrease" | "reset"),
                    Kind::Status(_) => matches!(key.as_str(), "tabs" | "dock_badge" | "notifications" | "sound" | "sound_name"),
                    _ => false,
                }
            {
                return Err(format!("Unknown argument for {}.", self.id));
            }
        }
        let value = args.get("value");
        match self.kind {
            Kind::Switch(_) => Ok(json!(boolean(args, "value")?.unwrap_or(!current.as_bool().ok_or("Invalid switch state.")?))),
            Kind::Choice(_, options) => {
                let choice = if let Some(value) = value {
                    value.as_str().filter(|v| options.contains(v)).ok_or("Unknown choice.")?
                } else {
                    let i = options.iter().position(|v| Some(*v) == current.as_str()).ok_or("Unknown current choice.")?;
                    options[(i + 1) % options.len()]
                };
                Ok(json!(choice))
            }
            Kind::Number(default, min, max, step) => {
                if args.is_empty() {
                    return Err("Supply value, increase, decrease or reset.".into());
                }
                let start = if boolean(args, "reset")?.unwrap_or(false) { default } else { finite(current)? };
                let start = value.map(finite).transpose()?.unwrap_or(start);
                if self.id == super::UNDO_LIMIT && (start.fract() != 0. || !(min..=max).contains(&start)) {
                    return Err("Enter a whole number of seconds from 0 to 600.".into());
                }
                let next = start + (steps(args, "increase")? - steps(args, "decrease")?) * step;
                let clamped = next.clamp(min, max);
                if self.id == "client.setting.interface.tabs.count" && clamped.fract() != 0. {
                    return Err("The number of pane icons must be an integer.".into());
                }
                Ok(json!(clamped))
            }
            Kind::Text(_) => {
                let value = value.and_then(Value::as_str).ok_or("A text value is required.")?;
                let max_len = if self.id.ends_with(".palette") { 8192 } else { 4096 };
                if value.len() > max_len || value.chars().any(char::is_control) {
                    return Err("The setting contains a control character or is too long.".into());
                }
                if self.id.ends_with(".character_spacing") {
                    character_spacing(value)?;
                }
                if self.id.ends_with(".custom_path") && !value.is_empty() && !std::path::Path::new(value).is_absolute() {
                    return Err("Choose an absolute path for the SSH agent socket.".into());
                }
                Ok(json!(value))
            }
            Kind::Status(_) => {
                let mut rule: Channels = serde_json::from_value(current.clone()).map_err(|e| e.to_string())?;
                let all = if args.is_empty() { Some(!(rule.tabs || rule.dock_badge || rule.notifications || rule.sound)) } else { boolean(args, "value")? };
                for (name, target) in [("tabs", &mut rule.tabs), ("dock_badge", &mut rule.dock_badge), ("notifications", &mut rule.notifications), ("sound", &mut rule.sound)] {
                    if let Some(value) = boolean(args, name)?.or(all) {
                        *target = value;
                    }
                }
                if let Some(sound) = args.get("sound_name") {
                    rule.sound_name = sound.as_str().filter(|s| SOUNDS.contains(s)).ok_or("Unknown sound.")?.to_owned();
                }
                Ok(json!(rule))
            }
        }
    }
}
