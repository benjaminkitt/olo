//! The compiler, host and author tools share the signatures in the library registry.

use crate::library::{PRELUDE, library};
use std::fmt::Write;

pub mod icons {
    include!(concat!(env!("OUT_DIR"), "/icon_names.rs"));
}

pub struct Topic {
    pub name: &'static str,
    pub about: &'static str,
    written: &'static str,
}

macro_rules! topics {
    ($($name:literal => $about:literal),* $(,)?) => {
        pub const TOPICS: &[Topic] = &[$(Topic {
            name: $name, about: $about, written: include_str!(concat!("guide/",$name,".md"))
        }),*];
    }
}

topics!(
    "basics" => "Packages, modules, functions and values",
    "layout" => "Automatic forms, actions, lists and panes",
    "views" => "Native controls and window events",
    "models" => "Combine document editors, system monitors and desktop services",
    "icons" => "Icon names for standalone apps and the Olo desktop",
    "games" => "Playfields, sprites, controls and live changes",
    "data" => "Kinds, permissions, offers and lenses",
    "settings" => "Rules, settings and private data",
    "tasks" => "Tasks, cancellation and files",
    "checks" => "Checks and the simulated clock",
    "types" => "Built-in records and enums",
);

#[derive(Debug, Clone, serde::Serialize)]
pub struct Argument {
    pub name: String,
    pub ty: String,
    pub required: bool,
    /// Allowed enum cases, without the leading dot.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub choices: Vec<&'static str>,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct Operation {
    pub arguments: Vec<Argument>,
    pub result: String,
    pub allowed_in: Vec<&'static str>,
    pub name: String,
    pub signature: String,
    pub context: &'static str,
    pub since: u32,
    pub permission: Option<&'static str>,
    pub topic: &'static str,
    pub description: &'static str,
}

/// Search by dispatch key (including `check` for test operations) or source name.
pub fn operations(prefix: &str) -> Vec<Operation> {
    let lib = library();
    let argument = |name: &str, ty: &crate::types::Type, required| {
        let choices = match ty {
            crate::types::Type::Enum(i) => lib.types.enums[*i as usize].cases.iter().map(|(case, _)| case.as_ref()).collect(),
            _ => Vec::new(),
        };
        Argument { name: name.into(), ty: lib.types.show(ty), required, choices }
    };
    let mut out = Vec::new();
    for e in &lib.entries {
        if e.key.starts_with(prefix) || e.name.starts_with(prefix) || e.key.strip_prefix("check ").is_some_and(|k| k.starts_with(prefix)) {
            out.push(Operation {
                name: e.key.clone(),
                signature: e.signature.into(),
                arguments: e.params.iter().map(|p| argument(&p.name, &p.ty, p.default.is_none())).collect(),
                result: lib.types.show(&e.result),
                allowed_in: crate::library::contexts(e.sort).iter().map(|sort| sort.word()).collect(),
                context: e.sort.word(),
                since: e.since,
                permission: e.permission,
                topic: lib.topics[e.topic],
                description: e.doc,
            });
        }
    }
    for method in lib.queries {
        let name = format!("Kind.{}", method.name);
        if name.starts_with(prefix) || method.name.starts_with(prefix) {
            // The placeholder is a real typed record until the display step.
            let kind = lib.types.record("Event").expect("built-in Event");
            let show = |ty: &crate::types::Type| lib.types.show(ty).replace("Event", "Kind");
            let arguments = method.arguments(kind).into_iter().map(|(name, ty, optional)| Argument { name: name.into(), ty: show(&ty), required: !optional, choices: Vec::new() }).collect::<Vec<_>>();
            let args = arguments.iter().map(|a| format!("{}: {}{}", a.name, a.ty, if a.required { "" } else { " = omitted" })).collect::<Vec<_>>();
            let result = show(&method.result(kind));
            out.push(Operation {
                signature: format!("{name}({}) -> {result}", args.join(", ")),
                name,
                arguments,
                result,
                allowed_in: crate::library::contexts(method.sort).iter().map(|s| s.word()).collect(),
                context: method.sort.word(),
                since: method.since,
                permission: Some(method.permission),
                topic: "data",
                description: method.doc,
            });
        }
    }
    for e in &lib.elements {
        if e.name.starts_with(prefix) {
            out.push(Operation {
                arguments: e.args.iter().map(|p| argument(&p.name, &p.ty, e.required().contains(&&*p.name))).collect(),
                result: "View".into(),
                allowed_in: vec!["view"],
                name: e.name.to_string(),
                signature: e.signature.into(),
                context: "view",
                since: 1,
                permission: None,
                topic: "views",
                description: e.doc,
            });
        }
    }
    for e in &lib.events {
        let name = format!("on {}", e.name);
        if name.starts_with(prefix) || e.name.starts_with(prefix) {
            let args = if e.reads_kind {
                " Kind(item)".to_string()
            } else if e.params.is_empty() {
                String::new()
            } else {
                format!("({})", e.params.iter().map(|t| lib.types.show(t)).collect::<Vec<_>>().join(", "))
            };
            out.push(Operation {
                arguments: if e.reads_kind {
                    vec![Argument { name: "item".into(), ty: "Kind".into(), required: false, choices: Vec::new() }]
                } else {
                    e.params.iter().map(|ty| argument("event", ty, false)).collect()
                },
                result: "Nothing".into(),
                allowed_in: vec!["app"],
                signature: format!("{name}{args}"),
                name,
                context: "event",
                since: 1,
                permission: e.reads_kind.then_some("Kind read"),
                topic: "views",
                description: e.doc,
            });
        }
    }
    out
}

