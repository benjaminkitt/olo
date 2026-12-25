//! Links in a pin's words (#166), as every app draws them and as the daemon tells an agent
//! what it made of them: one finder for both, so what an agent is told is what a person
//! sees.
//!
//! - A written address: `http://` or `https://` in any case, then a host. It runs to the
//!   first space or character an address can't hold, less what ends a sentence after it.
//! - Words over an address: `[words](address)`. The words are 1 to 200 characters once
//!   cleaned, with no `]` and no line break in them.
//! - Words over a place: `[words](#ID)` (a section of this pin), `[words](pin:NAME)` (a pin
//!   of the project), `[words](pin:NAME#ID)` (a section of that pin). A bare `#later` in a
//!   sentence is never a link.
//! - In a link's words, `\[`, `\]` and `\\` are a bracket and a backslash. A backslash before
//!   anything else is itself.
//!
//! Anything else is shown as written: another scheme, an address with a user before its
//! host, one holding a character that doesn't show as itself, one past 2,048 bytes, the
//! 51st link of a text and the 501st of a pin. Words that could pass for an address are
//! followed by the host they open, in ASCII (its `xn--` form where it isn't), unless they
//! name that host.

use std::ops::Range;

use serde_json::Value;

use super::{
    Blocks, CELL_BLOCKS, GRID_COLUMNS, GRID_ROWS, MOST_FACTS, MOST_FOLDED_BLOCKS, MOST_ITEM, MOST_LABEL, MOST_LIST_ITEMS, MOST_TEXT, bound, bound_value, facts_of, is_id, items_of, kind_of, left_out,
    named, prop, prop_text, said, section_fold, unseen,
};

/// The longest address a link may have, in bytes.
pub const MOST_ADDRESS: usize = 2048;
/// The most characters a link's words may have.
pub const MOST_LINK_WORDS: usize = 200;
/// The most links one text has: the rest are shown as written.
pub const MOST_TEXT_LINKS: usize = 50;
/// The most links one pin has: the rest are shown as written.
pub const MOST_PIN_LINKS: usize = 500;

/// Where a link goes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Target {
    /// A web address.
    Web {
        /// As it opens: the parsed address, its host in ASCII.
        opens: String,
        /// As its agent wrote it, for its tip.
        written: String,
        /// Its host in ASCII (an `xn--` form where it was written otherwise).
        host: String,
        /// Its host was written in letters that aren't ASCII.
        idn: bool,
    },
    /// A place in the project's pins: a pin by its name (none: this pin), and a section of
    /// it by its id (none: the pin's top).
    Place { pin: Option<String>, section: Option<String> },
}

impl Target {
    /// What it is to agents and Copy Link: the address as it opens, or the place as written.
    pub fn said(&self) -> String {
        match self {
            Target::Web { opens, .. } => opens.clone(),
            Target::Place { pin: None, section: Some(id) } => format!("#{id}"),
            Target::Place { pin: Some(pin), section: None } => format!("pin:{pin}"),
            Target::Place { pin: Some(pin), section: Some(id) } => format!("pin:{pin}#{id}"),
            Target::Place { pin: None, section: None } => String::new(),
        }
    }
}

/// A link in shown words.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Link {
    /// Its bytes in [`Linked::text`].
    pub range: Range<usize>,
    pub target: Target,
    /// It is an address written out (not words over one): an app may cut it in its middle
    /// where it would take more than two lines.
    pub written: bool,
}

/// Words with their links found, cleaned and cut as [`super::shown`] cleans and cuts them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Linked {
    pub text: String,
    pub links: Vec<Link>,
    /// The hosts added after words that could pass for an address (" (example.org)"): in
    /// the secondary ink of the words around them, and no part of the link.
    pub sites: Vec<Range<usize>>,
    /// How many characters were taken out, and how many cut, as [`super::shown`] counts.
    pub hidden: usize,
    pub cut: usize,
    /// What wasn't made a link and why, each in words for the pin's warnings.
    pub refused: Vec<String>,
    /// How many links the pin had no more of ([`MOST_PIN_LINKS`]): shown as written, and
    /// said once for the pin.
    pub past_pin: usize,
    /// How many links it made: what it spent of the pin's.
    pub spent: usize,
}

/// Whether `text` could hold a link at all: one scan, which almost every text ends.
pub fn may_link(text: &str) -> bool {
    text.contains("://") || text.contains("](")
}

/// Any place: what a caller passes as `known` where the project's pins don't matter.
pub fn anywhere(_: &Target) -> bool {
    true
}

/// Whether a place is one the project has, for `pin` among the project's `pins`: a pin of
/// that name, with a section (or a list that folds itself) of that id. A web address is.
pub fn known_in<'a>(pin: &'a crate::PinInfo, pins: &'a [crate::PinInfo]) -> impl Fn(&Target) -> bool + 'a {
    move |target| match target {
        Target::Web { .. } => true,
        Target::Place { pin: None, section } => section.as_ref().is_none_or(|id| super::section_ids(&pin.view).contains(id)),
        Target::Place { pin: Some(name), section } => {
            let view = if *name == pin.name { Some(&pin.view) } else { pins.iter().find(|p| p.name == *name).map(|p| &p.view) };
            view.is_some_and(|view| section.as_ref().is_none_or(|id| super::section_ids(view).contains(id)))
        }
    }
}

