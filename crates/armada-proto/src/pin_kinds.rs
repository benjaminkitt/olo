//! Kinds of pin (`oa pin set TREE NAME --kind KIND --data FILE`): views an agent fills
//! with data alone. A kind is three files in `crates/armada-proto/kinds/KIND/`:
//! `shape.json` (its version, a line of what it is for, and the shape its data must have),
//! `view.json` (a pin's view, with the forms below that the expansion removes) and
//! `example.json` (data that sets as it stands). The daemon checks a pin's data against its
//! kind's shape, naming the path of what is wrong, and stores the view [`Kind::expand`]
//! makes of it: plain blocks whose bindings read the pin's own data and whose ids and
//! actions are copied from it, a view an agent could set by hand with `--view` and
//! `--data`. So a kind can do nothing such a view can't, and every app draws it as it
//! draws any view. Adding a kind is a folder of those three files, its fixtures in the
//! gallery (`apps/armada/pin-gallery/kind-KIND/`) and its line in [`KINDS`] (or in
//! [`ASKING`], a kind that asks or is pressed).
//!
//! *The shape.* A leaf: `"text"`; `"value"` (a text or a number); `"number"`; `"time"` (ms
//! or s since 1970, or an RFC 3339 time, as a step's `since`); `"bool"`; `"id"`
//! ([`crate::pin_view::is_id`], and no two the same in one pin's data: the only leaf the
//! expansion copies into a block's id or an action). A list of two words or more: one of
//! them. `[SHAPE]`: a list of that shape; `{"list": SHAPE, "least": N, "most": N}` with
//! bounds. `{"of": "KEY"}`: a text that is one of the list at `KEY` beside it (a decision's
//! `recommended`, one of its `choices`). An object: its keys, `"key?"` where it may be
//! left out, and no other key. Nothing takes any value whatever.
//!
//! *The view's forms.* In a list, `{"each": PATH, "block": B}` is B once for each item of
//! the list at PATH. On a block (or a list's item), `"if": PATH` keeps it only where the data
//! has something at PATH (not absent, null, "" or []), `"unless": PATH` only where it
//! hasn't; `"if": [PATH, …]` where it has something at one of them; `"if": {PATH: [WORDS]}`
//! where the value at each PATH is one of its WORDS (a word, or true or false), `"unless"`
//! where it isn't (a job's Stop while it is queued or running). In a string,
//! `{{@.x}}` is a binding to the item's `x` (`{{@}}` the item, `{{@@.x}}` the item around
//! it: written as the item's path in the data), and `{{=REF}}` the value at REF copied in
//! as text now (`{{=A|B}}`: A's, else B's), `@index` (`@@index`) its place. A value
//! `{"copy": REF, "or": STRING}` is the value at REF as it is (else the string, else
//! dropped), and `{"count": PATH, "where": {KEY: [WORDS]}}` how many items the lists at PATH
//! have (`*` for every item of a list on the way), with KEY one of WORDS where given.
//! The expansion counts as it goes and stops at the view's bounds ([`MOST_BLOCKS`],
//! [`DEEPEST`], [`crate::PIN_MAX_BYTES`]): refused, never built past them.

use serde_json::{Map, Value};

use crate::pin_view::{DEEPEST, MOST_BLOCKS, is_id, said};

/// A kind of pin, as this build ships it.
pub struct Kind {
    pub name: &'static str,
    shape_json: &'static str,
    view_json: &'static str,
    example_json: &'static str,
}

macro_rules! kind {
    ($name:literal) => {
        Kind {
            name: $name,
            shape_json: include_str!(concat!("../kinds/", $name, "/shape.json")),
            view_json: include_str!(concat!("../kinds/", $name, "/view.json")),
            example_json: include_str!(concat!("../kinds/", $name, "/example.json")),
        }
    };
}

/// The kinds that show ([`ASKING`] ask and are pressed; [`all`]: every kind). (`request` comes with
/// a pin's asks and a press's fate.)
pub const KINDS: &[Kind] = &[
    kind!("progress"),
    kind!("tracker"),
    kind!("report"),
    kind!("decision"),
    kind!("files"),
    // (Who is in a project and what each is doing: each state's members a section.)
    kind!("team"),
];

/// The kind named `name`, where this build has it.
pub fn kind(name: &str) -> Option<&'static Kind> {
    all().find(|k| k.name == name)
}

/// Every kind's name, for words ("progress, tracker, …").
pub fn names() -> String {
    all().map(|k| k.name).collect::<Vec<_>>().join(", ")
}

/// The kinds that ask the person and are pressed: a plan to approve, an alert, a job to
/// stop, a checklist ticked. A press is told to the pin's agent as any press is, and the
/// agent does what it asks with its own rights: a kind gives nobody a power.
pub const ASKING: &[Kind] = &[kind!("plan"), kind!("alert"), kind!("job"), kind!("checklist")];

/// Every kind this build has, [`KINDS`] then [`ASKING`].
pub fn all() -> impl Iterator<Item = &'static Kind> {
    KINDS.iter().chain(ASKING)
}

/// What a pin of a kind waits on the person for ([`waiting`]): each thing by its key, with
/// its words (a question; a plan's summary, or nothing).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Waiting {
    pub on: crate::PinWaitsOn,
    pub items: Vec<(String, String)>,
}

