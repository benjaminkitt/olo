//! A pin's view read with its data, as every app draws it and as the daemon says what was
//! cut of it: the binding of a view's strings to the data (`{{path}}`), and the caps each
//! block keeps (how many of a list's items, how long a text or a label, what doesn't show
//! as itself). One copy, so the app's drawing and the daemon's words agree
//! ([`cut_by_caps`]: `PinLooked::caps`, said with or without an app connected).

use std::collections::HashSet;

use serde_json::Value;

pub mod controls;
pub mod links;
pub mod moved;
pub mod outline;

/// How deep a view's blocks may nest, and how many a pin may have: a view from an agent
/// is drawn whatever it is.
pub const DEEPEST: usize = 12;
pub const MOST_BLOCKS: usize = 400;
/// The most items a `list` shows: the rest are said ("and 14 more").
pub const MOST_LIST_ITEMS: usize = 60;
/// The most characters a `text` shows, and a label, a heading, a list item's text or
/// detail, a stat's figure: the rest cut, with "…".
pub const MOST_TEXT: usize = 4000;
pub const MOST_LABEL: usize = 200;
pub const MOST_ITEM: usize = 500;
/// The most points a chart's series has: the rest aren't drawn.
pub const MOST_POINTS: usize = 1000;
/// The most rows a `facts` block shows: the rest are said ("and 14 more").
pub const MOST_FACTS: usize = 50;
/// The most rows of a `table` drawn, and looked through by Find.
pub const MOST_TABLE_ROWS: usize = 500;
/// The most lines of a `command` drawn (one longer isn't offered to copy).
pub const COMMAND_LINES: usize = 500;
/// The most rows of a `grid` drawn, the most of its columns, and the most blocks of one of
/// its cells.
pub const GRID_ROWS: usize = 50;
pub const GRID_COLUMNS: usize = 8;
pub const CELL_BLOCKS: usize = 8;
/// The most `section` folds a pin keeps (`PinInfo::folds`, by the sections' ids): a fold
/// past them is refused in words.
pub const MOST_SECTION_FOLDS: usize = 64;

/// Whether `id` is an id a pin's block may have (a `section`'s, a field's): letters,
/// digits, '-', '_' and '.', at most 64 of them, as a pin's name is.
pub fn is_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 64 && id.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

/// The id a person folds `block` by, where it is a section they can fold: one with no id has
/// no latch, and is always open.
pub fn section_fold(block: &Value) -> Option<&str> {
    if kind_of(block) != "section" {
        return None;
    }
    block.get("id").and_then(Value::as_str).filter(|id| is_id(id))
}

/// Whether `section` starts folded, as it says itself (`"collapsed": true`). There is no more
/// to say of one in a grid's cell: a block of one id is in every row, so what a pin keeps by
/// that id is of a section elsewhere in its view.
pub fn starts_folded(section: &Value) -> bool {
    section.get("collapsed").and_then(Value::as_bool).unwrap_or(false)
}

/// The most blocks read of all a pin's folded sections: a view of a few KiB could hold a
/// million, each section a grid of the same rows.
const MOST_FOLDED_BLOCKS: usize = 10 * MOST_BLOCKS;

/// A pin's blocks counted as every app draws them (to [`MOST_BLOCKS`], [`DEEPEST`]). A folded
/// section is one block, so what stands after it is drawn. What is in it is counted from
/// there too, as it is drawn once the section is opened.
struct Blocks {
    count: usize,
    /// The folded sections around the block counted, and how many more blocks are read in such.
    within: usize,
    left: usize,
}

impl Blocks {
    /// None counted but the `before` drawn before them, `left` more to read in folded sections.
    fn after(before: usize, left: usize) -> Blocks {
        Blocks { count: before, within: 0, left }
    }

    /// One more block, `depth` deep: whether it is drawn.
    fn one(&mut self, depth: usize) -> bool {
        self.count += 1;
        if self.within > 0 {
            if self.left == 0 {
                return false;
            }
            self.left -= 1;
        }
        depth <= DEEPEST && self.count <= MOST_BLOCKS
    }

    /// What the block just counted holds is counted next, a section with an id `folded` or
    /// not: what to give to [`Self::leave`] after it.
    fn enter(&mut self, folded: bool) -> Option<usize> {
        folded.then(|| {
            self.within += 1;
            self.count
        })
    }

    fn leave(&mut self, folded: Option<usize>) {
        if let Some(count) = folded {
            self.count = count;
            self.within -= 1;
        }
    }
}

/// The ids of what of a view folds, as it is drawn (to [`MOST_BLOCKS`], [`DEEPEST`]), its
/// other sections folded or open: its `section` blocks, and its `list` and `steps` blocks
/// that fold themselves (`show`). What a fold may name. Literal ids alone, never read from
/// the data, so a fold stays with its block as the data changes. (A daemon older than
/// [`crate::PINS_LIST_FOLDS`] keeps sections' alone.)
pub fn section_ids(view: &Value) -> Vec<String> {
    fn walk<'a>(block: &'a Value, depth: usize, n: &mut usize, known: &mut HashSet<&'a str>, ids: &mut Vec<String>) {
        if depth > DEEPEST || *n >= MOST_BLOCKS {
            return;
        }
        *n += 1;
        if (kind_of(block) == "section" || (matches!(kind_of(block), "list" | "steps") && shows(block).is_some()))
            && let Some(id) = block.get("id").and_then(Value::as_str).filter(|id| is_id(id) && !id.contains("{{"))
            && known.insert(id)
        {
            ids.push(id.to_owned());
        }
        let at = *n;
        for child in block.get("children").and_then(Value::as_array).into_iter().flatten() {
            walk(child, depth + 1, n, known, ids);
        }
        // (What stands after a section is drawn while the section is folded.)
        if section_fold(block).is_some() {
            *n = at;
        }
    }
    let mut ids = Vec::new();
    walk(view, 0, &mut 0, &mut HashSet::new(), &mut ids);
    ids
}

