//! External capabilities and resources an app can request access to.

use std::fmt;
use std::sync::Arc;

/// A single access type. Granting one never implies another.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Access {
    Read(Arc<str>),
    Add(Arc<str>),
    Change(Arc<str>),
    Delete(Arc<str>),
    /// Capability offered by another app (app name, offer name).
    App(Arc<str>, Arc<str>),
    /// Host capability such as `notices`.
    Plain(Arc<str>),
}

/// Built-in simple capabilities: `(name, description)`.
pub const PLAIN: &[(&str, &str)] = &[("notices", "Show notices"), ("clipboard", "Copy text to the clipboard")];

/// Formats an app identifier for display (for example, `ToDo` becomes "To do").
pub fn spaced(app: &str) -> String {
    let mut out = String::new();
    for (i, c) in app.chars().enumerate() {
        if c.is_uppercase() && i > 0 {
            out.push(' ');
            out.extend(c.to_lowercase());
        } else {
            out.push(c);
        }
    }
    out
}

/// Pluralizes a shared kind name for UI text (for example, "events", "people").
pub fn many(kind: &str) -> String {
    let word: String = kind.rsplit('.').next().unwrap_or(kind).to_string();
    // Formats CamelCase kind names such as `PackingItem` as "packing items".
    let mut out = String::new();
    for (i, c) in word.chars().enumerate() {
        if c.is_uppercase() && i > 0 {
            out.push(' ');
        }
        out.extend(c.to_lowercase());
    }
    match out.as_str() {
        "person" => return "people".into(),
        s if s.ends_with('y') && !s.ends_with("ay") && !s.ends_with("ey") && !s.ends_with("oy") => {
            out.pop();
            out.push_str("ies");
        }
        s if s.ends_with('s') || s.ends_with('x') || s.ends_with("ch") || s.ends_with("sh") => out.push_str("es"),
        _ => out.push('s'),
    }
    out
}

/// Formats a singular kind name with its indefinite article ("an event", "a person").
pub fn one(kind: &str) -> String {
    let word = one_bare(kind);
    let article = if word.starts_with(['a', 'e', 'i', 'o', 'u']) { "an" } else { "a" };
    format!("{article} {word}")
}

pub fn one_bare(kind: &str) -> String {
    let mut out = String::new();
    for (i, c) in kind.rsplit('.').next().unwrap_or(kind).chars().enumerate() {
        if c.is_uppercase() && i > 0 {
            out.push(' ');
        }
        out.extend(c.to_lowercase());
    }
    out
}

/// "start, end and route"
pub fn listed<S: AsRef<str>>(all: &[S]) -> String {
    match all {
        [] => String::new(),
        [one] => one.as_ref().to_string(),
        [some @ .., last] => {
            let some: Vec<&str> = some.iter().map(|s| s.as_ref()).collect();
            format!("{} and {}", some.join(", "), last.as_ref())
        }
    }
}

/// Returns true if `allowed` covers every field in `wants` (`None` means all fields).
pub fn covers<S: AsRef<str>, T: AsRef<str>>(allowed: Option<&[S]>, wants: Option<&[T]>) -> bool {
    match (allowed, wants) {
        (None, _) => true,
        (Some(_), None) => false,
        (Some(a), Some(w)) => w.iter().all(|f| a.iter().any(|o| o.as_ref() == f.as_ref())),
    }
}

fn identifier(name: &str) -> bool {
    name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_') && name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
}

impl Access {
    /// Parses an access with optional field filter (`Event(start, end) read` or `read Event(start,
    /// end)`).
    pub fn parse_with_fields(s: &str) -> Option<(Access, Option<Vec<Arc<str>>>)> {
        let mut s = s.trim().to_string();
        let mut fields = None;
        if let Some((before, rest)) = s.split_once('(')
            && let Some((inside, after)) = rest.split_once(')')
        {
            let names = inside.split(',').map(str::trim).collect::<Vec<_>>();
            if !names.iter().all(|field| identifier(field)) {
                return None;
            }
            fields = Some(names.into_iter().map(Arc::from).collect());
            s = format!("{} {}", before.trim(), after.trim()).trim().to_string();
        }
        if let Some((kind, verb)) = s.rsplit_once(' ')
            && matches!(verb, "read" | "add" | "change" | "delete")
        {
            s = format!("{verb} {kind}");
        }
        let access = Access::parse(&s)?;
        if fields.is_some() && matches!(access, Access::App(..) | Access::Plain(_)) {
            return None;
        }
        Some((access, fields))
    }