/// What a pin of kind `kind` waits on the person for, read from its `data`; none where it
/// waits on nothing. A decision waits while a question has no `answer`, each question
/// keyed by its `id`, else its words; a plan until it is `approved` (keyed `plan`: a new
/// version of it is no new question, and its agent asks again with `--attention`). No
/// other kind waits: a checklist is ticked at the person's pace, a job's Stop is theirs to
/// choose, and an alert's agent asks (`--attention`) where it can't wait.
pub fn waiting(kind: &str, data: &Value) -> Option<Waiting> {
    let words = |v: Option<&Value>| v.and_then(Value::as_str).unwrap_or_default().to_owned();
    let (on, items) = match kind {
        "decision" => {
            let open = data.get("questions").and_then(Value::as_array).into_iter().flatten().filter(|q| !answered(q.get("answer")));
            (crate::PinWaitsOn::Answer, open.map(|q| (question_key(q), words(q.get("question")))).collect::<Vec<_>>())
        }
        "plan" if data.get("approved").and_then(Value::as_bool) != Some(true) => (crate::PinWaitsOn::Approval, vec![("plan".to_owned(), words(data.get("summary")))]),
        _ => return None,
    };
    (!items.is_empty()).then_some(Waiting { on, items })
}

/// The key of what a press of `action` answers on a pin of kind `kind` with `data`, where
/// it is one of [`waiting`]'s: a decision's `choose:QUESTION:CHOICE` (its question by its
/// `id`, else its place), anything pressed on a plan.
pub fn waiting_answered_by(kind: &str, data: &Value, action: &str) -> Option<String> {
    match kind {
        "decision" => {
            let question = action.strip_prefix("choose:")?.rsplit_once(':')?.0;
            let questions = data.get("questions")?.as_array()?;
            let by_id = questions.iter().find(|q| q.get("id").and_then(Value::as_str).is_some_and(|id| !id.is_empty() && id == question));
            let q = by_id.or_else(|| question.parse::<usize>().ok().and_then(|i| questions.get(i)).filter(|q| !q.get("id").and_then(Value::as_str).is_some_and(|id| !id.is_empty())))?;
            Some(question_key(q))
        }
        "plan" => Some("plan".to_owned()),
        _ => None,
    }
}

/// A decision's question's key: its `id`, else its words.
fn question_key(q: &Value) -> String {
    match q.get("id").and_then(Value::as_str).filter(|id| !id.is_empty()) {
        Some(id) => id.to_owned(),
        None => q.get("question").and_then(Value::as_str).unwrap_or_default().to_owned(),
    }
}

/// Whether an `answer` is there: anything but absent, null or "".
fn answered(answer: Option<&Value>) -> bool {
    !matches!(answer, None | Some(Value::Null)) && answer.and_then(Value::as_str) != Some("")
}

impl Kind {
    fn file(&self, text: &str, what: &str) -> Value {
        serde_json::from_str(text).unwrap_or_else(|e| panic!("the {} kind's {what} isn't JSON: {e}", self.name))
    }

    /// Its version: it changes when data that fitted may no longer fit, never for its look
    /// alone.
    pub fn version(&self) -> u32 {
        self.file(self.shape_json, "shape.json")["version"].as_u64().unwrap_or(1) as u32
    }

    /// What it is for, in a line.
    pub fn about(&self) -> String {
        said(&self.file(self.shape_json, "shape.json")["about"])
    }

    /// What its presses are and how to answer each (its `shape.json`'s `pressed`): none
    /// for a kind that isn't pressed.
    pub fn pressed(&self) -> Option<String> {
        self.file(self.shape_json, "shape.json").get("pressed").map(said).filter(|p| !p.is_empty())
    }

    /// The shape its data must have, in the language above.
    pub fn shape(&self) -> Value {
        self.file(self.shape_json, "shape.json")["data"].clone()
    }

    /// Data that sets as it stands.
    pub fn example(&self) -> Value {
        self.file(self.example_json, "example.json")
    }

    /// Whether `data` has its shape: else what is wrong, by its path
    /// ("steps[3].state: one of todo, doing, done, blocked, skipped, failed").
    pub fn check(&self, data: &Value) -> Result<(), String> {
        if !data.is_object() {
            return Err(format!("a {}'s data is an object: its shape is `oa pin kind {}`", self.name, self.name));
        }
        let mut ids = Vec::new();
        check(&self.shape(), data, "", None, &mut ids)
    }

    /// The view `data` makes of it, checked first: plain blocks, within a view's bounds.
    pub fn expand(&self, data: &Value) -> Result<Value, String> {
        self.expanded(data).0
    }

    /// [`Self::expand`]'s view, with how far the expansion had gone when it ended, made or
    /// refused: the blocks it had made and the bytes it had copied (its tests judge the
    /// bounds by these, not by the time a busy computer takes).
    fn expanded(&self, data: &Value) -> (Result<Value, String>, usize, usize) {
        if let Err(why) = self.check(data) {
            return (Err(why), 0, 0);
        }
        let mut expander = Expander { data, blocks: 0, bytes: 0, sections: Vec::new() };
        let view = match expander.value(&self.file(self.view_json, "view.json"), &[], 0) {
            Ok(Some(view @ Value::Object(_))) => Ok(view),
            Ok(_) => Err(format!("the {} kind's view made nothing of this data", self.name)),
            Err(why) => Err(why),
        };
        (view, expander.blocks, expander.bytes)
    }
}

/// A path as it is said: "groups[1].items[3].state" (written "groups.1.items.3.state").
fn path_said(path: &str) -> String {
    let mut out = String::new();
    for part in path.split('.').filter(|p| !p.is_empty()) {
        if part.parse::<usize>().is_ok() {
            out.push_str(&format!("[{part}]"));
        } else {
            if !out.is_empty() {
                out.push('.');
            }
            out.push_str(part);
        }
    }
    out
}

