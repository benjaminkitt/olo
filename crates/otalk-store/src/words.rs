//! Format record changes and lens mappings from the actual requests.

use jiff::civil::Date;
use jiff::tz::TimeZone;
use otalk_lang::access::{capital, many, one_bare};
use otalk_lang::ast::BinOp;
use otalk_lang::lens::{Const, How, Only, Piece};
use otalk_lang::types::{Type, Types};
use serde_json::Value as J;

use crate::data::{Find, Is, same};
use crate::repeat::{local, read_day};

const LONG: usize = 60;

pub fn short(t: &str) -> String {
    let t = t.split_whitespace().collect::<Vec<_>>().join(" ");
    if t.chars().count() <= LONG {
        return t;
    }
    t.chars().take(LONG - 1).collect::<String>() + "…"
}

/// `picked_by` reads as "picked by".
pub fn plain(field: &str) -> String {
    field.rsplit('.').next().unwrap_or(field).replace('_', " ")
}

pub fn day(d: Date) -> String {
    d.strftime("%a %-d %B").to_string()
}

pub fn clock(at: i64, zone: &TimeZone) -> String {
    let t = local(at, zone).1;
    format!("{}:{:02}", t.hour(), t.minute())
}

pub fn moment(at: i64, zone: &TimeZone) -> String {
    format!("{} at {}", day(local(at, zone).0), clock(at, zone))
}

pub fn length(ms: i64) -> String {
    let (h, m, s) = (ms / 3_600_000, ms / 60_000 % 60, ms / 1000 % 60);
    match (h, m, s) {
        (0, 0, s) => format!("{s} s"),
        (0, m, 0) => format!("{m} min"),
        (0, m, s) => format!("{m} min {s} s"),
        (h, 0, _) => format!("{h} h"),
        (h, m, _) => format!("{h} h {m} min"),
    }
}

/// Formats a JSON value of type `ty` into user-readable text.
pub fn value(types: &Types, ty: &Type, v: &J, zone: &TimeZone) -> String {
    match (ty, v) {
        (_, J::Null) => "nothing".into(),
        (Type::Option(t), v) => value(types, t, v, zone),
        (Type::Time, v) => v.as_i64().map_or_else(String::new, |t| moment(t, zone)),
        (Type::Duration, v) => v.as_i64().map_or_else(String::new, length),
        (Type::Date, v) => read_day(v).map_or_else(String::new, day),
        (Type::Bool, J::Bool(b)) => if *b { "yes" } else { "no" }.into(),
        (Type::Text, J::String(s)) if s.trim().is_empty() => "nothing".into(),
        (Type::Text, J::String(s)) => format!("“{}”", short(s)),
        (Type::Enum(_), J::String(s)) => plain(s),
        (Type::Enum(_), v) => plain(v["case"].as_str().unwrap_or("")),
        (Type::List(t), J::Array(l)) => match (l.len(), &**t) {
            (0, _) => "nothing".into(),
            (n, Type::Text) if n <= 4 => l.iter().filter_map(J::as_str).map(short).collect::<Vec<_>>().join(", "),
            (1, _) => "one thing".into(),
            (n, _) => format!("{n} items"),
        },
        (Type::Map(..), J::Object(m)) => format!("{} items", m.len()),
        (Type::Record(r), v) => {
            let r = &types.records[*r as usize];
            if &*r.name == "Repeat" {
                return repeat(v);
            }
            if &*r.name == "Point" {
                return "a place on the map".into();
            }
            let parts: Vec<String> = r.fields[..r.declared()].iter().take(3).map(|f| format!("{} {}", plain(&f.name), value(types, &f.ty, &v[&*f.name], zone))).collect();
            parts.join(", ")
        }
        (Type::Picture, _) => "a picture".into(),
        (Type::File, v) => {
            let path = v["file"].as_str().unwrap_or("");
            format!("the file {}", path.rsplit('/').next().unwrap_or(path))
        }
        (Type::Id(r), _) => otalk_lang::access::one(&types.records[*r as usize].name),
        (_, J::String(s)) => short(s),
        (_, v) => v.to_string(),
    }
}