/// Whether `pin`'s view read with its data, its data or a file's note could hold a link to
/// another pin (`pin:NAME`): where they can't, what it links to needs no other pin of the
/// project.
pub fn to_other_pins(pin: &crate::PinInfo) -> bool {
    let links = |words: &str| words.contains("](pin:");
    fn holds(value: &Value, links: &dyn Fn(&str) -> bool) -> bool {
        match value {
            Value::String(s) => links(s),
            Value::Array(items) => items.iter().any(|v| holds(v, links)),
            Value::Object(map) => map.iter().any(|(key, v)| links(key) || holds(v, links)),
            _ => false,
        }
    }
    // (A text of the view may have its link only once it is read with the data: its place, or
    // any other piece of it, from there.)
    let read = |words: &str| links(words) || (words.contains("{{") && links(&said(&bound(&pin.data, words))));
    holds(&pin.view, &read) || holds(&pin.data, &links) || pin.files.iter().any(|file| links(&file.note))
}

/// `raw`'s links found, its words then cleaned and cut to `most` characters as
/// [`super::shown`] does (`lines`: its line ends and tabs kept). `budget` is what the pin
/// may still link ([`MOST_PIN_LINKS`] at its start): each link made spends one. A place
/// that `known` says the project hasn't is shown as written.
pub fn linked(raw: &str, most: usize, lines: bool, budget: &mut usize, known: &dyn Fn(&Target) -> bool) -> Linked {
    let mut out = Out { lines, most, ..Default::default() };
    if !may_link(raw) {
        out.plain(raw);
        return out.done();
    }
    let mut in_text = 0usize;
    let mut past_text = 0usize;
    let mut past_pin = 0usize;
    let mut at = 0;
    while at < raw.len() {
        let rest = &raw[at..];
        // (Words over an address or a place.)
        if rest.starts_with('[')
            && let Some(markup) = markup_at(rest)
        {
            let whole = &rest[..markup.len];
            match markup_link(&markup).and_then(|(words, target)| {
                if known(&target) { Ok((words, target)) } else { Err(format!("goes to “{}”, which this project hasn’t", shown_short(markup.address))) }
            }) {
                Ok((words, target)) if in_text < MOST_TEXT_LINKS && *budget > 0 => {
                    in_text += 1;
                    *budget -= 1;
                    out.link(&words, target.clone(), false);
                    if let Target::Web { host, .. } = &target
                        && looks_like_address(&words)
                        && !names_host(&words, host)
                    {
                        out.site(host);
                    }
                }
                Ok(_) if in_text >= MOST_TEXT_LINKS => {
                    past_text += 1;
                    out.plain(whole);
                }
                Ok(_) => {
                    past_pin += 1;
                    out.plain(whole);
                }
                Err(why) => {
                    out.refused.push(format!("“{}” {why}, shown as written", shown_short(whole)));
                    out.plain(whole);
                }
            }
            at += markup.len;
            continue;
        }
        // (A written address, in the word that starts here.)
        let starts_word = raw[..at].chars().next_back().is_none_or(char::is_whitespace);
        let c = rest.chars().next().unwrap_or(' ');
        if starts_word && !c.is_whitespace() {
            let word_end = rest.find(char::is_whitespace).unwrap_or(rest.len());
            let word = &rest[..word_end];
            if word.contains("://") && !word.contains("](") {
                if let Some((lead, len)) = address_in(word) {
                    out.plain(&word[..lead]);
                    let address = &word[lead..lead + len];
                    match web(address) {
                        Ok(target) if in_text < MOST_TEXT_LINKS && *budget > 0 => {
                            in_text += 1;
                            *budget -= 1;
                            out.link(address, target, true);
                        }
                        Ok(_) if in_text >= MOST_TEXT_LINKS => {
                            past_text += 1;
                            out.plain(address);
                        }
                        Ok(_) => {
                            past_pin += 1;
                            out.plain(address);
                        }
                        Err(why) => {
                            out.refused.push(format!("“{}” {why}, shown as written", shown_short(address)));
                            out.plain(address);
                        }
                    }
                    out.plain(&word[lead + len..]);
                } else {
                    out.plain(word);
                }
                at += word_end;
                continue;
            }
        }
        // (Up to the next place a link could start: an opening bracket, or a word's start.)
        let mut prev = c;
        let mut next = rest.len();
        for (i, c) in rest.char_indices().skip(1) {
            if c == '[' || (!c.is_whitespace() && prev.is_whitespace()) {
                next = i;
                break;
            }
            prev = c;
        }
        out.plain(&rest[..next]);
        at += next;
    }
    if past_text > 0 {
        out.refused.push(if past_text == 1 {
            format!("1 link past the {MOST_TEXT_LINKS} a text may have, shown as written")
        } else {
            format!("{past_text} links past the {MOST_TEXT_LINKS} a text may have, shown as written")
        });
    }
    out.past_pin = past_pin;
    out.spent = in_text;
    out.done()
}

