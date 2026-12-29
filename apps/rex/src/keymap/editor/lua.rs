//! Render the editable layer as text for a person to inspect and copy.
//! Nothing here installs a script or changes the server configuration.

use super::{KeymapLayer, Value, sequence};
use std::fmt::Write;

fn quoted(out: &mut String, text: &str) {
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_ascii_control() => write!(out, "\\{:03}", c as u32).unwrap(),
            c => out.push(c),
        }
    }
    out.push('"');
}

fn value(out: &mut String, input: &Value) -> Result<(), &'static str> {
    match input {
        Value::Null => return Err("A null value would remove a Lua argument."),
        Value::String(s) => quoted(out, s),
        Value::Number(n) => {
            if n.as_u64().is_some_and(|v| v > 9_007_199_254_740_991) || n.as_i64().is_some_and(|v| v < -9_007_199_254_740_991) {
                return Err("An integer in this shortcut is too large to copy exactly.");
            }
            write!(out, "{n}").unwrap();
        }
        Value::Bool(b) => write!(out, "{b}").unwrap(),
        Value::Array(items) => {
            if items.is_empty() {
                return Err("An empty list has no distinct Lua table representation.");
            }
            out.push('{');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push_str(", ");
                }
                value(out, item)?;
            }
            out.push('}');
        }
        Value::Object(items) => {
            out.push('{');
            for (index, (key, item)) in items.iter().enumerate() {
                if index > 0 {
                    out.push_str(", ");
                }
                out.push('[');
                quoted(out, key);
                out.push_str("] = ");
                value(out, item)?;
            }
            out.push('}');
        }
    }
    Ok(())
}

pub(super) fn export(layer: &KeymapLayer) -> Result<String, &'static str> {
    let mut out = String::new();
    for r in &layer.removals {
        if super::parse_keys(&r.keys).is_none() || r.action.as_deref().is_some_and(|name| name.trim().is_empty()) {
            return Err("This removal cannot be copied as a Lua shortcut.");
        }
        out.push_str("rex.unbind(");
        quoted(&mut out, &sequence(r.mode.as_deref(), &r.keys));
        if let Some(action) = &r.action {
            out.push_str(", ");
            quoted(&mut out, action);
        }
        out.push_str(")\n");
    }
    for b in &layer.bindings {
        out.push_str("rex.bind(");
        quoted(&mut out, &sequence(b.mode.as_deref(), &b.keys));
        out.push_str(", ");
        quoted(&mut out, &b.action);
        if let Some(args) = &b.args {
            out.push_str(", ");
            value(&mut out, args)?;
        }
        out.push_str(")\n");
    }
    Ok(out)
}