pub fn repeat(v: &J) -> String {
    let every = v["every"].as_str().unwrap_or("day");
    let n = v["interval"].as_i64().unwrap_or(1);
    let mut out = if n == 1 { format!("every {every}") } else { format!("every {n} {every}s") };
    if let Some(d) = read_day(&v["until"]) {
        out += &format!(" until {}", day(d));
    }
    out
}

/// Returns a display label for a record from its primary text field (`title`, `name`, `text`, or
/// first `Text` field), falling back to its kind name.
pub fn title(types: &Types, kind: &str, body: &J) -> String {
    let name = types.record(kind).and_then(|r| {
        let r = &types.records[r as usize];
        let texts = r.fields[..r.declared()].iter().filter(|f| f.ty == Type::Text);
        // Prefer `title`, `name`, or `text` over earlier text fields such as a message's
        // conversation ID.
        let texts: Vec<&str> = texts.map(|f| &*f.name).collect();
        let best = ["title", "name", "text"].iter().find(|n| texts.contains(*n)).copied().or(texts.first().copied());
        best.and_then(|n| body[n].as_str()).map(short).filter(|t| !t.is_empty())
    });
    name.unwrap_or_else(|| otalk_lang::access::capital(&one_bare(kind)))
}

/// Formats a record addition, edit, or deletion as one line (for example, "Dentist: start from
/// 15:00 to 16:00").
pub fn change(types: &Types, kind: &str, before: Option<&J>, after: Option<&J>, zone: &TimeZone) -> String {
    let fields = |b: &J| -> Vec<(String, Type)> {
        let Some(r) = types.record(kind) else {
            return b.as_object().into_iter().flatten().map(|(k, _)| (k.clone(), Type::Json)).collect();
        };
        let r = &types.records[r as usize];
        let mut out: Vec<(String, Type)> = r.fields[..r.declared()].iter().map(|f| (f.name.to_string(), f.ty.clone())).collect();
        // Include extra non-internal fields stored on the record by other apps.
        let more = b.as_object().into_iter().flatten().map(|(k, _)| k).filter(|k| !k.starts_with('@'));
        out.extend(more.filter(|k| r.field(k).is_none()).map(|k| (k.clone(), Type::Json)));
        out
    };
    match (before, after) {
        (None, None) => String::new(),
        (None, Some(b)) => {
            let title = title(types, kind, b);
            let mut parts = Vec::new();
            // Combine same-day `start` and `end` into a single "Day, HH:MM to HH:MM" span.
            let span = b["start"].as_i64().zip(b["end"].as_i64()).filter(|(s, e)| local(*s, zone).0 == local(*e, zone).0);
            if let Some((s, e)) = span {
                parts.push(format!("{}, {} to {}", day(local(s, zone).0), clock(s, zone), clock(e, zone)));
            }
            for (f, t) in fields(b) {
                let v = &b[&*f];
                let text = value(types, &t, v, zone);
                let told = span.is_some() && matches!(&*f, "start" | "end");
                if !told && text != "nothing" && title != text.trim_matches(['“', '”']) && *v != J::Bool(false) {
                    parts.push(format!("{} {text}", plain(&f)));
                }
            }
            let more = parts.len().saturating_sub(8);
            if more > 0 {
                parts.truncate(8);
                parts.push(format!("and {more} more"));
            }
            if parts.is_empty() { title } else { format!("{title}: {}", parts.join(", ")) }
        }
        (Some(b), None) => match b["start"].as_i64() {
            Some(s) => format!("{}, {}", title(types, kind, b), moment(s, zone)),
            None => title(types, kind, b),
        },
        (Some(a), Some(b)) => {
            let mut parts = Vec::new();
            for (f, t) in fields(b) {
                let (x, y) = (&a[&*f], &b[&*f]);
                if same(x, y) {
                    continue;
                }
                let (mut from, mut to) = (value(types, &t, x, zone), value(types, &t, y, zone));
                if t == Type::Time
                    && let (Some(p), Some(q)) = (x.as_i64(), y.as_i64())
                    && local(p, zone).0 == local(q, zone).0
                {
                    (from, to) = (clock(p, zone), clock(q, zone));
                }
                if from == to {
                    parts.push(format!("{} changes", plain(&f)));
                } else {
                    parts.push(format!("{} from {from} to {to}", plain(&f)));
                }
            }
            for day in moved(a, b) {
                parts.push(format!("only the one on {}", crate::words::day(day)));
            }
            format!("{}: {}", title(types, kind, a), parts.join(", "))
        }
    }
}