/// The way to what a link to `#id` goes to in `view`: the sections around it, the outermost
/// first, and last the section, or the list or steps, of that id. None where it has none.
pub fn way_to<'a>(view: &'a Value, id: &str) -> Vec<&'a Value> {
    fn walk<'a>(block: &'a Value, id: &str, way: &mut Vec<&'a Value>) -> bool {
        if way.len() > DEEPEST {
            return false;
        }
        way.push(block);
        let found = (matches!(kind_of(block), "section" | "list" | "steps") && block.get("id").and_then(Value::as_str) == Some(id))
            || block.get("children").and_then(Value::as_array).into_iter().flatten().any(|child| walk(child, id, way));
        if !found {
            way.pop();
        }
        found
    }
    let mut way = Vec::new();
    walk(view, id, &mut way);
    way.retain(|block| !matches!(kind_of(block), "column" | "row"));
    way
}

/// The `section` block of `view` whose id is `id`, where it has one.
pub fn section_of<'a>(view: &'a Value, id: &str) -> Option<&'a Value> {
    fn walk<'a>(block: &'a Value, id: &str, depth: usize) -> Option<&'a Value> {
        if depth > DEEPEST {
            return None;
        }
        if kind_of(block) == "section" && block.get("id").and_then(Value::as_str) == Some(id) {
            return Some(block);
        }
        block.get("children").and_then(Value::as_array).into_iter().flatten().find_map(|child| walk(child, id, depth + 1))
    }
    walk(view, id, 0)
}

/// A block's items (`list`'s, `steps`'): a list, or one value as a list of one, or none.
pub fn items_of(block: &Value, data: Option<&Value>, key: &str) -> Vec<Value> {
    match prop(block, data, key) {
        Value::Array(items) => items,
        Value::Null => Vec::new(),
        other => vec![other],
    }
}

/// A `facts` block's rows, each its key and its value in words: a list of `{key, value}`
/// in its own order, or an object, its keys in alphabetical order (the host keeps no
/// other: its JSON's objects are sorted).
pub fn facts_of(block: &Value, data: Option<&Value>) -> Vec<(String, String)> {
    match prop(block, data, "rows") {
        Value::Array(rows) => rows
            .iter()
            .map(|row| match row {
                Value::Object(map) => (map.get("key").map(said).unwrap_or_default(), map.get("value").map(said).unwrap_or_default()),
                Value::Array(pair) => (pair.first().map(said).unwrap_or_default(), pair.get(1).map(said).unwrap_or_default()),
                other => (String::new(), said(other)),
            })
            .collect(),
        Value::Object(map) => {
            let mut rows: Vec<(String, String)> = map.iter().map(|(k, v)| (k.clone(), said(v))).collect();
            rows.sort_by(|a, b| a.0.cmp(&b.0));
            rows
        }
        _ => Vec::new(),
    }
}

/// The value at `path` of `data` ("sprint.days.0": keys, and places in lists).
pub fn lookup<'a>(data: &'a Value, path: &str) -> Option<&'a Value> {
    path.split('.').map(str::trim).filter(|key| !key.is_empty()).try_fold(data, |at, key| match at {
        Value::Object(map) => map.get(key),
        Value::Array(list) => key.parse::<usize>().ok().and_then(|i| list.get(i)),
        _ => None,
    })
}

/// A value as a pin writes it: text as it is, a whole number without its ".0".
pub fn said(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::String(text) => text.clone(),
        Value::Number(n) => match n.as_f64() {
            Some(v) if v.fract() == 0.0 && v.abs() < 1e15 => format!("{v:.0}"),
            Some(v) => format!("{}", (v * 100.0).round() / 100.0),
            None => n.to_string(),
        },
        Value::Bool(yes) => if *yes { "yes" } else { "no" }.into(),
        other => other.to_string(),
    }
}

/// The path that `text` is, alone: `{{path}}`.
fn path_alone(text: &str) -> Option<&str> {
    text.trim().strip_prefix("{{")?.strip_suffix("}}").filter(|path| !path.contains("{{"))
}

/// What a string of the view means, with `data`: `{{path}}` alone is the value there (a
/// list stays a list); among other words each `{{path}}` is that value's text. What a
/// path doesn't find is nothing.
pub fn bound(data: &Value, text: &str) -> Value {
    if let Some(path) = path_alone(text) {
        return lookup(data, path).cloned().unwrap_or(Value::Null);
    }
    let mut out = String::new();
    let mut rest = text;
    while let Some(open) = rest.find("{{") {
        out.push_str(&rest[..open]);
        match rest[open + 2..].find("}}") {
            Some(close) => {
                out.push_str(&lookup(data, &rest[open + 2..open + 2 + close]).map(said).unwrap_or_default());
                rest = &rest[open + 2 + close + 2..];
            }
            None => {
                out.push_str(&rest[open..]);
                rest = "";
            }
        }
    }
    out.push_str(rest);
    Value::String(out)
}

/// A value, with the data read into it where it is a string of the view (`data`); as it
/// is where it came out of the data (none).
pub fn bound_value(data: Option<&Value>, value: &Value) -> Value {
    match (value, data) {
        (Value::String(text), Some(data)) => bound(data, text),
        (other, _) => other.clone(),
    }
}

/// A block's property, as [`bound_value`] reads it.
pub fn prop(block: &Value, data: Option<&Value>, key: &str) -> Value {
    block.get(key).map_or(Value::Null, |value| bound_value(data, value))
}

pub fn prop_text(block: &Value, data: Option<&Value>, key: &str) -> String {
    said(&prop(block, data, key))
}

pub fn prop_number(block: &Value, data: Option<&Value>, key: &str) -> Option<f64> {
    match prop(block, data, key) {
        Value::Number(n) => n.as_f64(),
        Value::String(text) => text.trim().parse().ok(),
        _ => None,
    }
}

pub fn prop_flag(block: &Value, key: &str) -> bool {
    block.get(key).and_then(Value::as_bool).unwrap_or(false)
}