/// A place of a pin whose words may hold links.
struct Place<'a> {
    /// The block it is of, and its place among the pin's blocks ([`named`]'s).
    block: &'a Value,
    at: usize,
    words: String,
    /// How many characters it shows, and whether its line ends are kept.
    most: usize,
    lines: bool,
}

/// Each place of `block` and what is in it whose words may hold links, folded or not, in the
/// order an app draws them, `depth` deep, `blocks` those before it: a text's, a heading's, a
/// callout's title and text, a list's and steps' item and detail, a facts value, a grid
/// cell's words, a picture's caption, a file's note. Read with `data` (none where the block
/// came out of the data, whose words are as they are).
fn each_place(block: &Value, data: Option<&Value>, depth: usize, walk: &mut Walk<'_>, f: &mut dyn FnMut(Place<'_>)) {
    if !walk.blocks.one(depth) {
        return;
    }
    let at = walk.blocks.count;
    // (A block whose words are the app's, as a kind writes it, makes no link.)
    let app = block.get("words").and_then(Value::as_str) == Some("app");
    let mut place = |words: String, most: usize, lines: bool| {
        if !app {
            f(Place { block, at, words, most, lines })
        }
    };
    match kind_of(block) {
        kind @ ("column" | "row" | "section") => {
            let folded = section_fold(block).is_some() && (walk.folded)(block, walk.cell.then_some(&walk.path));
            let was = walk.blocks.enter(folded);
            for (i, child) in block.get("children").and_then(Value::as_array).into_iter().flatten().enumerate() {
                if kind == "section" || !left_out(child, data) {
                    walk.path.push(i);
                    each_place(child, data, depth + 1, walk, f);
                    walk.path.pop();
                }
            }
            walk.blocks.leave(was);
        }
        "text" => place(prop_text(block, data, "text"), MOST_TEXT, true),
        "heading" => place(prop_text(block, data, "text"), MOST_LABEL, false),
        "callout" => {
            place(prop_text(block, data, "title"), MOST_LABEL, false);
            place(prop_text(block, data, "text"), MOST_TEXT, true);
        }
        "list" | "steps" => {
            for item in items_of(block, data, "items").iter().take(MOST_LIST_ITEMS) {
                match item {
                    Value::Object(map) => {
                        place(map.get("text").map(said).unwrap_or_default(), MOST_ITEM, false);
                        place(map.get("detail").map(said).unwrap_or_default(), MOST_ITEM, false);
                    }
                    other => place(said(other), MOST_ITEM, false),
                }
            }
        }
        "facts" => {
            for (_, value) in facts_of(block, data).into_iter().take(MOST_FACTS) {
                place(value, MOST_ITEM, false);
            }
        }
        "picture" => place(prop_text(block, data, "caption"), MOST_ITEM, false),
        "pictures" => {
            let from = if matches!(block.get("items"), Some(Value::String(_))) { None } else { data };
            if let Value::Array(items) = prop(block, data, "items") {
                for item in items.iter().take(crate::PIN_PICTURES_MOST) {
                    place(item.get("caption").map(|v| said(&bound_value(from, v))).unwrap_or_default(), MOST_ITEM, false);
                }
            }
        }
        "file" => {
            let key = prop_text(block, data, "file");
            let note = match block.get("note") {
                Some(_) => Some(prop_text(block, data, "note")),
                None => walk.files.iter().find(|file| file.key == key).map(|file| file.note.clone()),
            };
            if let Some(note) = note {
                place(note, crate::files::NOTE_MAX, true);
            }
        }
        "grid" => {
            let across = block.get("columns").and_then(Value::as_array).map_or(0, |c| c.len().min(GRID_COLUMNS));
            let Value::Array(rows) = prop(block, data, "rows") else { return };
            let from = if data.is_none() || matches!(block.get("rows"), Some(Value::String(_))) { None } else { data };
            let cell_of = std::mem::replace(&mut walk.cell, true);
            for (nth, row) in rows.iter().take(GRID_ROWS).enumerate() {
                let cells = match row {
                    Value::Object(map) => map.get("cells").and_then(Value::as_array).cloned().unwrap_or_default(),
                    Value::Array(cells) => cells.clone(),
                    other => vec![other.clone()],
                };
                for (column, cell) in cells.iter().take(across).enumerate() {
                    let mut held = |i: usize, block: &Value, f: &mut dyn FnMut(Place<'_>)| {
                        walk.path.extend([nth, column, i]);
                        each_place(block, from, depth + 1, walk, f);
                        walk.path.truncate(walk.path.len() - 3);
                    };
                    match cell {
                        Value::Null => {}
                        Value::Array(blocks) => blocks.iter().take(CELL_BLOCKS).enumerate().for_each(|(i, block)| held(i, block, f)),
                        Value::Object(map) if map.contains_key("type") => held(0, cell, f),
                        Value::Object(map) => {
                            // (Words with a look of their own: a text block, as the app draws it.)
                            let mut words = map.clone();
                            words.insert("type".into(), Value::String("text".into()));
                            held(0, &Value::Object(words), f);
                        }
                        other if !app => f(Place { block, at, words: said(&bound_value(from, other)), most: MOST_TEXT, lines: true }),
                        _ => {}
                    }
                }
            }
            walk.cell = cell_of;
        }
        _ => {}
    }
}