/// Formats non-empty fields of a record as `(label, value)` pairs for display.
pub fn facts(types: &Types, kind: &str, body: &J, zone: &TimeZone) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let known = types.record(kind).map(|r| &types.records[r as usize]);
    for f in known.iter().flat_map(|r| &r.fields[..r.declared()]) {
        let says = value(types, &f.ty, &body[&*f.name], zone);
        out.push((otalk_lang::access::capital(&plain(&f.name)), says.trim_matches(['“', '”']).to_string()));
    }
    for (k, v) in body.as_object().into_iter().flatten() {
        if !k.starts_with('@') && known.is_none_or(|r| r.field(k).is_none()) {
            out.push((otalk_lang::access::capital(&plain(k)), value(types, &Type::Json, v, zone)));
        }
    }
    out.retain(|(_, says)| says != "nothing" && !says.is_empty());
    out
}

/// Returns dates whose `@moved` entry changed between `a` and `b`.
fn moved(a: &J, b: &J) -> Vec<Date> {
    let get = |x: &J| x.get(crate::repeat::MOVED).and_then(J::as_object).cloned().unwrap_or_default();
    let (a, b) = (get(a), get(b));
    b.iter().filter(|(k, v)| a.get(*k) != Some(v)).filter_map(|(k, _)| k.parse().ok()).collect()
}

/// "6 events", "one event", "no events".
pub fn count(n: usize, kind: &str) -> String {
    match n {
        0 => format!("no {}", many(kind)),
        1 => format!("one {}", one_bare(kind)),
        n => format!("{n} {}", many(kind)),
    }
}

/// Formats a date range as "from to to", or just `from` when both endpoints fall on the same day.
fn stretch(from: String, to: String) -> String {
    if from == to { from } else { format!("{from} to {to}") }
}

/// Formats a `Find` query and result count into a prompt line (for example, "6 events, Mon 21
/// December to Sun 27 December").
pub fn question(types: &Types, find: &Find, n: usize, zone: &TimeZone) -> String {
    let mut out = otalk_lang::access::capital(&count(n, &find.kind));
    if let Some((a, b)) = find.between {
        out += &format!(", {}", stretch(day(local(a, zone).0), day(local((b - 1).max(a), zone).0)));
    }
    let r = types.record(&find.kind).map(|r| &types.records[r as usize]);
    let type_of = |f: &str| r.and_then(|r| r.field(f).map(|i| r.fields[i as usize].ty.clone())).unwrap_or(Type::Json);
    // Combine lower and upper bounds on the same `Time` field into a single range phrase.
    let mut told = Vec::new();
    for (f, ..) in &find.filters {
        let is_time = match type_of(f) {
            Type::Option(t) => *t == Type::Time,
            t => t == Type::Time,
        };
        if !is_time || told.contains(&f) {
            continue;
        }
        told.push(f);
        let ends = |up: bool| {
            let mine = |is: &Is| if up { matches!(is, Is::Less | Is::AtMost) } else { matches!(is, Is::More | Is::AtLeast) };
            let all = find.filters.iter().filter(|(n, is, _)| n == f && mine(is)).filter_map(|(_, _, v)| v.as_i64());
            if up { all.min() } else { all.max() }
        };
        let at = |t: i64, up: bool| {
            let whole = local(t, zone).1 == jiff::civil::Time::midnight();
            if whole { day(local(if up { t - 1 } else { t }, zone).0) } else { value(types, &Type::Time, &t.into(), zone) }
        };
        let says = match (ends(false), ends(true)) {
            (Some(a), Some(b)) => stretch(at(a, false), at(b, true)),
            (Some(a), None) => format!("from {}", at(a, false)),
            (None, Some(b)) => format!("until {}", at(b, true)),
            (None, None) => continue,
        };
        out += &if &**f == "start" { format!(", {says}") } else { format!(", {} {says}", plain(f)) };
    }
    for (f, is, v) in &find.filters {
        if told.contains(&f) && *is != Is::Same {
            continue;
        }
        let ty = type_of(f);
        let word = match is {
            Is::Same => "is",
            Is::Less => "is before",
            Is::More => "is after",
            Is::AtMost => "is at most",
            Is::AtLeast => "is at least",
        };
        out += &format!(", {} {word} {}", plain(f), value(types, &ty, v, zone));
    }
    out
}