/// Whether `c` doesn't show as what it is: [`crate::files::hidden`]'s (a control, a mark
/// that turns text's direction, a space of no width), and a line or paragraph separator,
/// the Arabic letter mark and a tag (U+E0000–U+E007F), which no font draws.
pub fn unseen(c: char) -> bool {
    crate::files::hidden(c) || matches!(c, '\u{2028}' | '\u{2029}' | '\u{061c}' | '\u{e0000}'..='\u{e007f}')
}

/// Whether `child`, a block of a `column` or a `row`, is left out of it, as every app draws
/// it: a heading with no words.
pub fn left_out(child: &Value, data: Option<&Value>) -> bool {
    kind_of(child) == "heading" && prop_text(child, data, "text").trim().is_empty()
}

/// Whether a grid's cell has nothing in it, bound to `data`: null, words that come to
/// nothing, a cell of words (`{"text": …}`, no `type`) without them, or a list of such. A
/// grid too narrow for its columns leaves it out, with its column's title.
pub fn blank_cell(data: Option<&Value>, cell: &Value) -> bool {
    match cell {
        Value::Null => true,
        Value::String(_) => said(&bound_value(data, cell)).trim().is_empty(),
        Value::Array(cells) => cells.iter().all(|c| blank_cell(data, c)),
        Value::Object(map) if !map.contains_key("type") => map.get("text").is_none_or(|text| blank_cell(data, text)),
        _ => false,
    }
}

/// A command's lines that are drawn, less the empty ones at its end, and how many more it has
/// than [`COMMAND_LINES`]. (By "\n" alone: a carriage return is one of the characters that
/// don't show.)
pub fn command_lines(command: &str) -> (Vec<&str>, usize) {
    let mut lines: Vec<&str> = command.split('\n').collect();
    while lines.len() > 1 && lines.last() == Some(&"") {
        lines.pop();
    }
    let more = lines.len().saturating_sub(COMMAND_LINES);
    lines.truncate(COMMAND_LINES);
    (lines, more)
}

/// A command's line as it is drawn: a tab to the next eighth column, and each character
/// that doesn't show ([`unseen`]) as itself, "<U+202E>".
pub fn command_line(line: &str) -> String {
    let mut out = String::new();
    let mut column = 0;
    for c in line.chars() {
        if c == '\t' {
            let to = (column / 8 + 1) * 8;
            out.extend(std::iter::repeat_n(' ', to - column));
            column = to;
        } else if unseen(c) {
            let mark = format!("<U+{:04X}>", u32::from(c));
            column += mark.chars().count();
            out.push_str(&mark);
        } else {
            out.push(c);
            column += 1;
        }
    }
    out
}

/// Words as a block shows them: what doesn't show as itself ([`unseen`]) taken out (a
/// line's end and a tab kept where `lines`), then cut to `most` characters with "…".
/// Also how many were taken out, and how many cut.
pub fn shown(text: &str, most: usize, lines: bool) -> (String, usize, usize) {
    let mut out = String::with_capacity(text.len().min(most * 4));
    let (mut hidden, mut count, mut cut) = (0usize, 0usize, 0usize);
    for c in text.chars() {
        if unseen(c) && !(lines && matches!(c, '\n' | '\t')) {
            hidden += 1;
            continue;
        }
        if count < most {
            out.push(c);
            count += 1;
        } else {
            cut += 1;
        }
    }
    if cut > 0 {
        out.pop();
        out.push('…');
        cut += 1;
    }
    (out, hidden, cut)
}

/// The blocks a view has, counted as the app draws them (to [`MOST_BLOCKS`], [`DEEPEST`]):
/// what places a pin in a column, the same whether it is folded or open.
pub fn blocks_in(view: &Value) -> usize {
    fn count(block: &Value, depth: usize, n: &mut usize) {
        if depth > DEEPEST || *n >= MOST_BLOCKS {
            return;
        }
        *n += 1;
        for child in block.get("children").and_then(Value::as_array).into_iter().flatten() {
            count(child, depth + 1, n);
        }
    }
    let mut n = 0;
    count(view, 0, &mut n);
    n
}

/// What of a pin every app leaves out by its caps, each in words: a list's items past
/// [`MOST_LIST_ITEMS`], text past its most, what doesn't show as itself (a control, a mark
/// that turns text's direction), blocks past [`MOST_BLOCKS`] or nested past [`DEEPEST`].
/// What a layout cuts (a width too narrow) is the app's to say, as it draws it.
pub fn cut_by_caps(view: &Value, data: &Value) -> Vec<String> {
    let mut said = Vec::new();
    let mut count = 0usize;
    walk(view, Some(data), 0, &mut count, &mut said);
    said
}

fn kind_of(block: &Value) -> &str {
    block.get("type").and_then(Value::as_str).unwrap_or("")
}

/// A block's name in words: its type, and its label or text where it has one ("stat
/// “Velocity”"); else its place among the pin's blocks ("row 4").
pub fn named(block: &Value, data: Option<&Value>, at: usize) -> String {
    let kind = kind_of(block);
    let label = ["label", "text", "title"].iter().map(|k| prop_text(block, data, k)).find(|t| !t.is_empty()).map(|t| shown(&t, 40, false).0);
    match label {
        Some(label) => format!("{kind} “{label}”"),
        None => format!("{kind} {at}"),
    }
}