/// Whether a section with an id is folded, and in a grid's cell, its path.
pub type Folded<'a> = &'a dyn Fn(&Value, Option<&[usize]>) -> bool;

/// [`each_place`] on its way through a pin's view.
struct Walk<'a> {
    files: &'a [crate::PinFile],
    folded: Folded<'a>,
    blocks: Blocks,
    /// Where the block it is at stands, and whether that is in a grid's cell.
    path: Vec<usize>,
    cell: bool,
}

/// What a pin may still have, counted in the order it is drawn: links ([`MOST_PIN_LINKS`]),
/// and blocks read in its folded sections, all of them together.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Left {
    pub links: usize,
    pub folded: usize,
}

impl Default for Left {
    fn default() -> Left {
        Left { links: MOST_PIN_LINKS, folded: MOST_FOLDED_BLOCKS }
    }
}

/// Where a block an app doesn't draw stands: after `before` blocks, `depth` deep, at `path`
/// (`cell`: in a grid's cell).
#[derive(Clone, Copy, Debug)]
pub struct Stands<'a> {
    pub before: usize,
    pub depth: usize,
    pub path: &'a [usize],
    pub cell: bool,
}

/// What `block`, a folded section an app doesn't draw, takes of what is `left` to its pin, so
/// that a link after it is a link folded or open. `folded` says whether a section in it is
/// folded too.
pub fn spend(block: &Value, data: Option<&Value>, files: &[crate::PinFile], stands: Stands, folded: Folded, left: &mut Left, known: &dyn Fn(&Target) -> bool) {
    let mut walk = Walk { files, folded, blocks: Blocks::after(stands.before, left.folded), path: stands.path.to_vec(), cell: stands.cell };
    each_place(block, data, stands.depth, &mut walk, &mut |p| {
        if left.links > 0 && may_link(&p.words) {
            linked(&p.words, p.most, p.lines, &mut left.links, known);
        }
    });
    left.folded = walk.blocks.left;
}

/// What of a pin's words looks like a link and isn't one, each said with its block, in the
/// order the pin is drawn, its folded parts too: what `oa pin set`, `oa pin data` and
/// `oa pin look` tell its agent. `pins` are the project's, for links to a place.
pub fn link_warnings(pin: &crate::PinInfo, pins: &[crate::PinInfo]) -> Vec<String> {
    let (mut budget, mut past, mut out) = (MOST_PIN_LINKS, 0usize, Vec::new());
    let data = Some(&pin.data);
    let known = known_in(pin, pins);
    // (Every section open: a block is named by the place `cut_by_caps` gives it.)
    let mut walk = Walk { files: &pin.files, folded: &|_, _| false, blocks: Blocks::after(0, 0), path: Vec::new(), cell: false };
    each_place(&pin.view, data, 0, &mut walk, &mut |p| {
        if !may_link(&p.words) {
            return;
        }
        let found = linked(&p.words, p.most, p.lines, &mut budget, &known);
        past += found.past_pin;
        out.extend(found.refused.into_iter().map(|why| format!("{}: {why}", named(p.block, data, p.at))));
    });
    if past > 0 {
        out.push(if past == 1 {
            format!("1 link past the {MOST_PIN_LINKS} a pin may have is shown as written")
        } else {
            format!("{past} links past the {MOST_PIN_LINKS} a pin may have are shown as written")
        });
    }
    out
}

/// The shown words, cleaned and cut as they go.
#[derive(Default)]
struct Out {
    text: String,
    links: Vec<Link>,
    sites: Vec<Range<usize>>,
    refused: Vec<String>,
    past_pin: usize,
    spent: usize,
    lines: bool,
    most: usize,
    count: usize,
    hidden: usize,
    cut: usize,
}

impl Out {
    fn push(&mut self, c: char) {
        if unseen(c) && !(self.lines && matches!(c, '\n' | '\t')) {
            self.hidden += 1;
            return;
        }
        if self.count < self.most {
            self.text.push(c);
            self.count += 1;
        } else {
            self.cut += 1;
        }
    }

    fn plain(&mut self, words: &str) {
        words.chars().for_each(|c| self.push(c));
    }

    fn link(&mut self, words: &str, target: Target, written: bool) {
        let start = self.text.len();
        self.plain(words);
        if self.text.len() > start {
            self.links.push(Link { range: start..self.text.len(), target, written });
        }
    }

    fn site(&mut self, host: &str) {
        self.plain(" ");
        let start = self.text.len();
        self.plain(&format!("({host})"));
        if self.text.len() > start {
            self.sites.push(start..self.text.len());
        }
    }