fn fixed(c: &Const) -> String {
    match c {
        Const::None => "nothing".into(),
        Const::Bool(b) => if *b { "yes" } else { "no" }.into(),
        Const::Int(v) => v.to_string(),
        Const::Num(v) => v.to_string(),
        Const::Text(t) if t.trim().is_empty() => "nothing".into(),
        Const::Text(t) => format!("“{t}”"),
        Const::Case(c) => plain(c),
    }
}

/// Describes how a lens field maps from your data and what happens when the app edits it.
pub fn through(how: &How, kind: &str) -> (String, String) {
    let one = one_bare(kind);
    let same = String::new();
    match how {
        How::Same(f) => (capital(&plain(f)), same),
        How::Join(parts) => {
            let all: Vec<String> = parts.iter().filter_map(|p| if let Piece::Field(f) = p { Some(plain(f)) } else { None }).collect();
            (format!("{}, combined", capital(&all.join(" and "))), "It is split again when it changes".into())
        }
        How::Split { from, part, .. } => {
            let which = ["first", "second", "third", "fourth"].get(*part).copied().unwrap_or("next");
            (format!("The {which} part of {}", plain(from)), "The other parts stay".into())
        }
        How::Between { from, to, unit, moves_end, .. } => {
            let unit = match *unit as i64 {
                1_000 => "seconds",
                60_000 => "minutes",
                3_600_000 => "hours",
                86_400_000 => "days",
                _ => "another unit",
            };
            let moves = plain(if *moves_end { to } else { from });
            (format!("The time from {} to {}, in {unit}", plain(from), plain(to)), format!("Changing it moves {moves}"))
        }
        How::Scale { from, times, plus, .. } if *times == 1.0 && *plus == 0.0 => (capital(&plain(from)), same),
        How::Scale { from, .. } => (format!("{}, in another unit", capital(&plain(from))), same),
        How::Day(f) => (format!("The day of {}", plain(f)), "The time of day stays".into()),
        How::Minute(f) => (format!("The time of day of {}", plain(f)), "The day stays".into()),
        How::Match { from, pairs } => {
            let all: Vec<String> = pairs.iter().map(|(a, b)| format!("{} is {}", fixed(a), fixed(b))).collect();
            (format!("{}, with its own names", capital(&plain(from))), all.join(", "))
        }
        How::Not(f) => (format!("The opposite of {}", plain(f)), same),
        How::Or(f, c) => (capital(&plain(f)), format!("Shown as {} where there is none", fixed(c))),
        How::Fixed(c) => (format!("Always {}", fixed(c)), "The app can't change it".into()),
        How::Migrated { .. } => ("Earlier field".into(), "This view and the previous version share this value.".into()),
        How::Kept(_) => (format!("Not in your {}", many(kind)), format!("otalk stores it with the {one}, for this app only")),
    }
}

/// Formats a lens `where` filter as a readable phrase (for example, "done is no").
pub fn only(o: &Only) -> String {
    let is = match o.op {
        BinOp::Eq => "is",
        BinOp::Ne => "isn't",
        BinOp::Lt => "is less than",
        BinOp::Le => "is at most",
        BinOp::Gt => "is more than",
        _ => "is at least",
    };
    format!("{} {is} {}", plain(&o.field), fixed(&o.value))
}