fn walk(block: &Value, data: Option<&Value>, depth: usize, count: &mut usize, said: &mut Vec<String>) {
    *count += 1;
    if depth > DEEPEST || *count > MOST_BLOCKS {
        if *count == MOST_BLOCKS + 1 || depth == DEEPEST + 1 {
            said.push(format!("blocks past {MOST_BLOCKS}, or nested deeper than {DEEPEST}, aren’t drawn: the pin says “The rest of this pin is too deep or too long to draw.”"));
        }
        return;
    }
    let at = *count;
    // (Words that may hold links are counted as they show, a link's words in place of its
    // markup.)
    let linking = |key: &str| matches!((kind_of(block), key), ("text" | "heading", "text") | ("callout", "title" | "text"));
    let text = |key: &str, most: usize, lines: bool, said: &mut Vec<String>| {
        let words = prop_text(block, data, key);
        let (hidden, cut) = counts(&words, most, lines, linking(key));
        if hidden > 0 {
            let which = if hidden == 1 { "1 character that doesn’t show as itself".to_owned() } else { format!("{hidden} characters that don’t show as themselves") };
            said.push(format!("{}: {which} (a control, a mark that turns text’s direction) taken out of its {key}", named(block, data, at)));
        }
        if cut > 0 {
            said.push(format!("{}: its {key} is {} characters, cut at {most}", named(block, data, at), most + cut - 1));
        }
    };
    let some = |n: usize, one: &str, many: &str| if n == 1 { one.to_owned() } else { many.replace("{n}", &n.to_string()) };
    // (Words of a block's items or rows, each cut at `most`: how many had characters taken
    // out, how many were cut, said once for the block.)
    let words_said = |words: &mut dyn Iterator<Item = (String, usize, bool)>, of: &str, said: &mut Vec<String>| {
        let (mut hidden, mut cut) = (0usize, 0usize);
        for (w, most, linking) in words {
            let (h, c) = counts(&w, most, false, linking);
            hidden += h;
            cut += usize::from(c > 0);
        }
        if hidden > 0 {
            said.push(format!("{}: {} taken out of its {of}", named(block, data, at), some(hidden, "1 character that doesn’t show as itself", "{n} characters that don’t show as themselves")));
        }
        if cut > 0 {
            said.push(format!("{}: {cut} of its {of}’ words are longer than they show, and cut", named(block, data, at)));
        }
    };
    match kind_of(block) {
        "column" | "row" | "section" => {
            if kind_of(block) == "section" {
                text("title", MOST_LABEL, false, said);
                text("count", MOST_LABEL, false, said);
            }
            for child in block.get("children").and_then(Value::as_array).into_iter().flatten() {
                walk(child, data, depth + 1, count, said);
            }
        }
        "callout" => {
            text("title", MOST_LABEL, false, said);
            text("text", MOST_TEXT, true, said);
        }
        "time" => text("label", MOST_LABEL, false, said),
        "steps" => {
            let items = items_of(block, data, "items");
            if items.len() > MOST_LIST_ITEMS {
                said.push(format!("{}: {} steps, the first {MOST_LIST_ITEMS} shown (and “and {} more” under them)", named(block, data, at), items.len(), items.len() - MOST_LIST_ITEMS));
            }
            let mut words = items.iter().take(MOST_LIST_ITEMS).flat_map(|item| match item {
                Value::Object(map) => ["text", "detail", "who"].iter().map(|k| (map.get(*k).map(said_of).unwrap_or_default(), if *k == "who" { MOST_LABEL } else { MOST_ITEM }, *k != "who")).collect::<Vec<_>>(),
                other => vec![(said_of(other), MOST_ITEM, true)],
            });
            words_said(&mut words, "steps", said);
        }
        "facts" => {
            let rows = facts_of(block, data);
            if rows.len() > MOST_FACTS {
                said.push(format!("{}: {} rows, the first {MOST_FACTS} shown (and “and {} more” under them)", named(block, data, at), rows.len(), rows.len() - MOST_FACTS));
            }
            let mut words = rows.into_iter().take(MOST_FACTS).flat_map(|(k, v)| [(k, MOST_LABEL, false), (v, MOST_ITEM, true)]);
            words_said(&mut words, "rows", said);
        }
        "heading" => text("text", MOST_LABEL, false, said),
        "text" => text("text", MOST_TEXT, true, said),
        "stat" => {
            text("label", MOST_LABEL, false, said);
            text("value", MOST_LABEL, false, said);
        }
        "progress" | "field" | "checkbox" | "select" | "button" | "attach" => text("label", MOST_LABEL, false, said),
        // (An item ticked: its words as a list's item's, its detail under them.)
        "tick" => {
            text("label", MOST_ITEM, false, said);
            text("detail", MOST_ITEM, false, said);
        }
        "list" => {
            let items = match prop(block, data, "items") {
                Value::Array(items) => items,
                Value::Null => Vec::new(),
                other => vec![other],
            };
            if items.len() > MOST_LIST_ITEMS {
                said.push(format!("{}: {} items, the first {MOST_LIST_ITEMS} shown (and “and {} more” under them)", named(block, data, at), items.len(), items.len() - MOST_LIST_ITEMS));
            }
            let (mut hidden, mut cut) = (0usize, 0usize);
            for item in items.iter().take(MOST_LIST_ITEMS) {
                for words in match item {
                    Value::Object(map) => vec![map.get("text").map(said_of).unwrap_or_default(), map.get("detail").map(said_of).unwrap_or_default()],
                    other => vec![said_of(other)],
                } {
                    let (h, c) = counts(&words, MOST_ITEM, false, true);
                    hidden += h;
                    cut += usize::from(c > 0);
                }
            }
            if hidden > 0 {
                let which = if hidden == 1 { "1 character that doesn’t show as itself".to_owned() } else { format!("{hidden} characters that don’t show as themselves") };
                said.push(format!("{}: {which} taken out of its items", named(block, data, at)));
            }
            if cut > 0 {
                said.push(format!("{}: {cut} of its items’ words are longer than {MOST_ITEM} characters, and cut there", named(block, data, at)));
            }
        }
        "chart" => {
            for one in block.get("series").and_then(Value::as_array).into_iter().flatten() {
                if let Value::Array(values) = prop(one, data, "values")
                    && values.len() > MOST_POINTS
                {
                    said.push(format!("{}: series “{}” has {} points, the first {MOST_POINTS} drawn", named(block, data, at), shown(&prop_text(one, data, "name"), 40, false).0, values.len()));
                }
            }
        }
        _ => {}
    }
}