    /// The host describes requested access separately from the app’s reason.
    pub fn sentence(&self) -> String {
        match self {
            Access::Read(k) => format!("Read your {}", many(k)),
            Access::Add(k) => format!("Add {}", many(k)),
            Access::Change(k) => format!("Change your {}", many(k)),
            Access::Delete(k) => format!("Delete your {}", many(k)),
            Access::App(app, what) => format!("What {} offers: {}", spaced(app), what.replace('_', " ")),
            Access::Plain(p) => PLAIN.iter().find(|(n, _)| *n == &**p).map_or(p.to_string(), |(_, s)| s.to_string()),
        }
    }

    pub fn parse(s: &str) -> Option<Access> {
        let (word, rest) = s.split_once(' ').unwrap_or((s, ""));
        if matches!(word, "read" | "change" | "delete" | "add") && (!rest.split('.').all(identifier) || !rest.rsplit('.').next().is_some_and(|name| name.starts_with(|c: char| c.is_ascii_uppercase())))
        {
            return None;
        }
        Some(match word {
            "read" => Access::Read(rest.into()),
            "add" => Access::Add(rest.into()),
            "change" => Access::Change(rest.into()),
            "delete" => Access::Delete(rest.into()),
            "app" => {
                let (a, b) = rest.split_once('.')?;
                if !identifier(a) || !identifier(b) {
                    return None;
                }
                Access::App(a.into(), b.into())
            }
            p if rest.is_empty() && PLAIN.iter().any(|(n, _)| *n == p) => Access::Plain(p.into()),
            _ => return None,
        })
    }
}

pub fn capital(s: &str) -> String {
    let mut c = s.chars();
    c.next().map_or(String::new(), |f| f.to_uppercase().chain(c).collect())
}

/// Canonical string representation used in storage and code.
impl fmt::Display for Access {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Access::Read(k) => write!(f, "read {k}"),
            Access::Add(k) => write!(f, "add {k}"),
            Access::Change(k) => write!(f, "change {k}"),
            Access::Delete(k) => write!(f, "delete {k}"),
            Access::App(a, o) => write!(f, "app {a}.{o}"),
            Access::Plain(p) => write!(f, "{p}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_as_a_sentence() {
        assert_eq!(Access::Change("Event".into()).sentence(), "Change your events");
        assert_eq!(Access::Read("Person".into()).sentence(), "Read your people");
        assert_eq!(Access::App("Sprites".into(), "characters".into()).sentence(), "What Sprites offers: characters");
        assert_eq!(one("Event"), "an event");
    }

    #[test]
    fn some_fields_only() {
        let f = |s: &str| {
            let (a, f) = Access::parse_with_fields(s).expect("an access");
            (a.to_string(), f.map(|f| listed(&f)))
        };
        let some = |s: &str| Some(s.to_string());
        assert_eq!(f("read Event(start, end, route)"), ("read Event".into(), some("start, end and route")));
        assert_eq!(f("Event(start) read"), ("read Event".into(), some("start")));
        assert_eq!(f("change Event"), ("change Event".into(), None));
        for bad in ["read", "read Entry()", "Entry(start,) read", "read Entry(note", "app .offer", "notices change", "notices(unused)"] {
            assert!(Access::parse_with_fields(bad).is_none(), "{bad}");
        }
        assert!(covers(Some(&["start", "end"]), Some(&["end"])) && covers::<&str, &str>(None, None));
        assert!(!covers(Some(&["start"]), Some(&["end"])) && !covers::<_, &str>(Some(&["start"]), None));
    }

    #[test]
    fn stored_form_comes_back() {
        for a in ["read Event", "delete Task", "app Hours.openEntry", "notices", "clipboard"] {
            assert_eq!(Access::parse(a).unwrap().to_string(), a);
        }
    }
}