    fn done(mut self) -> Linked {
        if self.cut > 0 {
            self.text.pop();
            self.text.push('…');
            self.cut += 1;
            // (A link or a site the cut reached is no link: its words are no longer whole.)
            let whole = self.text.len() - '…'.len_utf8();
            self.links.retain(|l| l.range.end <= whole);
            self.sites.retain(|s| s.end <= whole);
        }
        Linked { text: self.text, links: self.links, sites: self.sites, hidden: self.hidden, cut: self.cut, refused: self.refused, past_pin: self.past_pin, spent: self.spent }
    }
}

/// Whether `c` is written with a backslash before it in a link's words.
fn escaped(c: char) -> bool {
    matches!(c, '[' | ']' | '\\')
}

/// A link to pin `name` titled `title`, as it is copied and pasted into another pin or a
/// comment: `[Title](pin:NAME)`, its title on one line, cut where it is longer than a link's
/// words may be.
pub fn to_pin(title: &str, name: &str) -> String {
    let title = title.split_whitespace().collect::<Vec<_>>().join(" ");
    let title = super::shown(&title, MOST_LINK_WORDS, false).0;
    let mut words = String::with_capacity(title.len());
    for c in if title.trim().is_empty() { name } else { &title }.chars() {
        if escaped(c) {
            words.push('\\');
        }
        words.push(c);
    }
    format!("[{words}](pin:{name})")
}

/// Words over an address, as written: their words, the address, and how long it all is.
struct Markup<'a> {
    words: &'a str,
    address: &'a str,
    len: usize,
}

/// `[words](address)` at the start of `s`, where it is one.
fn markup_at(s: &str) -> Option<Markup<'_>> {
    let mut close = None;
    let mut chars = s.char_indices().skip(1).peekable();
    while let Some((i, c)) = chars.next() {
        match c {
            '\\' => _ = chars.next_if(|(_, c)| escaped(*c)),
            ']' => {
                close = Some(i);
                break;
            }
            '[' | '\n' => return None,
            _ => {}
        }
    }
    let close = close?;
    let words = &s[1..close];
    let after = &s[close + 1..];
    let inner = after.strip_prefix('(')?;
    // (To the bracket that closes it: one opened inside it closes inside it, as Wikipedia's
    // `…_(disambiguation)`; a space or a line's end first, and it is none.)
    let mut depth = 0usize;
    for (i, c) in inner.char_indices() {
        match c {
            '(' => depth += 1,
            ')' if depth == 0 => return Some(Markup { words, address: &inner[..i], len: close + 1 + 1 + i + 1 }),
            ')' => depth -= 1,
            c if c.is_whitespace() => return None,
            _ => {}
        }
    }
    None
}

/// What words over an address are: their shown words and where they go, or why they aren't
/// a link.
fn markup_link(m: &Markup) -> Result<(String, Target), String> {
    let mut words = String::with_capacity(m.words.len());
    let mut chars = m.words.chars().peekable();
    while let Some(c) = chars.next() {
        words.push(if c == '\\' { chars.next_if(|c| escaped(*c)).unwrap_or(c) } else { c });
    }
    let (words, _, cut) = super::shown(&words, MOST_LINK_WORDS, false);
    if words.trim().is_empty() {
        return Err("has no words".into());
    }
    if cut > 0 {
        return Err(format!("has words longer than {MOST_LINK_WORDS} characters"));
    }
    let target = match m.address {
        place if place.starts_with('#') || place.starts_with("pin:") => self::place(place)?,
        address => web(address)?,
    };
    Ok((words, target))
}

/// A place written as a link's address: `#ID`, `pin:NAME` or `pin:NAME#ID`.
fn place(address: &str) -> Result<Target, String> {
    let wrong = || format!("goes to “{}”, which isn’t a pin’s name or a section’s id", shown_short(address));
    if let Some(id) = address.strip_prefix('#') {
        return if is_id(id) { Ok(Target::Place { pin: None, section: Some(id.to_owned()) }) } else { Err(wrong()) };
    }
    let rest = address.strip_prefix("pin:").ok_or_else(wrong)?;
    let (pin, section) = match rest.split_once('#') {
        Some((pin, id)) => (pin, Some(id)),
        None => (rest, None),
    };
    if !is_id(pin) || section.is_some_and(|id| !is_id(id)) {
        return Err(wrong());
    }
    Ok(Target::Place { pin: Some(pin.to_owned()), section: section.map(str::to_owned) })
}