fn said_of(value: &Value) -> String {
    said(value)
}

/// How many characters of `words` are taken out, and how many cut, as they show: where they
/// may hold links (`linking`), each link's words in place of its markup.
fn counts(words: &str, most: usize, lines: bool, linking: bool) -> (usize, usize) {
    if linking && links::may_link(words) {
        let mut budget = usize::MAX;
        let found = links::linked(words, most, lines, &mut budget, &links::anywhere);
        (found.hidden, found.cut)
    } else {
        let (_, hidden, cut) = shown(words, most, lines);
        (hidden, cut)
    }
}

/// What an `attach` block is called where its view gives it no `id`.
pub const ATTACH_ID: &str = "attach";

/// A pin's `attach` block (ARMADA-HOST-3 C: "if an agent wants something from me, like a
/// screenshot, it can add a button for me to attach that"), as every app and the daemon
/// read it: files a person sends its owner with a press of the pin. Read from the view as
/// it is, never from its data, so the daemon checks a press against what the person saw.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AttachBlock {
    /// Its id ([`ATTACH_ID`] unless the view says), a key as a picture's is
    /// ([`crate::pin_picture_key_ok`]): what the daemon's line names it by, never its label.
    pub id: String,
    /// How many files it takes: 1 unless the view says, [`crate::files::MESSAGE_FILES_MAX`]
    /// at most.
    pub most: usize,
    /// It asks for pictures (`"kind": "pictures"`): the app's file panel shows them first.
    /// The daemon decodes nothing.
    pub pictures: bool,
}

impl AttachBlock {
    /// Block `block` read, where it is an `attach` block.
    pub fn of(block: &Value) -> Option<AttachBlock> {
        if kind_of(block) != "attach" {
            return None;
        }
        let id = block.get("id").and_then(Value::as_str).unwrap_or(ATTACH_ID).to_owned();
        let most = block.get("most").and_then(Value::as_u64).map_or(1, |most| usize::try_from(most).unwrap_or(usize::MAX).clamp(1, crate::files::MESSAGE_FILES_MAX));
        let pictures = block.get("kind").and_then(Value::as_str) == Some("pictures");
        Some(AttachBlock { id, most, pictures })
    }
}

/// Attachments a view can show without any data bindings.
pub fn attach_blocks(view: &Value) -> Vec<AttachBlock> {
    attachments(view, None)
}

/// Attachment controls a pin can show. Rows in the data take up room
/// in a grid but never supply attachment IDs or limits.
pub fn pin_attach_blocks(pin: &crate::PinInfo) -> Vec<AttachBlock> {
    attachments(&pin.view, Some(&pin.data))
}

fn attachments(view: &Value, data: Option<&Value>) -> Vec<AttachBlock> {
    let mut out = Vec::new();
    controls::possible(view, data, &mut |block, _, _, grid| {
        if !grid && let Some(attach) = AttachBlock::of(block) {
            out.push(attach);
        }
    });
    out
}

/// The values in one answer share a JSON object. Selects can present
/// different options for one choice, and checkboxes can share a flag.
/// Text fields need distinct IDs. A grid press supplies `row` itself.
pub fn answer_ids_wrong(pin: &crate::PinInfo) -> Option<String> {
    let mut kinds = std::collections::HashMap::new();
    let mut error = None;
    controls::possible(&pin.view, Some(&pin.data), &mut |block, _, _, _| {
        let kind = match kind_of(block) {
            "field" => "field",
            "select" => "select",
            "checkbox" => "checkbox",
            _ => return,
        };
        if error.is_some() {
            return;
        }
        let id = block.get("id").and_then(Value::as_str).unwrap_or(kind);
        if id == "row" {
            error = Some("A grid button sends its row as “row”. Give the control another id.".into());
        } else if let Some(before) = kinds.insert(id.to_owned(), kind)
            && (before != kind || kind == "field")
        {
            error = Some(format!("Two controls would send “{}”. Give each a different id.", shown(id, 64, false).0));
        }
    });
    error
}

/// Why a view can't be set, in words, where its `attach` blocks are named wrong: an id
/// that isn't a key (the daemon's own line names a block by it, where a view's free words
/// could speak for the daemon), or two blocks named alike.
pub fn attach_ids_wrong(view: &Value) -> Option<String> {
    let mut named: Vec<&str> = Vec::new();
    let mut wrong = None;
    fn walk<'a>(block: &'a Value, named: &mut Vec<&'a str>, wrong: &mut Option<String>) {
        if wrong.is_some() {
            return;
        }
        if kind_of(block) == "attach" {
            let id = match block.get("id") {
                None => ATTACH_ID,
                Some(Value::String(id)) if crate::pin_picture_key_ok(id) => id.as_str(),
                Some(other) => {
                    *wrong = Some(format!("“{}” can’t name an attach block: letters, digits, '-', '_' and '.', at most 64 of them", shown(&said(other), 40, false).0));
                    return;
                }
            };
            if named.contains(&id) {
                *wrong = Some(format!("two attach blocks are named “{id}”: give each an \"id\" of its own"));
                return;
            }
            named.push(id);
        }
        for child in block.get("children").and_then(Value::as_array).into_iter().flatten() {
            walk(child, named, wrong);
        }
    }
    walk(view, &mut named, &mut wrong);
    wrong
}

/// A button's action, as its press sends it: its `action`, else its label as drawn.
pub fn button_action(block: &Value, data: Option<&Value>) -> String {
    match block.get("action").and_then(Value::as_str) {
        Some(action) => action.to_owned(),
        None => shown(&prop_text(block, data, "label"), MOST_LABEL, false).0,
    }
}

/// Return in a field belongs to the buttons immediately following it in
/// the same container. Without such a group only this pin's own default
/// counts. A grid button would answer a particular row on the user's behalf.
pub fn field_actions(pin: &crate::PinInfo) -> std::collections::BTreeMap<String, Option<String>> {
    field_actions_drawn(pin, &|_, _| true, &|_| None, &|_| true)
}