fn join(path: &str, key: &str) -> String {
    if path.is_empty() { key.to_owned() } else { format!("{path}.{key}") }
}

fn is_time(value: &Value) -> bool {
    match value {
        Value::Number(_) => true,
        Value::String(text) => {
            let b = text.trim().as_bytes();
            let digits = |r: std::ops::Range<usize>| b.get(r).is_some_and(|s| s.iter().all(u8::is_ascii_digit));
            b.len() >= 19 && digits(0..4) && b[4] == b'-' && digits(5..7) && b[7] == b'-' && digits(8..10) && b[10] == b'T' && digits(11..13) && b[13] == b':' && digits(14..16) && b[16] == b':' && digits(17..19)
        }
        _ => false,
    }
}

/// `value` against `shape` at `path`; `beside`, the object it is a key of (for `of`);
/// `ids`, the ids met so far and where.
fn check(shape: &Value, value: &Value, path: &str, beside: Option<&Map<String, Value>>, ids: &mut Vec<(String, String)>) -> Result<(), String> {
    let at = path_said(path);
    let wrong = |what: &str| Err(format!("{at}: {what}"));
    match shape {
        Value::String(leaf) => match (leaf.as_str(), value) {
            ("text", Value::String(_)) | ("value", Value::String(_) | Value::Number(_)) | ("number", Value::Number(_)) | ("bool", Value::Bool(_)) => Ok(()),
            ("time", v) if is_time(v) => Ok(()),
            ("id", Value::String(id)) if is_id(id) => {
                if let Some((_, first)) = ids.iter().find(|(i, _)| i == id) {
                    return Err(format!("{} and {at}: the same id “{id}”", path_said(first)));
                }
                ids.push((id.clone(), path.to_owned()));
                Ok(())
            }
            ("text", _) => wrong("a text"),
            ("value", _) => wrong("a text or a number"),
            ("number", _) => wrong("a number"),
            ("bool", _) => wrong("true or false"),
            ("time", _) => wrong("a time: ms since 1970, or as 2026-12-09T14:02:00Z"),
            ("id", _) => wrong("an id: letters, digits, '-', '_' and '.', at most 64 of them"),
            (other, _) => panic!("a kind's shape has no leaf `{other}`"),
        },
        Value::Array(words) if words.len() > 1 => match value {
            Value::String(word) if words.iter().any(|w| w.as_str() == Some(word.as_str())) => Ok(()),
            _ => wrong(&format!("one of {}", words.iter().map(said).collect::<Vec<_>>().join(", "))),
        },
        Value::Array(one) => list(&one[0], value, path, 0, usize::MAX, ids),
        Value::Object(form) if form.contains_key("list") => {
            let bound = |key: &str, or: usize| form.get(key).and_then(Value::as_u64).map_or(or, |n| n as usize);
            list(&form["list"], value, path, bound("least", 0), bound("most", usize::MAX), ids)
        }
        Value::Object(form) if form.contains_key("of") => {
            let key = form["of"].as_str().unwrap_or("");
            let choices: Vec<&str> = beside.and_then(|b| b.get(key)).and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).collect();
            match value {
                Value::String(text) if choices.contains(&text.as_str()) => Ok(()),
                _ => wrong(&format!("one of its {key} ({})", choices.join(", "))),
            }
        }
        Value::Object(keys) => {
            let Value::Object(object) = value else {
                return wrong("an object");
            };
            // (In the order of the alphabet: a map's own order is the build's, whether
            // another package asked serde_json to keep it or not.)
            let mut named: Vec<&str> = keys.keys().map(|k| k.trim_end_matches('?')).collect();
            named.sort_unstable();
            for key in object.keys() {
                if !named.contains(&key.as_str()) {
                    let place = if at.is_empty() { "the data".to_owned() } else { at.clone() };
                    return Err(format!("{place}: “{key}” isn't one of its keys ({})", named.join(", ")));
                }
            }
            let mut sorted: Vec<(&String, &Value)> = keys.iter().collect();
            sorted.sort_by_key(|(k, _)| k.trim_end_matches('?'));
            for (key, inner) in sorted {
                let (key, optional) = match key.strip_suffix('?') {
                    Some(key) => (key, true),
                    None => (key.as_str(), false),
                };
                match object.get(key) {
                    Some(Value::Null) | None if optional => {}
                    None => {
                        let place = if at.is_empty() { "the data".to_owned() } else { at.clone() };
                        return Err(format!("{place}: needs “{key}”"));
                    }
                    Some(v) => check(inner, v, &join(path, key), Some(object), ids)?,
                }
            }
            Ok(())
        }
        other => panic!("a kind's shape has no form {other}"),
    }
}

fn list(shape: &Value, value: &Value, path: &str, least: usize, most: usize, ids: &mut Vec<(String, String)>) -> Result<(), String> {
    let at = path_said(path);
    let Value::Array(items) = value else {
        return Err(format!("{at}: a list"));
    };
    if items.len() < least {
        return Err(format!("{at}: at least {least}"));
    }
    if items.len() > most {
        return Err(format!("{at}: at most {most}"));
    }
    for (i, item) in items.iter().enumerate() {
        check(shape, item, &join(path, &i.to_string()), None, ids)?;
    }
    Ok(())
}

/// Whether the data has something at a place: not absent, null, "" or [].
fn something(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::String(text)) => !text.is_empty(),
        Some(Value::Array(items)) => !items.is_empty(),
        Some(_) => true,
    }
}