/// A web address checked: where it goes, or why it isn't a link.
pub fn web(address: &str) -> Result<Target, String> {
    if address.len() > MOST_ADDRESS {
        return Err(format!("is longer than {MOST_ADDRESS} bytes"));
    }
    if address.chars().any(|c| c.is_whitespace() || unseen(c) || hidden_in_link(c)) || address.contains('\\') {
        return Err("holds a character that doesn’t show as itself".into());
    }
    let Some((scheme, rest)) = address.split_once(':') else { return Err("isn’t a web address".into()) };
    if !(scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https")) {
        return Err("isn’t a web address".into());
    }
    let Some(after) = rest.strip_prefix("//") else { return Err("isn’t a web address".into()) };
    let authority = after.split(['/', '?', '#']).next().unwrap_or_default();
    if authority.is_empty() {
        return Err("has no host".into());
    }
    if authority.contains('@') {
        return Err("names a user before its host".into());
    }
    let url = url::Url::parse(address).map_err(|_| "isn’t an address that opens".to_owned())?;
    if !url.username().is_empty() || url.password().is_some() {
        return Err("names a user before its host".into());
    }
    let Some(host) = url.host_str().filter(|h| !h.is_empty()) else { return Err("has no host".into()) };
    // (Its host as written: the authority less a port.)
    let written_host = match authority.rsplit_once(':') {
        Some((h, port)) if port.chars().all(|c| c.is_ascii_digit()) => h,
        _ => authority,
    };
    Ok(Target::Web { opens: url.as_str().to_owned(), written: address.to_owned(), host: host.to_owned(), idn: !written_host.is_ascii() })
}

/// Where the written address in `word` is: past an opening bracket or quote, to the first
/// character an address can't hold, less what ends a sentence after it.
fn address_in(word: &str) -> Option<(usize, usize)> {
    let sep = word.find("://")?;
    // (Its scheme right before `://`, as in `Join:https://…`.)
    let scheme_start = word[..sep].char_indices().rfind(|&(_, c)| !(c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))).map_or(0, |(i, c)| i + c.len_utf8());
    let scheme = word[scheme_start..sep].trim_start_matches(['+', '-', '.']);
    let start = sep - scheme.len();
    if scheme.is_empty() {
        return None;
    }
    let end = word[start..].find(ends_address).map_or(word.len(), |e| start + e);
    let address = trim_address_end(&word[start..end]);
    (address.len() > scheme.len() + 3).then_some((start, address.len()))
}

/// What can't be in an address written in text: it's quoting or bracketing it. (The kit's
/// `links::ends_address`: the daemon links none of the kit.)
fn ends_address(c: char) -> bool {
    c.is_control() || matches!(c, '<' | '>' | '"' | '`' | '{' | '}' | '|' | '^' | '“' | '”' | '‘' | '’' | '«' | '»')
}

/// `s` without what ends a sentence or closes a bracket after it: a closing bracket stays if
/// it closes one opened inside. (The kit's `links::trim_address_end`.)
fn trim_address_end(s: &str) -> &str {
    let mut s = s;
    while let Some(last) = s.chars().last() {
        let drop = match last {
            '.' | ',' | ';' | ':' | '!' | '?' | '\'' | '*' | '…' => true,
            ')' => s.matches('(').count() < s.matches(')').count(),
            ']' => s.matches('[').count() < s.matches(']').count(),
            _ => false,
        };
        if !drop {
            break;
        }
        s = &s[..s.len() - last.len_utf8()];
    }
    s
}

/// Characters that can hide or reorder part of an address as it is shown. (The kit's
/// `links::hidden_in_link`.)
fn hidden_in_link(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{00ad}'
                | '\u{034f}'
                | '\u{0600}'..='\u{0605}'
                | '\u{061c}'
                | '\u{06dd}'
                | '\u{070f}'
                | '\u{0890}'..='\u{0891}'
                | '\u{08e2}'
                | '\u{115f}'..='\u{1160}'
                | '\u{17b4}'..='\u{17b5}'
                | '\u{180b}'..='\u{180f}'
                | '\u{200b}'..='\u{200f}'
                | '\u{202a}'..='\u{202e}'
                | '\u{2060}'..='\u{206f}'
                | '\u{3164}'
                | '\u{fe00}'..='\u{fe0f}'
                | '\u{feff}'
                | '\u{ffa0}'
                | '\u{fff0}'..='\u{fffb}'
                | '\u{110bd}'
                | '\u{110cd}'
                | '\u{13430}'..='\u{1343f}'
                | '\u{1bca0}'..='\u{1bca3}'
                | '\u{1d173}'..='\u{1d17a}'
                | '\u{e0000}'..='\u{e0fff}'
        )
}

/// Whether a link's words could pass for an address: no space and a dot, or a `://`, or
/// beginning `www.`.
fn looks_like_address(words: &str) -> bool {
    (!words.contains(char::is_whitespace) && words.contains('.')) || words.contains("://") || words.get(..4).is_some_and(|w| w.eq_ignore_ascii_case("www."))
}

/// Whether words that could pass for an address name the host they open: compared without
/// case, a trailing dot dropped. Words with a letter that isn't ASCII never do, so a
/// look-alike letter can't pass for the host it imitates.
fn names_host(words: &str, host: &str) -> bool {
    if !words.is_ascii() {
        return false;
    }
    let words = words.to_ascii_lowercase();
    let words = words.split_once("://").map_or(words.as_str(), |(_, rest)| rest);
    let named = words.split(['/', '?', '#']).next().unwrap_or_default();
    let named = match named.rsplit_once(':') {
        Some((h, port)) if !port.is_empty() && port.chars().all(|c| c.is_ascii_digit()) => h,
        _ => named,
    };
    named.trim_end_matches('.') == host.to_ascii_lowercase().trim_end_matches('.')
}