/// Formats a field's `Type` in plain English (for example, "a day and time" or "several texts, can
/// be missing").
pub fn sort_of(types: &Types, ty: &Type) -> String {
    match ty {
        Type::Text => "text".into(),
        Type::Int => "a whole number".into(),
        Type::Num => "a number".into(),
        Type::Bool => "yes or no".into(),
        Type::Time => "a day and time".into(),
        Type::Date => "a day".into(),
        Type::Duration => "a length of time".into(),
        Type::Color => "a color".into(),
        Type::Picture => "a picture".into(),
        Type::File => "a file on this computer".into(),
        Type::Option(t) => format!("{}, can be missing", sort_of(types, t)),
        Type::List(t) => match &**t {
            Type::Text => "several texts".into(),
            Type::Int | Type::Num => "several numbers".into(),
            Type::Picture => "several pictures".into(),
            Type::Id(r) => format!("several of your {}", many(&types.records[*r as usize].name)),
            Type::Record(r) => format!("several, each with {}", parts_of(types, *r)),
            _ => "several".into(),
        },
        Type::Id(r) => format!("one of your {}", many(&types.records[*r as usize].name)),
        Type::Enum(e) => {
            let all: Vec<String> = types.enums[*e as usize].cases.iter().map(|(n, _)| plain(n)).collect();
            format!("one of {}", all.join(", "))
        }
        Type::Record(r) => format!("made of {}", parts_of(types, *r)),
        _ => "anything".into(),
    }
}

fn parts_of(types: &Types, r: u16) -> String {
    let r = &types.records[r as usize];
    let all: Vec<String> = r.fields[..r.declared()].iter().map(|f| plain(&f.name)).collect();
    match all.split_last() {
        Some((last, rest)) if !rest.is_empty() => format!("{} and {last}", rest.join(", ")),
        _ => all.concat(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn changes_read_like_sentences() {
        let zone = TimeZone::get("Europe/Oslo").expect("a zone");
        let types = &otalk_lang::library::library().types;
        let at = |h: i8| crate::repeat::moment("2026-12-21".parse().expect("a day"), jiff::civil::Time::constant(h, 0, 0, 0), &zone);
        let a = json!({ "title": "Dentist", "start": at(15), "end": at(16), "place": "" });
        let mut b = a.clone();
        b["start"] = json!(at(16));
        let say = |a, b| change(types, "Event", a, b, &zone);
        assert_eq!(say(Some(&a), Some(&b)), "Dentist: start from 15:00 to 16:00");
        assert_eq!(say(None, Some(&a)), "Dentist: Mon 21 December, 15:00 to 16:00");
        assert_eq!(say(Some(&a), None), "Dentist, Mon 21 December at 15:00");
        let mut c = b.clone();
        c["repeat"] = json!({ "every": "week", "interval": 2 });
        assert!(say(Some(&a), Some(&c)).ends_with("repeat from nothing to every 2 weeks"));
        let task = change(types, "Task", Some(&json!({ "text": "Milk", "done": false })), Some(&json!({ "text": "Milk", "done": true })), &zone);
        assert_eq!(task, "Milk: done from no to yes");
        let find = Find { kind: "Event".into(), between: Some((at(0), at(0) + 7 * 86_400_000)), ..Find::default() };
        assert_eq!(question(types, &find, 6, &zone), "6 events, Mon 21 December to Sun 27 December");
        let find = Find { between: Some((at(9), at(18))), ..find };
        assert_eq!(question(types, &find, 1, &zone), "One event, Mon 21 December");
        let ask = |filters: Vec<(&str, Is, i64)>| {
            let filters = filters.into_iter().map(|(f, is, v)| (f.into(), is, json!(v))).collect();
            question(types, &Find { kind: "Event".into(), filters, ..Find::default() }, 2, &zone)
        };
        let week = vec![("start", Is::Less, at(0) + 7 * 86_400_000), ("start", Is::AtLeast, at(0))];
        assert_eq!(ask(week), "2 events, Mon 21 December to Sun 27 December");
        assert_eq!(ask(vec![("end", Is::More, at(9))]), "2 events, end from Mon 21 December at 9:00");
        assert_eq!(ask(vec![("start", Is::Less, at(0))]), "2 events, until Sun 20 December");
    }
}