/// Resolve Enter using this window's folds, row receipts and grid layout.
pub fn field_actions_drawn(pin: &crate::PinInfo, folded: links::Folded, pressed: controls::RowPress, grids: controls::GridFolds) -> std::collections::BTreeMap<String, Option<String>> {
    fn children(block: &Value) -> &[Value] {
        block.get("children").and_then(Value::as_array).map_or(&[], Vec::as_slice)
    }

    fn group(after: &[Value]) -> &[Value] {
        if let Some(row) = after.first()
            && kind_of(row) == "row"
            && children(row).iter().all(|b| kind_of(b) == "button")
        {
            return children(row);
        }
        &after[..after.iter().take_while(|b| kind_of(b) == "button").count()]
    }

    fn unique<T>(mut items: impl Iterator<Item = T>) -> Option<T> {
        let first = items.next()?;
        items.next().is_none().then_some(first)
    }

    let mut buttons = std::collections::HashMap::<String, usize>::new();
    let mut defaults = Vec::new();
    let mut fields = Vec::new();
    controls::walk(&pin.view, Some(&pin.data), folded, pressed, grids, &mut |block, after, data, grid| match kind_of(block) {
        "button" if !grid => {
            let action = button_action(block, data);
            if prop_flag(block, "default") {
                defaults.push(action.clone());
            }
            *buttons.entry(action).or_default() += 1;
        }
        "field" => {
            let id = block.get("id").and_then(Value::as_str).unwrap_or("field");
            let following = group(after);
            let chosen = match following {
                [button] => Some(button),
                many => unique(many.iter().filter(|b| prop_flag(b, "default"))),
            };
            fields.push((id.to_owned(), chosen.filter(|_| !grid).map(|b| button_action(b, data)), !grid && following.is_empty()));
        }
        _ => {}
    });
    let default = unique(defaults.into_iter());
    let mut actions = std::collections::BTreeMap::new();
    for (id, button, use_default) in fields {
        // A repeated id or action cannot identify a single drawn control.
        let action = if use_default { default.clone() } else { button };
        actions.entry(id).and_modify(|a| *a = None).or_insert_with(|| action.filter(|a| buttons.get(a) == Some(&1)));
    }
    actions
}

/// The most items a `list` or `steps` block may show before the rest fold (`show`).
pub const MOST_SHOWN: u64 = 59;

/// How many items a `list` or `steps` block shows before the rest fold under a latch: its
/// `show`, a whole number from 1 to [`MOST_SHOWN`]. None: it doesn't fold itself.
pub fn shows(block: &Value) -> Option<usize> {
    block.get("show").and_then(Value::as_u64).filter(|n| (1..=MOST_SHOWN).contains(n)).map(|n| n as usize)
}

/// A `text`, `stat` or `progress` block's tone: `warning` or `error`, else none.
pub fn tone(block: &Value) -> Option<&'static str> {
    match block.get("tone").and_then(Value::as_str)? {
        "warning" => Some("warning"),
        "error" => Some("error"),
        _ => None,
    }
}

/// Everything `oa pin set`, `oa pin data` and `oa pin look` warn a pin's agent of, in this
/// order: its fields with no button for Enter, its properties of a value no app draws, and
/// what of its words looks like a link and isn't one. `pins` are the project's.
pub fn warnings(pin: &crate::PinInfo, pins: &[crate::PinInfo]) -> Vec<String> {
    let mut out = field_warnings(pin);
    out.extend(value_warnings(pin));
    out.extend(links::link_warnings(pin, pins));
    out
}

/// Each property of `pin`'s blocks whose value no app draws, said with its block and what is
/// drawn instead: `show`, `mark`, `tone`, `columns`; and a section's title or detail
/// written as a link, which is shown as written.
pub fn value_warnings(pin: &crate::PinInfo) -> Vec<String> {
    fn walk(block: &Value, data: Option<&Value>, depth: usize, count: &mut usize, out: &mut Vec<String>) {
        *count += 1;
        if depth > DEEPEST || *count > MOST_BLOCKS {
            return;
        }
        let at = *count;
        let quoted = |v: &Value| shown(&said(v), 40, false).0;
        let kind = kind_of(block);
        if let Some(show) = block.get("show")
            && matches!(kind, "list" | "steps")
            && shows(block).is_none()
        {
            out.push(format!("{}: \"show\" is {}; it takes a whole number from 1 to {MOST_SHOWN}, so every item shows", named(block, data, at), quoted(show)));
        }
        if let Some(mark) = block.get("mark")
            && kind == "section"
            && !mark.as_str().is_some_and(|m| outline::MARKS.contains(&m))
        {
            let [most @ .., last] = &outline::MARKS;
            out.push(format!("{}: \"mark\" is “{}”; it takes {} or {last}, so it has no mark", named(block, data, at), quoted(mark), most.join(", ")));
        }
        if let Some(t) = block.get("tone")
            && matches!(kind, "text" | "stat" | "progress")
            && tone(block).is_none()
        {
            out.push(format!("{}: \"tone\" is “{}”; it takes warning or error, so its ink is as usual", named(block, data, at), quoted(t)));
        }
        if let Some(columns) = block.get("columns")
            && kind == "facts"
            && !matches!(columns.as_u64(), Some(1 | 2))
        {
            out.push(format!("{}: \"columns\" is {}; it takes 2, so its rows stand in one column", named(block, data, at), quoted(columns)));
        }
        if kind == "section" {
            for key in ["title", "detail"] {
                let words = prop_text(block, data, key);
                let mut any = usize::MAX;
                if links::may_link(&words) && !links::linked(&words, MOST_LABEL, false, &mut any, &links::anywhere).links.is_empty() {
                    out.push(format!("{}: a link in its {key} is shown as written", named(block, data, at)));
                }
            }
        }
        for child in block.get("children").and_then(Value::as_array).into_iter().flatten() {
            walk(child, data, depth + 1, count, out);
        }
    }
    let mut out = Vec::new();
    walk(&pin.view, Some(&pin.data), 0, &mut 0, &mut out);
    out
}