/// Words quoted in a warning: at most 40 characters, nothing unseen.
fn shown_short(words: &str) -> String {
    super::shown(words, 40, false).0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found(raw: &str) -> (String, Vec<(String, String)>, Vec<String>) {
        let l = linked(raw, 4000, true, &mut { MOST_PIN_LINKS }, &anywhere);
        let links = l.links.iter().map(|k| (l.text[k.range.clone()].to_owned(), k.target.said())).collect();
        let sites = l.sites.iter().map(|s| l.text[s.clone()].to_owned()).collect();
        (l.text, links, sites)
    }

    /// What is a link and what is shown as written, the guards against a link that says one
    /// thing and opens another among them. Faults caught: a `file:`, `javascript:` or
    /// userinfo address made clickable; a mark that turns text's direction or a character of
    /// no width hidden in an address; a sentence's full stop taken into the address; a site
    /// left off words that could pass for another host, or added where the words name it;
    /// a look-alike host passed off as ASCII; the 51st link of a text or the 501st of a pin
    /// made a link.
    #[test]
    fn what_is_a_link_and_what_is_shown_as_written() {
        // Written addresses, and the end of a sentence after them.
        let (text, links, _) = found("See https://example.org/a?b=c. Or HTTP://Example.org, (https://en.wikipedia.org/wiki/X_(y)).");
        assert_eq!(text, "See https://example.org/a?b=c. Or HTTP://Example.org, (https://en.wikipedia.org/wiki/X_(y)).");
        assert_eq!(links, [
            ("https://example.org/a?b=c".to_owned(), "https://example.org/a?b=c".to_owned()),
            ("HTTP://Example.org".to_owned(), "http://example.org/".to_owned()),
            ("https://en.wikipedia.org/wiki/X_(y)".to_owned(), "https://en.wikipedia.org/wiki/X_(y)".to_owned()),
        ]);
        // Other schemes, a user before the host, and characters that don't show: never links.
        for raw in ["file:///etc/passwd", "javascript://x.org/%0Aalert(1)", "https://user@evil.org/", "https://ex\u{202e}gro.elpmaxe/", "https://exa\u{200b}mple.org/", "[docs](file:///etc)", "[docs](https://a@b.org)"] {
            let l = linked(raw, 4000, true, &mut { MOST_PIN_LINKS }, &anywhere);
            assert!(l.links.is_empty(), "{raw:?} made {:?}", l.links);
            assert_eq!(l.refused.len(), 1, "{raw:?}: {:?}", l.refused);
        }
        // Words over an address; a site after words that could pass for another host.
        let (text, links, sites) = found("[the upgrade rule](https://example.org/rule) and [main.rs](https://evil.org/x) and [example.org/a](https://Example.org./b)");
        assert_eq!(text, "the upgrade rule and main.rs (evil.org) and example.org/a");
        assert_eq!(links.iter().map(|(w, _)| w.as_str()).collect::<Vec<_>>(), ["the upgrade rule", "main.rs", "example.org/a"]);
        assert_eq!(sites, ["(evil.org)"]);
        // www. names another host than the one without it.
        assert_eq!(found("[www.example.org](https://example.org)").2, ["(example.org)"]);
        // A host not in ASCII: the site in its xn-- form, whatever the words say.
        let (_, links, sites) = found("[exämple.org](https://exämple.org/) [exаmple.org](https://exаmple.org/)");
        assert_eq!(links[0].1, "https://xn--exmple-cua.org/");
        assert_eq!(sites.len(), 2, "{sites:?}");
        assert!(sites.iter().all(|s| s.starts_with("(xn--")), "{sites:?}");
        // Ordinary words in another script: no site.
        assert!(found("[Übersicht](https://example.org)").2.is_empty());
        // Places, and a bare #id that is no link.
        let (text, links, _) = found("Waits for [Cover choice](pin:cover) and [Paper](pin:print#paper), see [later](#later) or #later.");
        assert_eq!(text, "Waits for Cover choice and Paper, see later or #later.");
        assert_eq!(links.iter().map(|(_, t)| t.as_str()).collect::<Vec<_>>(), ["pin:cover", "pin:print#paper", "#later"]);
        // Fifty links a text, and what the pin has left.
        let many: String = (0..52).map(|i| format!("https://example.org/{i} ")).collect();
        let l = linked(&many, 4000, false, &mut { MOST_PIN_LINKS }, &anywhere);
        assert_eq!((l.links.len(), l.refused.len()), (MOST_TEXT_LINKS, 1));
        let mut left = 2;
        let l = linked("https://a.org https://b.org https://c.org", 4000, false, &mut left, &anywhere);
        assert_eq!((l.links.len(), left, l.past_pin), (2, 0, 1));
    }

    /// A pin's link as Copy Link gives it, pasted into another pin, is a link with the pin's
    /// title as its words. (Faults: a title with a bracket or a backslash in it shown as
    /// written, with the address after it, or with backslashes the title hasn't; a backslash
    /// that stands before anything else lost.)
    #[test]
    fn a_copied_link_reads_back_as_the_pins_title() {
        for title in ["Upgrade map", "[P1] Upgrade map [draft]", r"C:\build\[x64]\", r"\[a\]", "Two\nlines"] {
            let (text, links, refused) = found(&format!("See {} now", to_pin(title, "upgrade")));
            let words = title.replace('\n', " ");
            assert_eq!((text, links, refused), (format!("See {words} now"), vec![(words, "pin:upgrade".to_owned())], vec![]), "{title}");
        }
        assert_eq!(found(r"[C:\temp](https://example.org/x)").0, r"C:\temp");
        assert_eq!(found(&to_pin(&"x".repeat(300), "long")).1.len(), 1, "a title longer than a link's words");
        assert_eq!(to_pin("", "plan"), "[plan](pin:plan)");
    }

    /// What `oa pin set`, `oa pin data` and `oa pin look` tell a pin's agent: each value no
    /// app draws, then each thing that looks like a link and isn't one, in the order the pin
    /// is drawn, a folded section's and a bound list's among them; a place the project
    /// hasn't; and nothing of a block whose words are the app's, which makes no link.
    /// Faults caught: a warning missing for words the person never sees open, warnings out
    /// of the pin's order, a kind's own facts warned of (or linked) as an agent's words, a
    /// link to a pin that isn't there passed as fine.
    #[test]
    fn a_pins_agent_is_told_what_isnt_drawn_in_the_pins_order() {
        let view = serde_json::json!({ "type": "column", "children": [
            { "type": "stat", "label": "Disk", "value": "91", "tone": "ok" },
            { "type": "text", "text": "Logs at file:///var/log/x" },
            { "type": "section", "id": "later", "title": "Later", "collapsed": true, "children": [
                { "type": "list", "show": 0, "items": "{{items}}" },
            ]},
            { "type": "facts", "words": "app", "rows": [{ "key": "Site", "value": "ftp://example.org and https://example.org" }] },
            { "type": "text", "text": "See [the plan](pin:nowhere) and [later](#later)." },
        ]});
        let data = serde_json::json!({ "items": ["Read javascript://x.org/%0Aa", "Plain"] });
        let pin: crate::PinInfo = serde_json::from_value(serde_json::json!({ "tree_id": "t", "name": "board", "title": "Board", "owner": "lead", "view": view, "data": data, "created_at": 1, "updated_at": 2, "data_updated_at": 3, "wide": false })).unwrap();
        let said = super::super::warnings(&pin, std::slice::from_ref(&pin));
        let at = |words: &str| said.iter().position(|w| w.contains(words)).unwrap_or_else(|| panic!("no warning of {words:?} in {said:#?}"));
        // (Values first, as `warnings` gives them; then links in the pin's order.)
        assert!(at("\"tone\" is “ok”") < at("\"show\" is 0"), "{said:#?}");
        assert!(at("\"show\" is 0") < at("file:"), "{said:#?}");
        assert!(at("file:") < at("javascript:"), "{said:#?}");
        assert!(at("javascript:") < at("nowhere"), "{said:#?}");
        assert!(!said.iter().any(|w| w.contains("ftp:")), "a kind's own words warned of: {said:#?}");
        assert_eq!(said.len(), 5, "{said:#?}");
        // (And the app's facts make no link, folded or open, as the app draws them.)
        let mut left = Left::default();
        spend(&pin.view, Some(&pin.data), &[], Stands { before: 0, depth: 0, path: &[], cell: false }, &|_, _| true, &mut left, &known_in(&pin, &[]));
        assert_eq!(MOST_PIN_LINKS - left.links, 1, "only the place link to #later is a link");
    }

    /// A pin links to another where its words do once they are read with its data, whichever
    /// piece of the link is from there, so its host and Find ask which pins there are. (Fault:
    /// a link to a pin the project has warned of as going nowhere, and still found by what is
    /// drawn of it once that pin is gone.)
    #[test]
    fn a_link_made_with_the_pins_data_goes_to_another_pin() {
        let other = |text: &str, data: Value| {
            let view = serde_json::json!({ "type": "column", "children": [{ "type": "text", "text": text }] });
            let pin = serde_json::json!({ "tree_id": "t", "name": "go", "title": "Go", "owner": "lead", "view": view, "data": data, "created_at": 1, "updated_at": 2, "data_updated_at": 3 });
            to_other_pins(&serde_json::from_value(pin).unwrap())
        };
        let data = |to: &str| serde_json::json!({ "target": to, "words": "go" });
        assert!(other("[go]({{target}})", data("pin:plan")) && other("[{{words}}](pin:{{target}})", data("plan")) && other("[go](pin:plan)", Value::Null));
        assert!(!other("[go]({{target}})", data("https://example.org")) && !other("{{target}}", data("pin:plan")));
    }
}