struct Expander<'a> {
    data: &'a Value,
    blocks: usize,
    bytes: usize,
    /// The sections' ids made so far, each with the item it came of.
    sections: Vec<(String, String)>,
}

/// Where `@` is: the item's path in the data and its place, the innermost last.
type Stack = [(String, usize)];

impl Expander<'_> {
    /// The data path `reference` names (`@.x`, `@@`, a path of the data's own), or its place
    /// (`@index`): as a path, or a number.
    fn path_of(&self, reference: &str, stack: &Stack) -> Result<Value, String> {
        let reference = reference.trim();
        let ats = reference.chars().take_while(|c| *c == '@').count();
        if ats == 0 {
            return Ok(Value::String(reference.to_owned()));
        }
        let Some((path, index)) = stack.len().checked_sub(ats).and_then(|i| stack.get(i)) else {
            return Err(format!("the kind's view names `{reference}` outside an `each`"));
        };
        match &reference[ats..] {
            "index" => Ok(Value::from(*index)),
            "" => Ok(Value::String(path.clone())),
            rest => Ok(Value::String(join(path, rest.trim_start_matches('.')))),
        }
    }

    /// The value `reference` names, copied, where the data has something there.
    fn value_of(&self, reference: &str, stack: &Stack) -> Result<Option<Value>, String> {
        Ok(match self.path_of(reference, stack)? {
            Value::String(path) => crate::pin_view::lookup(self.data, &path).filter(|v| something(Some(v))).cloned(),
            index => Some(index),
        })
    }

    /// How many items the lists at `path` of `at` have; with `filter`, those whose KEY is
    /// one of its words (`where`).
    fn count(&self, at: &Value, path: &[&str], filter: Option<(&str, &[Value])>) -> usize {
        match path.split_first() {
            None => match at {
                Value::Array(items) => items.iter().filter(|item| filter.is_none_or(|(key, words)| item.get(key).is_some_and(|v| words.contains(v)))).count(),
                _ => 0,
            },
            Some((&"*", rest)) => at.as_array().into_iter().flatten().map(|item| self.count(item, rest, filter)).sum(),
            Some((key, rest)) => crate::pin_view::lookup(at, key).map_or(0, |inner| self.count(inner, rest, filter)),
        }
    }

    fn grew(&mut self, bytes: usize) -> Result<(), String> {
        self.bytes += bytes;
        if self.bytes > crate::PIN_MAX_BYTES {
            return Err(format!("the view this data makes would be more than {} KiB as JSON: less data", crate::PIN_MAX_BYTES / 1024));
        }
        Ok(())
    }

    fn string(&mut self, text: &str, stack: &Stack) -> Result<String, String> {
        let mut out = String::new();
        let mut rest = text;
        while let Some(open) = rest.find("{{") {
            out.push_str(&rest[..open]);
            let Some(close) = rest[open + 2..].find("}}") else {
                out.push_str(&rest[open..]);
                rest = "";
                break;
            };
            let inner = &rest[open + 2..open + 2 + close];
            if let Some(references) = inner.strip_prefix('=') {
                let mut copied = String::new();
                for reference in references.split('|') {
                    if let Some(value) = self.value_of(reference, stack)? {
                        copied = said(&value);
                        break;
                    }
                }
                out.push_str(&copied);
            } else if inner.trim_start().starts_with('@') {
                match self.path_of(inner, stack)? {
                    Value::String(path) => out.push_str(&format!("{{{{{path}}}}}")),
                    index => out.push_str(&said(&index)),
                }
            } else {
                out.push_str(&rest[open..open + 2 + close + 2]);
            }
            rest = &rest[open + 2 + close + 2..];
        }
        out.push_str(rest);
        self.grew(out.len() + 2)?;
        Ok(out)
    }

    /// The template `t` made with the data: None where it is dropped.
    fn value(&mut self, t: &Value, stack: &Stack, depth: usize) -> Result<Option<Value>, String> {
        match t {
            Value::String(text) => Ok(Some(Value::String(self.string(text, stack)?))),
            Value::Array(items) => {
                let mut out = Vec::with_capacity(items.len());
                for item in items {
                    match item.get("each").and_then(Value::as_str).filter(|_| item.get("type").is_none()) {
                        Some(each) => {
                            let Value::String(path) = self.path_of(each, stack)? else {
                                return Err(format!("the kind's view's `each` names a place: {each}"));
                            };
                            let count = crate::pin_view::lookup(self.data, &path).and_then(Value::as_array).map_or(0, Vec::len);
                            for i in 0..count {
                                let mut inner = stack.to_vec();
                                inner.push((join(&path, &i.to_string()), i));
                                if let Some(made) = self.value(&item["block"], &inner, depth)? {
                                    out.push(made);
                                }
                            }
                        }
                        None => {
                            if let Some(made) = self.value(item, stack, depth)? {
                                out.push(made);
                            }
                        }
                    }
                }
                Ok(Some(Value::Array(out)))
            }
            Value::Object(form) if form.contains_key("copy") && !form.contains_key("type") => {
                if let Some(value) = self.value_of(form["copy"].as_str().unwrap_or(""), stack)? {
                    self.grew(value.to_string().len())?;
                    return Ok(Some(value));
                }
                match form.get("or") {
                    Some(or) => self.value(or, stack, depth),
                    None => Ok(None),
                }
            }
            Value::Object(form) if form.contains_key("count") && !form.contains_key("type") => {
                let Value::String(path) = self.path_of(form["count"].as_str().unwrap_or(""), stack)? else {
                    return Err("the kind's view counts a place".into());
                };
                let filter = form.get("where").and_then(Value::as_object).and_then(|w| w.iter().next()).and_then(|(k, v)| Some((k.as_str(), v.as_array()?.as_slice())));
                let parts: Vec<&str> = path.split('.').filter(|p| !p.is_empty()).collect();
                Ok(Some(Value::from(self.count(self.data, &parts, filter))))
            }
            Value::Object(form) => {
                // (Kept where the data has something at one of its places, or at none; or,
                // by words, where the value at each place is one of its words, or isn't.)
                for (key, keep_where_met) in [("if", true), ("unless", false)] {
                    let met = match form.get(key) {
                        Some(Value::String(one)) => self.value_of(one, stack)?.is_some(),
                        Some(Value::Array(many)) => {
                            let mut any = false;
                            for reference in many.iter().filter_map(Value::as_str) {
                                if self.value_of(reference, stack)?.is_some() {
                                    any = true;
                                    break;
                                }
                            }
                            any
                        }
                        Some(Value::Object(is)) => {
                            let mut all = true;
                            for (reference, words) in is {
                                let value = self.value_of(reference, stack)?;
                                if !value.is_some_and(|v| words.as_array().is_some_and(|w| w.contains(&v))) {
                                    all = false;
                                    break;
                                }
                            }
                            all
                        }
                        _ => continue,
                    };
                    if met != keep_where_met {
                        return Ok(None);
                    }
                }
                let block = form.contains_key("type");
                if block {
                    self.blocks += 1;
                    if self.blocks > MOST_BLOCKS {
                        return Err(format!("the view this data makes would have more than {MOST_BLOCKS} blocks: fewer items"));
                    }
                    if depth > DEEPEST {
                        return Err(format!("the view this data makes would nest deeper than {DEEPEST}"));
                    }
                }
                let mut out = Map::new();
                for (key, inner) in form {
                    if key == "if" || key == "unless" {
                        continue;
                    }
                    let deeper = if block && key == "children" { depth + 1 } else { depth };
                    if let Some(made) = self.value(inner, stack, deeper)? {
                        self.grew(key.len() + 4)?;
                        out.insert(key.clone(), made);
                    }
                }
                if block
                    && out.get("type").and_then(Value::as_str) == Some("section")
                    && let Some(id) = out.get("id").and_then(Value::as_str)
                {
                    let of = stack.last().map(|(p, _)| p.clone()).unwrap_or_default();
                    if let Some((_, first)) = self.sections.iter().find(|(i, _)| i == id) {
                        return Err(format!("{} and {}: the same id “{id}”", path_said(first), path_said(&of)));
                    }
                    self.sections.push((id.to_owned(), of));
                }
                Ok(Some(Value::Object(out)))
            }
            other => {
                self.grew(8)?;
                Ok(Some(other.clone()))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    /// Each kind's `data` refused, in the words given, naming where.
    fn refused(kind_name: &str, data: Value, words: &str) {
        let got = kind(kind_name).unwrap().expand(&data).expect_err(&format!("{kind_name}: {data} refused"));
        assert_eq!(got, words, "{kind_name}");
    }

    /// A progress's bad data refused, naming the step and what fits. (Faults: a state the
    /// steps don't know drawn as "to do", a misspelt key dropped.)
    #[test]
    fn a_progress_with_bad_data_is_refused_naming_its_key() {
        refused("progress", json!({ "steps": [{ "text": "Build" }, { "text": "Test", "state": "finished" }] }), "steps[1].state: one of todo, doing, done, blocked, skipped, failed");
        refused("progress", json!({ "steps": [{ "text": "Build", "colour": "red" }] }), "steps[0]: “colour” isn't one of its keys (detail, since, state, text, who)");
        refused("progress", json!({ "step": [] }), "the data: “step” isn't one of its keys (note, steps)");
    }

    /// A tracker's: an item's text missing, a group's id that isn't an id, two groups of
    /// one id (their folds would be one).
    #[test]
    fn a_tracker_with_bad_data_is_refused_naming_its_key() {
        refused("tracker", json!({ "groups": [{ "title": "API", "items": [{ "state": "done" }] }] }), "groups[0].items[0]: needs “text”");
        refused("tracker", json!({ "groups": [{ "title": "API", "id": "the api", "items": [] }] }), "groups[0].id: an id: letters, digits, '-', '_' and '.', at most 64 of them");
        refused("tracker", json!({ "groups": [{ "title": "A", "id": "api", "items": [] }, { "title": "B", "id": "api", "items": [] }] }), "groups[0].id and groups[1].id: the same id “api”");
        refused("tracker", json!({ "groups": [{ "title": "A", "id": "g1", "items": [] }, { "title": "B", "items": [] }] }), "groups[0] and groups[1]: the same id “g1”");
    }

    /// A report's: a figure that is a list, a chart's key spelt wrong.
    #[test]
    fn a_report_with_bad_data_is_refused_naming_its_key() {
        refused("report", json!({ "figures": [{ "label": "p95", "value": [120] }] }), "figures[0].value: a text or a number");
        refused("report", json!({ "chart": { "series": [{ "name": "p95", "points": [1, 2] }] } }), "chart.series[0]: “points” isn't one of its keys (hue, name, values)");
        // (A hue is the chart's word for it, never a number it would pass over.)
        refused("report", json!({ "chart": { "series": [{ "name": "p95", "values": [1, 2], "hue": 210 }] } }), "chart.series[0].hue: one of gray, red, green, blue, orange, purple");
    }

    /// A decision's: no choices, a recommendation or an answer that is none of them.
    #[test]
    fn a_decision_with_bad_data_is_refused_naming_its_key() {
        refused("decision", json!({ "questions": [{ "question": "Ship it?", "choices": [] }] }), "questions[0].choices: at least 1");
        refused("decision", json!({ "questions": [{ "question": "Ship it?", "choices": ["Ship", "Wait"], "recommended": "Hold" }] }), "questions[0].recommended: one of its choices (Ship, Wait)");
        refused("decision", json!({ "questions": [{ "question": "Ship it?", "choices": ["Ship", "Wait"], "answer": "Yes" }] }), "questions[0].answer: one of its choices (Ship, Wait)");
    }

    /// A files's: a file with no key.
    #[test]
    fn a_files_with_bad_data_is_refused_naming_its_key() {
        refused("files", json!({ "files": [{ "note": "The log" }] }), "files[0]: needs “key”");
        refused("files", json!({ "files": "report.pdf" }), "files: a list");
    }

    /// A team's: a member with no name, a state that isn't one of its six, one member in two
    /// states (by its id), a state of more than 40. (Faults: a nameless row; a misspelt state
    /// dropped with its members; a member shown working and blocked at once.)
    #[test]
    fn a_team_with_bad_data_is_refused_naming_its_key() {
        refused("team", json!({ "working": [{ "role": "builder" }] }), "working[0]: needs “name”");
        refused("team", json!({ "busy": [{ "name": "sam" }] }), "the data: “busy” isn't one of its keys (blocked, done, idle, note, stopped, waiting, working)");
        refused("team", json!({ "working": [{ "name": "sam", "id": "sam" }], "blocked": [{ "name": "sam", "id": "sam" }] }), "blocked[0].id and working[0].id: the same id “sam”");
        let many: Vec<Value> = (0..41).map(|i| json!({ "name": format!("b-{i}") })).collect();
        refused("team", json!({ "idle": many }), "idle: at most 40");
    }

    /// A team's members stand under their state's section, in its order whatever the data's,
    /// each section titled in the app's words, its count its members', the finished ones
    /// folded, a state with none left out; none at all says so. (Faults: a state's section
    /// listing another's members, or counting them; an empty "Waiting 0"; a section's place
    /// following the data's order.)
    #[test]
    fn a_teams_members_stand_under_their_states_section_counted() {
        let view = kind("team").unwrap().expand(&json!({
            "stopped": [{ "name": "b-api-2" }],
            "working": [{ "name": "sam", "role": "lead", "on": "Release notes", "since": "2026-12-09T08:10:00Z" }, { "name": "ana" }],
            "blocked": [{ "name": "kim", "on": "Waits for the key" }],
            "done": [{ "name": "dana" }],
        }))
        .unwrap();
        let sections: Vec<(String, Value, bool, Vec<String>)> = view["children"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|b| b["type"] == "section")
            .map(|s| {
                let names = s["children"][0]["items"].as_array().unwrap().iter().map(|i| said(&i["text"])).collect();
                (said(&s["title"]), s["count"].clone(), s["collapsed"] == true, names)
            })
            .collect();
        let want = |title: &str, names: &[&str], folded: bool| (title.to_owned(), json!(names.len()), folded, names.iter().map(|n| (*n).to_owned()).collect::<Vec<_>>());
        assert_eq!(sections, [want("Blocked", &["kim"], false), want("Working", &["sam", "ana"], false), want("Done", &["dana"], true), want("Stopped", &["b-api-2"], true)]);
        assert!(view["children"].as_array().unwrap().iter().filter(|b| b["type"] == "section").all(|s| s["words"] == "app"), "a state's name in the app's words");
        let sam = &view["children"][1]["children"][0]["items"][0];
        assert_eq!((said(&sam["who"]), said(&sam["detail"]), said(&sam["state"]), sam["since"].clone()), ("lead".into(), "Release notes".into(), "doing".into(), json!("2026-12-09T08:10:00Z")));
        let none = kind("team").unwrap().expand(&json!({})).unwrap();
        assert_eq!(none["children"].as_array().map(|c| c.iter().map(|b| said(&b["type"])).collect::<Vec<_>>()), Some(vec!["steps".to_owned()]), "no member: {none}");
    }

    /// A plan's bad data refused, naming where. (Faults: a step's state drawn as "to do";
    /// "approved": "yes" taken for an approval the person never gave.)
    #[test]
    fn a_plan_with_bad_data_is_refused_naming_its_key() {
        refused("plan", json!({ "steps": [{ "text": "Add the client", "state": "started" }] }), "steps[0].state: one of todo, doing, done, blocked, skipped, failed");
        refused("plan", json!({ "steps": [], "approved": "yes" }), "approved: true or false");
        refused("plan", json!({ "summary": "Move EU cards" }), "the data: needs “steps”");
    }

    /// An alert's bad data refused, naming where. (Faults: a level the banner doesn't know
    /// drawn as a note; an alert with nothing to say.)
    #[test]
    fn an_alert_with_bad_data_is_refused_naming_its_key() {
        refused("alert", json!({ "level": "error", "title": "Deploy failed" }), "level: one of note, warning, failure, done");
        refused("alert", json!({ "level": "failure" }), "the data: needs “title”");
        refused("alert", json!({ "level": "note", "title": "Deploy", "facts": [{ "key": "Job" }] }), "facts[0]: needs “value”");
    }

    /// A job's bad data refused, naming where. (Faults: a state Stop is offered for that no
    /// job has; Stop with no job named to the agent.)
    #[test]
    fn a_job_with_bad_data_is_refused_naming_its_key() {
        refused("job", json!({ "id": "7f3a2c", "name": "deploy-eu", "state": "paused" }), "state: one of queued, running, stopping, succeeded, failed, cancelled");
        refused("job", json!({ "name": "deploy-eu", "state": "running" }), "the data: needs “id”");
        refused("job", json!({ "id": "7f3a 2c", "name": "deploy-eu", "state": "running" }), "id: an id: letters, digits, '-', '_' and '.', at most 64 of them");
    }

    /// A checklist's bad data refused, naming where. (Faults: a tick that presses no item;
    /// two items one tick.)
    #[test]
    fn a_checklist_with_bad_data_is_refused_naming_its_key() {
        refused("checklist", json!({ "items": [{ "text": "Read the notes" }] }), "items[0]: needs “id”");
        refused("checklist", json!({ "items": [{ "id": "notes", "text": "A" }, { "id": "notes", "text": "B" }] }), "items[0].id and items[1].id: the same id “notes”");
        refused("checklist", json!({ "items": [{ "id": "notes", "text": "A", "done": 1 }] }), "items[0].done: true or false");
    }

    /// A job's view offers Stop, pressing `stop:ID` of the job it shows, only while the job
    /// is queued or running, and says its state in the app's words, one line of them; a
    /// plan offers Approve until it is approved, and says so then. (Faults: a finished job
    /// offering Stop; a stopping one offering it again; an approved plan asking still.)
    #[test]
    fn a_job_offers_stop_only_while_it_can_be_stopped() {
        let job = kind("job").unwrap();
        for state in ["queued", "running", "stopping", "succeeded", "failed", "cancelled"] {
            let view = job.expand(&json!({ "id": "7f3a2c", "name": "deploy-eu", "state": state })).unwrap().to_string();
            let stop = view.contains(r#""action":"stop:7f3a2c""#);
            assert_eq!(stop, ["queued", "running"].contains(&state), "{state}: Stop {stop} in {view}");
            let said = ["Queued", "Running", "Stopping…", "Succeeded", "Failed", "Canceled"].iter().filter(|w| view.contains(&format!(r#""text":"{w}""#))).count();
            assert_eq!(said, 1, "{state}: its state said {said} times in {view}");
        }
        let plan = kind("plan").unwrap();
        for (approved, asking) in [(json!(null), true), (json!(false), true), (json!(true), false)] {
            let view = plan.expand(&json!({ "steps": [{ "text": "Add the client" }], "approved": approved })).unwrap().to_string();
            assert_eq!((view.contains(r#""action":"approve""#), view.contains(r#""text":"Approved""#)), (asking, !asking), "approved {approved}: {view}");
        }
    }

    /// Each kind's example sets as it stands, and makes plain blocks: no form of the
    /// kind's own left, no binding to an item's place unwritten; no button of it is a
    /// default (a choice is recommended in words, never pressed by Enter); and what it
    /// marks as the app's words (`"words": "app"`) is written in its view, never data, and is
    /// in the app's catalog (which `tools/dev/words gather` never fills from a kind: it reads
    /// Rust). (Faults: an example the skill gives that a host refuses; a view that leaves
    /// `each` or `{{@` for the app; a decision's choice made the default; an agent's words
    /// looked up in the app's catalog; a kind's button, or its words once pressed, said in
    /// English in every language.)
    #[test]
    fn each_kinds_example_expands_to_plain_blocks() {
        /// The kind's own forms left in `value`: an object with `each`, `if`, `unless` or
        /// `copy`, or `count` and no `type` (a section's `count` is its own).
        fn forms_left(value: &Value, out: &mut Vec<String>) {
            match value {
                Value::Object(map) => {
                    out.extend(["each", "if", "unless", "copy"].iter().filter(|k| map.contains_key(**k)).map(|k| (*k).to_owned()));
                    if map.contains_key("count") && !map.contains_key("type") {
                        out.push("count".into());
                    }
                    map.values().for_each(|v| forms_left(v, out));
                }
                Value::Array(items) => items.iter().for_each(|v| forms_left(v, out)),
                _ => {}
            }
        }

        /// Every marked text of `block` that isn't a literal (`out`), and those that are.
        fn bound_marks(block: &Value, out: &mut Vec<String>, literals: &mut Vec<String>) {
            match block {
                Value::Object(map) => {
                    // (A button's words once pressed, marked or not: a kind's view is the
                    // host's, so the app says them in the person's language.)
                    if let Some(pressed) = map.get("pressed") {
                        match pressed.as_str() {
                            Some(t) if !t.contains("{{") && !t.trim().is_empty() => literals.push(t.to_owned()),
                            _ => out.push(format!("pressed: {pressed}")),
                        }
                    }
                    if map.get("words").and_then(Value::as_str) == Some("app") {
                        let kind = map.get("type").and_then(Value::as_str).unwrap_or_default();
                        let facts = kind == "facts";
                        let keys = map.get("rows").and_then(Value::as_array).filter(|_| facts).map(|rows| rows.iter().map(|r| r.get("key").unwrap_or(&Value::Null)).collect::<Vec<_>>());
                        let titles = map.get("columns").and_then(Value::as_array).filter(|_| kind == "grid").map(|cols| cols.iter().filter_map(|c| c.get("title")).collect::<Vec<_>>());
                        if facts && map.get("rows").is_some_and(|r| !r.is_array()) {
                            out.push(format!("rows bound: {}", map["rows"]));
                        }
                        // (A text's or heading's words, a control's or time's or command's
                        // label, a field's placeholder, and a list's items, each its text.)
                        let own = ["text", "label", "placeholder"].iter().filter_map(|k| map.get(*k));
                        let items = map.get("items").filter(|_| kind == "list");
                        if items.is_some_and(|i| !i.is_array()) {
                            out.push(format!("items bound: {}", map["items"]));
                        }
                        let items = items.and_then(Value::as_array).into_iter().flatten().map(|i| i.get("text").unwrap_or(i));
                        for text in map.get("title").filter(|_| kind == "section").into_iter().chain(keys.into_iter().flatten()).chain(titles.into_iter().flatten()).chain(own).chain(items) {
                            match text.as_str() {
                                // (No words, no word: a column with no title.)
                                Some(t) if t.trim().is_empty() => {}
                                Some(t) if !t.contains("{{") => literals.push(t.to_owned()),
                                _ => out.push(text.to_string()),
                            }
                        }
                    }
                    map.values().for_each(|v| bound_marks(v, out, literals));
                }
                Value::Array(items) => items.iter().for_each(|v| bound_marks(v, out, literals)),
                _ => {}
            }
        }
        let catalog: std::collections::HashSet<&str> = include_str!("../../../data/words/en.txt").lines().collect();
        for k in all() {
            let view = k.expand(&k.example()).unwrap_or_else(|e| panic!("{}'s example: {e}", k.name));
            let text = view.to_string();
            for form in ["{{@", "{{="] {
                assert!(!text.contains(form), "{}: {form} left in {text}", k.name);
            }
            let mut forms = Vec::new();
            forms_left(&view, &mut forms);
            assert!(forms.is_empty(), "{}: {forms:?} left in {text}", k.name);
            assert!(k.version() >= 1 && !k.about().is_empty(), "{}", k.name);
            assert!(!text.contains("\"default\""), "{}: a default button in {text}", k.name);
            let (mut bound, mut literals) = (Vec::new(), Vec::new());
            bound_marks(&k.file(k.view_json, "view.json"), &mut bound, &mut literals);
            assert!(bound.is_empty(), "{}: the app's words bound to data: {bound:?}", k.name);
            let missing: Vec<&String> = literals.iter().filter(|w| !catalog.contains(w.as_str())).collect();
            assert!(missing.is_empty(), "{}: its own words not in data/words/en.txt: {missing:?}", k.name);
        }
    }

    /// Data at a pin's most bytes, made to expand the most it can, is refused at the
    /// bounds as the expansion goes: when it refuses, it has made one block past the most
    /// and copied no more than a pin's bytes (it runs under the project's pin writes). Its
    /// time is said, not judged: on a busy computer the clock says nothing of the work.
    /// (Fault: a view built past its bounds, a whole 256 KiB copied many times over,
    /// before it is refused.)
    #[test]
    fn the_most_data_expanding_the_most_is_refused_at_the_bounds_quickly() {
        // (Eight choices a question, its most, each a button; questions until the data is
        // at its most.)
        let choices: Vec<String> = (0..8).map(|i| format!("Choice number {i} of this question")).collect();
        let mut questions = Vec::new();
        while serde_json::to_vec(&json!({ "questions": questions })).unwrap().len() < crate::PIN_MAX_BYTES - 2048 {
            questions.push(json!({ "question": "Which way does the release go, and who signs it off?", "why": "w".repeat(200), "choices": choices }));
        }
        let data = json!({ "questions": questions });
        let started = std::time::Instant::now();
        let (got, blocks, bytes) = kind("decision").unwrap().expanded(&data);
        let took = started.elapsed();
        assert!(got.as_ref().is_err_and(|e| e.contains("more than")), "{got:?}");
        assert!(blocks <= MOST_BLOCKS + 1 && bytes <= crate::PIN_MAX_BYTES, "refused only after {blocks} blocks and {bytes} bytes");
        println!(
            "{} questions, {} KiB: refused after {blocks} blocks and {} KiB copied, in {took:?}: {}",
            questions.len(),
            serde_json::to_vec(&data).unwrap().len() / 1024,
            bytes / 1024,
            got.unwrap_err()
        );
        // (The form by words, as a job's Stop and state are kept, under the same counts: an
        // item it drops makes no block, the ones it keeps are counted and refused one past
        // the most.)
        let view = json!({ "type": "column", "children": [{ "each": "items", "block": { "if": { "@.state": ["on"] }, "type": "text", "text": "{{@.text}}" } }] });
        let items = |on: fn(usize) -> bool| json!({ "items": (0..5000).map(|i| json!({ "state": if on(i) { "on" } else { "off" }, "text": format!("Item {i}") })).collect::<Vec<_>>() });
        let half = items(|i| i % 2 == 0);
        let mut expander = Expander { data: &half, blocks: 0, bytes: 0, sections: Vec::new() };
        let got = expander.value(&view, &[], 0);
        assert!(got.as_ref().is_err_and(|e| e.contains("more than")), "{got:?}");
        assert!(expander.blocks <= MOST_BLOCKS + 1 && expander.bytes <= crate::PIN_MAX_BYTES, "by words: refused only after {} blocks and {} bytes", expander.blocks, expander.bytes);
        let none = items(|_| false);
        let mut expander = Expander { data: &none, blocks: 0, bytes: 0, sections: Vec::new() };
        assert!(expander.value(&view, &[], 0).is_ok() && expander.blocks == 1, "by words: {} blocks of items it dropped", expander.blocks);
    }
}