fn write_op(out: &mut String, op: &Operation) {
    let _ = write!(out, "- `{}`  {}", op.signature, op.description);
    if let Some(capability) = op.permission {
        if !out.ends_with('.') {
            out.push('.');
        }
        let _ = write!(out, " Requires `needs {capability}`.");
    }
    out.push('\n');
}

pub fn topic(name: &str) -> Option<String> {
    if let Some(t) = TOPICS.iter().find(|t| t.name == name) {
        let mut out = t.written.to_string();
        if name == "icons" {
            for (heading, names) in [("Standalone and desktop", icons::STANDALONE), ("Additional desktop icons", icons::DESKTOP_EXTRA)] {
                if names.is_empty() {
                    continue;
                }
                let _ = writeln!(out, "\n## {heading}\n");
                for row in names.chunks(4) {
                    let _ = writeln!(out, "- `{}`", row.join("`, `"));
                }
            }
        }
        if name == "types" {
            let _ = writeln!(out, "\n```otalk\n{}\n```", PRELUDE.trim());
        }
        if matches!(name, "views" | "checks" | "data") {
            out.push('\n');
            for op in operations("").into_iter().filter(|op| op.topic == name) {
                write_op(&mut out, &op);
            }
        }
        if name == "views" {
            for (heading, args) in [("Common arguments", &library().every), ("Container arguments", &library().stack)] {
                let _ = writeln!(out, "\n## {heading}\n");
                for (key, ty, doc) in args {
                    let _ = writeln!(out, "- `{key}: {ty}`  {doc}");
                }
            }
        }
        return Some(out);
    }
    let key = library().topics.iter().find(|key| **key == name)?;
    let mut out = format!("# {key}\n\n");
    for op in operations("").iter().filter(|op| op.topic == *key) {
        write_op(&mut out, op);
    }
    Some(out)
}

pub fn look_up(word: &str) -> String {
    let word = word.trim().to_lowercase();
    let mut out = String::new();
    for op in operations("") {
        if !word.is_empty() && op.signature.to_lowercase().contains(&word) {
            write_op(&mut out, &op);
        }
    }
    if out.is_empty() { format!("The topics are {}.\n", names().join(", ")) } else { out }
}

fn names() -> Vec<&'static str> {
    TOPICS.iter().map(|t| t.name).chain(library().topics.iter().copied().filter(|name| !TOPICS.iter().any(|t| t.name == *name))).collect()
}

pub fn whole() -> String {
    let mut out = String::from("# otalk language reference\n");
    for name in names() {
        if let Some(s) = topic(name) {
            out.push('\n');
            out.push_str(&s);
        }
    }
    out
}

/// Each otalk fence in a topic contains a complete app or a checks file.
pub fn examples(t: &Topic) -> Vec<(String, String)> {
    t.written
        .split("```otalk\n")
        .skip(1)
        .filter_map(|block| {
            let (code, _) = block.split_once("```")?;
            let kind = if code.starts_with("check ") { "checks" } else { "app" };
            Some((kind.to_string(), code.to_string()))
        })
        .collect()
}

#[cfg(test)]
mod tests;