/// An author can fix an ambiguous view even when no app can draw it.
pub fn field_warnings(pin: &crate::PinInfo) -> Vec<String> {
    field_actions(pin)
        .into_iter()
        .filter(|(_, action)| action.is_none())
        .map(|(id, _)| {
            let id = shown(&id, 64, false).0;
            if pin.kind.as_deref() == Some("plan") {
                format!("field {id}: Enter has no button. Plans require an explicit choice.")
            } else {
                format!("field {id}: Enter has no button; mark one default")
            }
        })
        .collect()
}

/// A `tick` block's action: its own, else `tick:ID`.
pub fn tick_action(block: &Value) -> String {
    match block.get("action").and_then(Value::as_str) {
        Some(action) => action.to_owned(),
        None => format!("tick:{}", block.get("id").and_then(Value::as_str).unwrap_or("tick")),
    }
}

/// What of a view a press on one of its items is about, as every app draws it: the values
/// of its ticks of one action, and each grid's rows (its key, and whether a button of that
/// action is in it), the grids in the order an app numbers them (`PinPress::grid`).
#[derive(Default)]
struct Items {
    ticks: Vec<bool>,
    grids: Vec<Vec<(String, bool)>>,
}

/// `block` and what is in it, read with `data` (none where it came out of the data, whose
/// words are as they are), `depth` deep: as the app draws it, to [`DEEPEST`]; every grid
/// counted as it comes, a folded section's and an empty one's too, those in a grid's cells
/// after it (its first [`GRID_ROWS`] rows, its columns' cells, [`CELL_BLOCKS`] of each).
/// (Not held to [`MOST_BLOCKS`], as the app is: a grid it draws has all before it drawn too,
/// or folded, and the same place here.)
fn items_in(block: &Value, data: Option<&Value>, depth: usize, action: &str, out: &mut Items) {
    if depth > DEEPEST {
        return;
    }
    match kind_of(block) {
        "column" | "row" | "section" => {
            for child in block.get("children").and_then(Value::as_array).into_iter().flatten() {
                items_in(child, data, depth + 1, action, out);
            }
        }
        "tick" if tick_action(block) == action => out.ticks.push(prop(block, data, "value").as_bool().unwrap_or(false)),
        "grid" => {
            let at = out.grids.len();
            out.grids.push(Vec::new());
            let across = block.get("columns").and_then(Value::as_array).map_or(0, |c| c.len().min(GRID_COLUMNS));
            let Value::Array(rows) = prop(block, data, "rows") else { return };
            if across == 0 {
                return;
            }
            let cells_data = if data.is_none() || matches!(block.get("rows"), Some(Value::String(_))) { None } else { data };
            for (i, row) in rows.iter().take(GRID_ROWS).enumerate() {
                let (key, cells) = match row {
                    Value::Object(map) => (map.get("key").map(said).filter(|k| !k.is_empty()).unwrap_or_else(|| i.to_string()), map.get("cells").and_then(Value::as_array).cloned().unwrap_or_default()),
                    Value::Array(cells) => (i.to_string(), cells.clone()),
                    other => (i.to_string(), vec![other.clone()]),
                };
                let has = cells.iter().any(|c| has_button(c, cells_data, action));
                out.grids[at].push((key, has));
                for cell in cells.iter().take(across) {
                    match cell {
                        Value::Array(blocks) => blocks.iter().take(CELL_BLOCKS).for_each(|b| items_in(b, cells_data, depth + 1, action, out)),
                        Value::Object(map) if map.contains_key("type") => items_in(cell, cells_data, depth + 1, action, out),
                        _ => {}
                    }
                }
            }
        }
        _ => {}
    }
}

/// Whether a grid's cell (words, a block, blocks, a column's children), read with `data`,
/// has a button of `action`.
pub fn has_button(cell: &Value, data: Option<&Value>, action: &str) -> bool {
    match cell {
        Value::Array(blocks) => blocks.iter().any(|b| has_button(b, data, action)),
        Value::Object(_) if kind_of(cell) == "button" => button_action(cell, data) == action,
        Value::Object(map) => map.get("children").is_some_and(|c| has_button(c, data, action)),
        _ => false,
    }
}

/// How many grids `block`, `depth` deep, has as the app numbers them: what an app counts of a
/// folded section it doesn't draw, so a grid's place is the same folded or open.
pub fn grids_in(block: &Value, data: Option<&Value>, depth: usize) -> usize {
    let mut out = Items::default();
    items_in(block, data, depth, "", &mut out);
    out.grids.len()
}

/// Whether `press`, on an item of a pin (a tick's, a grid's row's: `PinPress::of_an_item`),
/// shows acted on in the pin's `view` read with its `data`: a tick of its action at the value
/// given, or none of that action left; its grid's row of its key without a button of its
/// action, or no such row (a press of no grid, an older app's: no grid's row of its key with
/// that button). A press on neither never is.
pub fn item_acted(view: &Value, data: &Value, press: &crate::PinPress) -> bool {
    let mut out = Items::default();
    items_in(view, Some(data), 0, &press.action, &mut out);
    if let Some(given) = press.ticked {
        return out.ticks.is_empty() || out.ticks.contains(&given);
    }
    let Some(key) = &press.row else { return false };
    let has = |grid: &Vec<(String, bool)>| grid.iter().find(|(k, _)| k == key).is_some_and(|(_, has)| *has);
    match press.grid {
        Some(at) => !out.grids.get(at as usize).is_some_and(has),
        None => !out.grids.iter().any(has),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// What a view's strings read from the data: a path alone is the value there (so a
    /// list or a number stays one, for a chart or a table), among other words its text,
    /// and a path that finds nothing is nothing (a pin drawn before its data came).
    #[test]
    fn a_views_strings_read_the_data() {
        let data = json!({ "sprint": { "name": "S12", "left": [9, 7, 4.5], "done": 14.0 }, "who": ["ann", "bo"] });
        assert_eq!(bound(&data, "{{sprint.left}}"), json!([9, 7, 4.5]));
        assert_eq!(bound(&data, " {{ sprint.done }} "), json!(14.0));
        assert_eq!(bound(&data, "Sprint {{sprint.name}}: {{sprint.done}} done, {{who.1}} next"), json!("Sprint S12: 14 done, bo next"));
        assert_eq!(bound(&data, "{{sprint.left.2}} left"), json!("4.5 left"));
        assert_eq!(bound(&data, "{{nothing.here}}"), Value::Null);
        assert_eq!(bound(&data, "{{nothing.here}} items, {{unclosed"), json!(" items, {{unclosed"));
    }

    /// What the caps cut is said, and nothing of a pin they leave whole: a list of 74 items,
    /// a text of 5,000 characters with a mark that turns text's direction in it, a stat whose
    /// figure is bound from the data. (The daemon says these to the agent with no app
    /// connected; a wrong count there misleads it about its own pin.)
    #[test]
    fn what_the_caps_cut_is_said_and_nothing_else() {
        let view = json!({ "type": "column", "children": [
            { "type": "list", "title": "Done", "items": "{{done}}" },
            { "type": "text", "text": "{{notes}}" },
            { "type": "stat", "label": "Velocity", "value": "{{v}}" },
        ]});
        let data = json!({ "done": (0..74).map(|n| format!("item {n}")).collect::<Vec<_>>(), "notes": format!("a\u{202e}{}", "x".repeat(5000)), "v": 23 });
        let said = cut_by_caps(&view, &data);
        assert_eq!(said.len(), 3, "{said:#?}");
        assert!(said[0].contains("74 items, the first 60 shown"), "{said:#?}");
        assert!(said[1].contains("1 character that doesn’t show as itself"), "{said:#?}");
        assert!(said[2].contains("is 5001 characters, cut at 4000"), "{said:#?}");
        assert!(cut_by_caps(&view, &json!({ "done": ["one"], "notes": "short", "v": 1 })).is_empty());
    }

    /// What the caps cut of the new blocks is said, a section's children read as a column's:
    /// a steps block of 74 (60 shown), facts of 55 rows (50 shown) inside a section, a
    /// step's words past their most; nothing of a pin within them. (The daemon says these to
    /// the agent with no app connected: missed, it believes every step is shown.)
    #[test]
    fn what_the_caps_cut_of_steps_and_facts_is_said() {
        let view = json!({ "type": "column", "children": [
            { "type": "steps", "items": "{{steps}}" },
            { "type": "section", "id": "env", "title": "Where it runs", "children": [{ "type": "facts", "rows": "{{facts}}" }] },
        ]});
        let steps: Vec<Value> = (0..74).map(|n| json!({ "text": if n == 3 { "x".repeat(600) } else { format!("Step {n}") }, "state": "done" })).collect();
        let facts = Value::Object((0..55).map(|n| (format!("key {n:02}"), json!(n))).collect());
        let said = cut_by_caps(&view, &json!({ "steps": steps, "facts": facts }));
        assert_eq!(said.len(), 3, "{said:#?}");
        assert!(said[0].contains("74 steps, the first 60 shown"), "{said:#?}");
        assert!(said[1].contains("1 of its steps’ words are longer than they show"), "{said:#?}");
        assert!(said[2].contains("55 rows, the first 50 shown"), "{said:#?}");
        assert!(cut_by_caps(&view, &json!({ "steps": [{ "text": "One", "state": "doing" }], "facts": { "b": 2, "a": 1 } })).is_empty());
        assert_eq!(facts_of(&json!({ "rows": { "b": 2, "a": 1 } }), None), [("a".to_owned(), "1".to_owned()), ("b".to_owned(), "2".to_owned())]);
    }

    /// A view's `attach` blocks as the app draws them and the daemon checks a press against
    /// them: its own id or "attach", one file unless it says, never past a message's 20,
    /// read from the view and never its data, none in a grid's row, and those in a section. (Faults: a block
    /// asking for 1,000 files taken at its word; one bound to the data, which an agent's
    /// next data changes under the person's press; one in a row the daemon would take
    /// files for; one in a section the app draws and the daemon would refuse files for.)
    #[test]
    fn a_views_attach_blocks_are_read_as_the_app_draws_them() {
        let view = json!({ "type": "column", "children": [
            { "type": "attach", "label": "A screenshot" },
            { "type": "row", "children": [{ "type": "attach", "id": "logs", "most": 1000, "kind": "pictures" }, { "type": "attach", "id": "more", "most": "{{n}}" }] },
            { "type": "grid", "rows": [{ "key": "r1", "cells": [{ "type": "attach", "id": "in-row" }] }] },
            { "type": "section", "id": "env", "title": "Where it runs", "children": [{ "type": "attach", "id": "in-section" }] },
        ]});
        let read: Vec<(String, usize, bool)> = attach_blocks(&view).into_iter().map(|a| (a.id, a.most, a.pictures)).collect();
        assert_eq!(read, [("attach".into(), 1, false), ("logs".into(), crate::files::MESSAGE_FILES_MAX, true), ("more".into(), 1, false), ("in-section".into(), 1, false)]);

        let attach = json!({"type":"attach", "id":"photo"});
        let mut children = vec![json!({"type":"divider"}); MOST_BLOCKS - 3];
        children.push(json!({"type":"grid", "columns":["Site"], "rows":[[{"type":"text","text":"Canary"}]]}));
        children.push(attach.clone());
        assert!(attach_blocks(&json!({"type":"column", "children": children})).is_empty(), "a picture could be sent to block 401");
        let section = json!({"type":"section", "id":"details", "children": vec![json!({"type":"divider"}); MOST_BLOCKS]});
        assert_eq!(attach_blocks(&json!({"type":"column","children":[section, attach]})).len(), 1, "folding the section reveals the attachment");
    }
}
