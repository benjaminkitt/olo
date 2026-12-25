//! A project's pins as an outline, what Find matches in them, and where a pin waits on the
//! person (#166, #208): one piece for the app's board and Find in Pins and for `oa pin
//! outline` and `oa pin find`, so both say the same.
//!
//! A place in a pin is named by its path (the child indexes from the view's top, which a
//! fold never changes), or a grid's row by the grid's place among the pin's grids and the
//! row's key, as a press names it.

use std::borrow::Cow;

use serde_json::Value;

use super::moved::{across, cells_data};
use super::{
    Blocks, CELL_BLOCKS, DEEPEST, GRID_ROWS, MOST_BLOCKS, MOST_FACTS, MOST_FOLDED_BLOCKS, MOST_ITEM, MOST_LABEL, MOST_LIST_ITEMS, MOST_TABLE_ROWS, MOST_TEXT, bound_value, command_line, command_lines,
    facts_of, is_id, items_of, kind_of, left_out, links, prop, prop_text, said, section_fold, shown, shows, starts_folded,
};
use crate::{PinFile, PinInfo};

/// The most characters of a file's name its row shows.
const FILE_NAME: usize = 255;

/// The most results Find gives: past them, it says so.
pub const MOST_FOUND: usize = 200;

/// A place in a pin a jump goes to.
#[derive(Clone, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum Place {
    /// Its title.
    Title,
    /// Its ask for the person's attention, at its top.
    Ask,
    /// A block by its path (a section's heading where it is a section).
    Block(Vec<usize>),
    /// A grid's row: the grid's place among the pin's grids, and the row's key.
    GridRow(usize, String),
    /// A table's row: the table by its path, and the row's place in its data.
    TableRow(Vec<usize>, usize),
    /// A file no block of its view places, at the pin's foot, by its key.
    File(String),
}

/// The path of the `nth` of a pin's files where no block places it: after every block's.
pub fn foot_path(nth: usize) -> Vec<usize> {
    vec![usize::MAX, nth]
}

/// A pin as the outline lists it: what the board shows of it.
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct OutlinePin {
    pub name: String,
    pub title: String,
    pub owner: String,
    /// When its view, title or data last changed (ms since 1970).
    pub changed_at: i64,
    /// What it waits on the person for: each open question's words, a plan's summary, an
    /// ask's why.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub waiting: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub emphasis: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hue: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub density: Option<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub wide: bool,
    /// Folded to its title as it starts for everyone.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub folded: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolved: Option<crate::pin_board::PinResolved>,
    /// Its thread's comments, and how many of them the reader hasn't seen.
    #[serde(skip_serializing_if = "is_zero")]
    pub comments: usize,
    #[serde(skip_serializing_if = "is_zero")]
    pub new_comments: usize,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub thread_resolved: bool,
    pub sections: Vec<OutlineSection>,
}

fn is_zero(n: &usize) -> bool {
    *n == 0
}

/// A section of a pin's first level that has a title.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct OutlineSection {
    pub path: Vec<usize>,
    pub id: Option<String>,
    pub title: String,
    /// Its `mark` (done, doing, waiting, todo), where it has one of them.
    pub mark: Option<String>,
    /// Folded as it starts for everyone.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub folded: bool,
}

/// A group of the board: the pins in no band (first), a band, or Resolved (last).
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct OutlineGroup {
    /// Its band's name: none for the pins in no band and for Resolved.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub band: Option<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub resolved: bool,
    /// Its band is folded as it starts for everyone.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub folded: bool,
    pub pins: Vec<OutlinePin>,
}

/// The outline: the board's groups in its order ([`crate::pin_board::page_order`]).
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize)]
pub struct Outline {
    pub groups: Vec<OutlineGroup>,
}

/// The outline of `pins` in `bands`, the new comments counted for `reader` (none: none are).
/// `title` says a section's title as it is shown (the app gives its own
/// words in the person's language where the block's words are the app's).
pub fn outline(pins: &[PinInfo], bands: &[crate::pin_board::PinBand], reader: Option<&crate::pin_board::Reader>, title: &dyn Fn(&Value, Option<&Value>) -> String) -> Outline {
    use crate::pin_board::Group;
    let one = |pin: &PinInfo| OutlinePin {
        name: pin.name.clone(),
        title: shown(&pin.title, MOST_LABEL, false).0,
        owner: pin.owner.clone(),
        changed_at: pin.updated_at.max(pin.data_updated_at),
        waiting: waiting_words(pin),
        emphasis: pin.emphasis.clone(),
        hue: pin.hue.clone(),
        density: pin.density.clone(),
        wide: pin.is_wide(),
        folded: pin.is_folded(),
        resolved: pin.resolved.clone(),
        comments: pin.thread.as_ref().map_or(0, |t| t.size()),
        new_comments: pin.thread.as_ref().zip(reader).map_or(0, |(t, r)| t.new_for(r)),
        thread_resolved: pin.thread.as_ref().is_some_and(|t| t.resolved.is_some() && t.size() > 0),
        sections: first_sections(pin, title),
    };
    let groups = crate::pin_board::page_order(pins, bands)
        .into_iter()
        .map(|group| match group {
            Group::Loose(pins) => OutlineGroup { band: None, resolved: false, folded: false, pins: pins.into_iter().map(one).collect() },
            Group::Band(band, pins) => OutlineGroup { band: Some(band.name.clone()), resolved: false, folded: band.folded, pins: pins.into_iter().map(one).collect() },
            Group::Resolved(pins) => OutlineGroup { band: None, resolved: true, folded: true, pins: pins.into_iter().map(one).collect() },
        })
        .collect();
    Outline { groups }
}

/// A section's title as `oa` says it: bound with the data, cleaned, its id where it has none.
pub fn plain_title(block: &Value, data: Option<&Value>) -> String {
    let title = shown(&prop_text(block, data, "title"), MOST_LABEL, false).0;
    if title.trim().is_empty() { block.get("id").and_then(Value::as_str).filter(|id| is_id(id)).unwrap_or_default().to_owned() } else { title }
}

/// The title of `pin`'s section (or list that folds itself) of id `id`, as [`plain_title`]
/// says it: where a link to it goes, in its tip. None where the pin has none of that id.
pub fn section_title(pin: &PinInfo, id: &str) -> Option<String> {
    super::way_to(&pin.view, id).last().map(|block| plain_title(block, Some(&pin.data)))
}

/// The sections of a pin's first level (the view's top, or the children of a column or row
/// at its top) that have a title, in its order.
fn first_sections(pin: &PinInfo, title: &dyn Fn(&Value, Option<&Value>) -> String) -> Vec<OutlineSection> {
    let section = |block: &Value, path: Vec<usize>| {
        (kind_of(block) == "section").then(|| title(block, Some(&pin.data))).filter(|t| !t.trim().is_empty()).map(|title| {
            let id = section_fold(block).map(str::to_owned);
            let folded = id.is_some() && pin.is_section_folded(block);
            OutlineSection { path, id, title, mark: section_mark(block), folded }
        })
    };
    let view = &pin.view;
    if kind_of(view) == "section" {
        return section(view, Vec::new()).into_iter().collect();
    }
    view.get("children").and_then(Value::as_array).into_iter().flatten().take(MOST_BLOCKS).enumerate().filter_map(|(i, b)| section(b, vec![i])).collect()
}

/// A section's mark, where it says one of the four.
pub fn section_mark(block: &Value) -> Option<String> {
    block.get("mark").and_then(Value::as_str).filter(|m| MARKS.contains(m)).map(str::to_owned)
}

/// The marks a section may say.
pub const MARKS: [&str; 4] = ["done", "doing", "waiting", "todo"];

/// What a pin waits on the person for, in words.
fn waiting_words(pin: &PinInfo) -> Vec<String> {
    let mut words = Vec::new();
    if let Some(ask) = &pin.attention {
        words.push(shown(&ask.why, MOST_LABEL, false).0);
    }
    if pin.waits.is_some()
        && let Some(waiting) = pin.kind.as_deref().and_then(|kind| crate::pin_kinds::waiting(kind, &pin.data))
    {
        words.extend(waiting.items.into_iter().map(|(_, w)| shown(&w, MOST_LABEL, false).0));
    }
    words
}

/// Where a pin waits on the person, in its order: its ask (at its top), then each control
/// that answers what its kind waits for (a decision's question, a plan's approval).
pub fn requests(pin: &PinInfo) -> Vec<Place> {
    let mut out = Vec::new();
    if pin.attention.is_some() {
        out.push(Place::Ask);
    }
    if pin.waits.is_none() {
        return out;
    }
    let asks = |action: &str| action.starts_with("choose:") || action == "approve";
    let mut grids = 0usize;
    fn walk(block: &Value, data: Option<&Value>, path: &mut Vec<usize>, depth: usize, grids: &mut usize, asks: &dyn Fn(&str) -> bool, out: &mut Vec<Place>) {
        if depth > DEEPEST {
            return;
        }
        match kind_of(block) {
            "column" | "row" | "section" => {
                let children = block.get("children").and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default();
                // (A column whose own buttons, or a row of them right in it, answer: the column.)
                let answers = |b: &Value| kind_of(b) == "button" && asks(&super::button_action(b, data));
                let here = children.iter().any(|c| answers(c) || (kind_of(c) == "row" && c.get("children").and_then(Value::as_array).is_some_and(|r| r.iter().any(answers))));
                if here && kind_of(block) != "row" {
                    out.push(Place::Block(path.clone()));
                    return;
                }
                for (i, child) in children.iter().enumerate() {
                    path.push(i);
                    walk(child, data, path, depth + 1, grids, asks, out);
                    path.pop();
                }
            }
            "grid" => {
                let at = *grids;
                *grids += 1;
                for (key, cells) in grid_rows(block, data) {
                    if cells.iter().any(|c| asks_in(c, &cells_data(block, data), asks)) {
                        out.push(Place::GridRow(at, key));
                    }
                }
                *grids += grids_in_cells(block, data, depth);
            }
            _ => {}
        }
    }
    walk(&pin.view, Some(&pin.data), &mut Vec::new(), 0, &mut grids, &asks, &mut out);
    out
}

fn asks_in(cell: &Value, data: &Option<&Value>, asks: &dyn Fn(&str) -> bool) -> bool {
    match cell {
        Value::Array(blocks) => blocks.iter().any(|b| asks_in(b, data, asks)),
        Value::Object(_) if kind_of(cell) == "button" => asks(&super::button_action(cell, *data)),
        Value::Object(map) => map.get("children").is_some_and(|c| asks_in(c, data, asks)),
        _ => false,
    }
}

/// How many grids a grid's cells hold, as the app numbers them after it (`items_in`).
fn grids_in_cells(block: &Value, data: Option<&Value>, depth: usize) -> usize {
    let (across, from) = (across(block), cells_data(block, data));
    grid_rows(block, data)
        .iter()
        .flat_map(|(_, cells)| cells.iter().take(across))
        .map(|cell| match cell {
            Value::Array(blocks) => blocks.iter().take(CELL_BLOCKS).map(|b| super::grids_in(b, from, depth + 1)).sum(),
            Value::Object(map) if map.contains_key("type") => super::grids_in(cell, from, depth + 1),
            _ => 0,
        })
        .sum()
}

/// A grid's rows as drawn: each its key and its cells (to [`GRID_ROWS`]).
fn grid_rows(block: &Value, data: Option<&Value>) -> Vec<(String, Vec<Value>)> {
    let Value::Array(rows) = prop(block, data, "rows") else { return Vec::new() };
    rows.iter()
        .take(GRID_ROWS)
        .enumerate()
        .map(|(i, row)| match row {
            Value::Object(map) => (map.get("key").map(said).filter(|k| !k.is_empty()).unwrap_or_else(|| i.to_string()), map.get("cells").and_then(Value::as_array).cloned().unwrap_or_default()),
            Value::Array(cells) => (i.to_string(), cells.clone()),
            other => (i.to_string(), vec![other.clone()]),
        })
        .collect()
}

/// What kind of thing Find matched.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Pin,
    Section,
    Block,
}

/// One thing of a pin's words that Find may match.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Thing {
    pub kind: Kind,
    /// Its words as shown, on one line.
    pub words: String,
    /// Its links' addresses, matched too though not shown.
    pub also: String,
    pub place: Place,
    /// The path of the block it is of (a file's at the foot, [`foot_path`]): with its kind and
    /// item, no other thing of the pin has the same, whatever its words.
    pub path: Vec<usize>,
    /// The section it is in (its title), where it is in one.
    pub section: Option<String>,
    /// The ids of the sections it is in, the nearest last.
    pub in_sections: Vec<String>,
    /// Which of its block's items it is, from 0 (a list's or steps' item, a facts', a grid's
    /// or a table's row, a command's line). None for a block whole, and for the label of steps
    /// or of a command.
    pub item: Option<usize>,
    lower: Lower,
    also_lower: String,
}

/// A thing's words in lowercase, which Find looks through, worked out once as they are
/// gathered.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Lower {
    text: String,
    /// Where in the words the character each byte of `text` came from starts. Empty where
    /// every character is as long in lowercase ("İ" is two bytes, and its lowercase three).
    from: Vec<u32>,
}

impl Lower {
    fn of(words: &str) -> Lower {
        let len = |c: char| c.to_lowercase().map(char::len_utf8).sum::<usize>();
        let from = if words.chars().all(|c| len(c) == c.len_utf8()) { Vec::new() } else { words.char_indices().flat_map(|(at, c)| std::iter::repeat_n(at as u32, len(c))).collect() };
        Lower { text: words.to_lowercase(), from }
    }

    /// Where `word` (lowercase, and not empty) first is in `words`, whose lowercase this is:
    /// bytes of `words`, to the end of each character it is in.
    fn span(&self, words: &str, word: &str) -> Option<(usize, usize)> {
        let at = self.text.find(word)?;
        if self.from.is_empty() {
            return Some((at, at + word.len()));
        }
        let last = self.from[at + word.len() - 1] as usize;
        Some((self.from[at] as usize, last + words[last..].chars().next().map_or(0, char::len_utf8)))
    }
}

/// A pin's words, gathered once a change of the pin for Find.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Gathered {
    /// Its title, then its blocks' things in its view's order, then its foot's files.
    pub things: Vec<Thing>,
    /// What the blocks in its grids' cells hold, whose words are their row's: no matches of
    /// their own, but where in a row a match is. Each by its path in the cell: the row's place
    /// and the column's after the grid's path, then the block's in the cell and its own.
    pub cells: Vec<Thing>,
    /// What of it folds, a grid's cells' too, in its view's order.
    pub folds: Vec<Fold>,
    /// What is drawn of it depends on which of its sections are folded: opened, one places a
    /// file that is else at the foot, or leaves what stands after it past [`MOST_BLOCKS`].
    pub by_folds: bool,
}

/// What a latch folds of a pin: a section with an id, or a list or steps with a `show`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Fold {
    pub path: Vec<usize>,
    /// Its id. A list may have none.
    pub id: Option<String>,
    /// It is in a grid's cell, where a block of one id is in every row.
    pub cell: bool,
    /// Of a list or steps, how many items show with it folded.
    pub shows: Option<usize>,
}

impl Fold {
    /// What folds of `block` itself, at `path` (`cell`: in a grid's cell).
    pub(super) fn of(block: &Value, path: &[usize], cell: bool) -> Option<Fold> {
        let (id, shows) = match kind_of(block) {
            "section" => (Some(section_fold(block)?), None),
            "list" | "steps" => (block.get("id").and_then(Value::as_str).filter(|id| is_id(id)), Some(shows(block)?)),
            _ => return None,
        };
        Some(Fold { path: path.to_vec(), id: id.map(str::to_owned), cell, shows })
    }
}

/// Which of `things`, in their paths' order, are of the block at `path`, not of the blocks it
/// holds.
fn of_path(things: &[Thing], path: &[usize]) -> std::ops::Range<usize> {
    things.partition_point(|t| t.path.as_slice() < path)..things.partition_point(|t| t.path.as_slice() <= path)
}

impl Gathered {
    /// Which of its things the block at `path` shows of itself, not of the blocks it holds.
    /// (Its view's order is its paths' own, so they are looked up, not looked for.)
    pub fn of_block(&self, path: &[usize]) -> std::ops::Range<usize> {
        let blocks = self.things.partition_point(|t| t.kind == Kind::Pin);
        let of = of_path(&self.things[blocks..], path);
        blocks + of.start..blocks + of.end
    }

    /// Which of [`Self::cells`] the block at `path` in a grid's cell shows of itself.
    pub fn of_cell_block(&self, path: &[usize]) -> std::ops::Range<usize> {
        of_path(&self.cells, path)
    }

    /// What a grid's row, a cell or a block of one holds, by its path.
    pub fn in_cells(&self, path: &[usize]) -> &[Thing] {
        let from = &self.cells[self.cells.partition_point(|t| t.path.as_slice() < path)..];
        &from[..from.partition_point(|t| t.path.starts_with(path))]
    }
}

/// How a pin is shown where it is gathered: the app's words in the person's language and
/// their own folds, or as `oa` says it ([`gather`]).
pub struct Shown<'a> {
    /// A section's title.
    pub title: &'a dyn Fn(&Value, Option<&Value>) -> String,
    /// A block of the view, or of a grid's cell, with the app's own words as they are drawn.
    pub block: &'a dyn for<'b> Fn(&'b Value) -> Cow<'b, Value>,
    pub folded: links::Folded<'a>,
}

/// What of `pin` Find matches, in its view's order: its title, each section's title, and each
/// block's words (a list's or steps' item, a grid's or a table's row, a facts row, a command's
/// line, each other block whole), folded parts too, then the files at its foot. They are the
/// words the app draws, to where it stops drawing: a link is one where the app makes it one,
/// to a place `pins`, the project's, have, and of the [`links::MOST_PIN_LINKS`] a pin has.
/// (Not a figure the app works out, a time, a chart's words nor a column's title.) What is in
/// a folded section is there as it is once that is opened, and what is after the section as
/// it is till then: a file only a folded section places is in both. `title` says a section's
/// title as it is shown; the pin is folded as it starts for everyone (in a grid's cell, as its
/// section says: [`starts_folded`]).
pub fn gather(pin: &PinInfo, pins: &[PinInfo], title: &dyn Fn(&Value, Option<&Value>) -> String) -> Gathered {
    let folded = |section: &Value, cell: Option<&[usize]>| if cell.is_some() { starts_folded(section) } else { pin.is_section_folded(section) };
    gather_shown(pin, pins, &Shown { title, block: &|block| Cow::Borrowed(block), folded: &folded })
}

/// [`gather`] of `pin` as `shown` shows it.
pub fn gather_shown(pin: &PinInfo, pins: &[PinInfo], shown: &Shown) -> Gathered {
    let mut out = Gathered::default();
    out.things.push(title_thing(pin));
    let known = links::known_in(pin, pins);
    let mut walk =
        Walk { pin, shown, known: &known, budget: links::MOST_PIN_LINKS, placed: Vec::new(), grids: 0, blocks: Blocks::after(0, MOST_FOLDED_BLOCKS), read: 0, out, sections: Vec::new(), foldable: 0 };
    walk.block(&pin.view, &mut Vec::new(), 0);
    for (nth, file) in pin.files.iter().enumerate() {
        if !walk.placed.contains(&file.key) {
            walk.push(Kind::Block, file_parts(file, None), WORDS, &foot_path(nth), Place::File(file.key.clone()), None);
        }
    }
    let past = walk.read > MOST_BLOCKS;
    let mut out = walk.out;
    out.by_folds |= past && out.folds.iter().any(|fold| fold.shows.is_none());
    out
}

/// A pin's title, as Find matches it.
pub fn title_thing(pin: &PinInfo) -> Thing {
    let words = one_line(&shown(&pin.title, MOST_LABEL, false).0);
    let lower = Lower::of(&words);
    Thing { kind: Kind::Pin, words, also: String::new(), place: Place::Title, path: Vec::new(), section: None, in_sections: Vec::new(), item: None, lower, also_lower: String::new() }
}

/// Whether every word of `words` (lowercase) is in `thing`'s words or its links' addresses,
/// as Find matches.
pub fn matches(thing: &Thing, words: &[String]) -> bool {
    !words.is_empty() && holds(thing, words) == words.len()
}

/// How many of `words` (lowercase) are in `thing`: what a match of its row has there.
pub fn holds(thing: &Thing, words: &[String]) -> usize {
    words.iter().filter(|w| thing.lower.text.contains(w.as_str()) || thing.also_lower.contains(w.as_str())).count()
}

/// Words of a thing as the app draws them in one place: how many characters it shows, whether
/// their line ends show (else they are taken out), and whether their links are links.
struct Part {
    words: String,
    most: usize,
    lines: bool,
    links: bool,
    /// They aren't drawn (the caption of a picture the pin hasn't), and take their links of
    /// the pin's all the same.
    undrawn: bool,
}

impl Part {
    fn plain(words: String, most: usize) -> Part {
        Part { words, most, lines: false, links: false, undrawn: false }
    }

    fn linked(words: String, most: usize) -> Part {
        Part { links: true, ..Part::plain(words, most) }
    }

    /// Words of any number of lines.
    fn text(words: String, most: usize) -> Part {
        Part { lines: true, ..Part::linked(words, most) }
    }

    fn drawn(self, drawn: bool) -> Part {
        Part { undrawn: !drawn, ..self }
    }
}

/// What a thing's parts have between them: a space, or, between a row's cells, a dot. (A
/// cell with no words keeps its place.)
const WORDS: &str = " ";
const CELLS: &str = " · ";

/// Whether `block`'s words are the app's (`"words": "app"`), which make no links.
fn app_words(block: &Value) -> bool {
    block.get("words").and_then(Value::as_str) == Some("app")
}

/// Words of a part as they are drawn, and its links' addresses.
struct Read {
    text: String,
    also: Vec<String>,
}

impl Read {
    fn blank(&self) -> bool {
        self.text.trim().is_empty()
    }
}

/// A pin walked as the app draws it: its blocks counted, its files placed and its links made
/// in the same order.
struct Walk<'a> {
    pin: &'a PinInfo,
    shown: &'a Shown<'a>,
    known: &'a dyn Fn(&links::Target) -> bool,
    /// The links the pin may still have.
    budget: usize,
    /// The keys of the files its blocks have placed.
    placed: Vec<String>,
    grids: usize,
    /// The blocks walked, and how many were read of them all, folded or not.
    blocks: Blocks,
    read: usize,
    out: Gathered,
    /// The sections around the block walked: each its title and id. And how many of them fold.
    sections: Vec<(String, Option<String>)>,
    foldable: usize,
}

impl Walk<'_> {
    /// `parts` read as they are drawn, in the order they are: what is a link in each is known
    /// once those before it have had theirs.
    fn read(&mut self, parts: impl IntoIterator<Item = Part>) -> Vec<Read> {
        let mut read = Vec::new();
        for part in parts {
            if !part.links {
                read.push(Read { text: one_line(&shown(&part.words, part.most, part.lines).0), also: Vec::new() });
                continue;
            }
            let found = links::linked(&part.words, part.most, part.lines, &mut self.budget, self.known);
            if !part.undrawn {
                read.push(Read { text: one_line(&found.text), also: found.links.iter().map(|l| l.target.said()).collect() });
            }
        }
        read
    }

    /// The thing the block at `path` has of `parts`, on one line with `between` between them:
    /// its item `item` where it is one. None where they have no words.
    fn thing(&self, kind: Kind, parts: &[Read], between: &str, path: &[usize], place: Place, item: Option<usize>) -> Option<Thing> {
        if parts.iter().all(Read::blank) {
            return None;
        }
        let words = parts.iter().filter(|part| between == CELLS || !part.blank()).map(|part| part.text.as_str()).collect::<Vec<_>>().join(between);
        let also = parts.iter().flat_map(|part| &part.also).map(String::as_str).collect::<Vec<_>>().join(" ");
        let section = self.sections.last().map(|(t, _)| t.clone());
        let in_sections = self.sections.iter().filter_map(|(_, id)| id.clone()).collect();
        let (lower, also_lower) = (Lower::of(&words), also.to_lowercase());
        Some(Thing { kind, words, also, place, path: path.to_vec(), section, in_sections, item, lower, also_lower })
    }

    /// A thing of the block at `path`, of its `parts` ([`Self::thing`]).
    fn push(&mut self, kind: Kind, parts: impl IntoIterator<Item = Part>, between: &str, path: &[usize], place: Place, item: Option<usize>) {
        let parts = self.read(parts);
        let thing = self.thing(kind, &parts, between, path, place, item);
        self.out.things.extend(thing);
    }

    /// The same of what is at `path` in a grid's cell: its words are also its `row`'s.
    fn push_cell(&mut self, kind: Kind, parts: impl IntoIterator<Item = Part>, path: &[usize], item: Option<usize>, row: &mut Vec<Read>) {
        let parts = self.read(parts);
        let thing = self.thing(kind, &parts, WORDS, path, Place::Block(path.to_vec()), item);
        self.out.cells.extend(thing);
        row.extend(parts.into_iter().filter(|part| !part.blank()));
    }

    /// One more block, `depth` deep: whether the app draws it.
    fn counted(&mut self, depth: usize) -> bool {
        self.read += 1;
        self.blocks.one(depth)
    }

    /// Into the section `block` at `path` (`cell`: in a grid's cell), whose title is `title`:
    /// what to give to [`Self::leave`] once what is in it has been walked.
    fn enter(&mut self, block: &Value, path: &[usize], cell: bool, title: String) -> (Option<usize>, usize) {
        let fold = Fold::of(block, path, cell);
        let id = fold.as_ref().and_then(|fold| fold.id.clone());
        let folded = fold.is_some() && (self.shown.folded)(block, cell.then_some(path));
        self.foldable += usize::from(fold.is_some());
        self.out.folds.extend(fold);
        self.sections.push((title, id));
        (self.blocks.enter(folded), self.placed.len())
    }

    fn leave(&mut self, (folded, placed): (Option<usize>, usize)) {
        self.foldable -= usize::from(self.sections.pop().is_some_and(|(_, id)| id.is_some()));
        // (A file placed in it is at the foot while it is folded.)
        if folded.is_some() {
            self.placed.truncate(placed);
        }
        self.blocks.leave(folded);
    }

    fn block(&mut self, block: &Value, path: &mut Vec<usize>, depth: usize) {
        if !self.counted(depth) {
            return;
        }
        let data = Some(&self.pin.data);
        let shown = (self.shown.block)(block);
        let block = shown.as_ref();
        let app = app_words(block);
        let here = |path: &[usize]| Place::Block(path.to_vec());
        match kind_of(block) {
            "column" | "row" => {
                for (i, child) in block.get("children").and_then(Value::as_array).into_iter().flatten().enumerate() {
                    if !left_out(child, data) {
                        path.push(i);
                        self.block(child, path, depth + 1);
                        path.pop();
                    }
                }
            }
            "section" => {
                // (In itself: with it folded, its own title and line still show.)
                let title = (self.shown.title)(block, data);
                let folded = self.enter(block, path, false, title.clone());
                self.push(Kind::Section, [Part::plain(title, MOST_LABEL)], WORDS, path, here(path), None);
                self.push(Kind::Block, [Part::plain(prop_text(block, data, "detail"), MOST_ITEM)], WORDS, path, here(path), None);
                for (i, child) in block.get("children").and_then(Value::as_array).into_iter().flatten().enumerate() {
                    path.push(i);
                    self.block(child, path, depth + 1);
                    path.pop();
                }
                self.leave(folded);
            }
            kind @ ("list" | "steps") => {
                self.out.folds.extend(Fold::of(block, path, false));
                if kind == "steps" {
                    self.push(Kind::Block, steps_label(block, data), WORDS, path, here(path), None);
                }
                for (i, item) in items_of(block, data, "items").iter().take(MOST_LIST_ITEMS).enumerate() {
                    self.push(Kind::Block, links_of(item_parts(item, kind), app), WORDS, path, here(path), Some(i));
                }
            }
            "facts" => {
                for (i, row) in facts_of(block, data).into_iter().take(MOST_FACTS).enumerate() {
                    self.push(Kind::Block, links_of(facts_parts(row), app), WORDS, path, here(path), Some(i));
                }
            }
            "command" => {
                self.push(Kind::Block, [Part::plain(prop_text(block, data, "label"), MOST_LABEL)], WORDS, path, here(path), None);
                for (i, line) in command_lines(&prop_text(block, data, "command")).0.into_iter().enumerate() {
                    self.push(Kind::Block, [line_part(line)], WORDS, path, here(path), Some(i));
                }
            }
            "table" => {
                for (i, cells) in table_rows(block, data).into_iter().enumerate() {
                    self.push(Kind::Block, cells.into_iter().map(|cell| Part::plain(cell, MOST_ITEM)), CELLS, path, Place::TableRow(path.clone(), i), Some(i));
                }
            }
            "grid" => {
                let at = self.grids;
                self.grids += 1;
                for (i, (key, cells)) in grid_rows(block, data).into_iter().enumerate() {
                    let mut row = Vec::new();
                    self.cells(block, data, (i, &cells), path, depth, &mut row);
                    let row = self.thing(Kind::Block, &row, CELLS, path, Place::GridRow(at, key), Some(i));
                    self.out.things.extend(row);
                }
                // (Grids in its cells count after it, as the app numbers them.)
                self.grids += grids_in_cells(block, data, depth);
            }
            _ => {
                let parts = links_of(self.block_parts(block, data), app);
                self.push(Kind::Block, parts, WORDS, path, here(path), None);
            }
        }
    }

    /// The words of a block that is one thing to Find, each as it is drawn.
    fn block_parts(&mut self, block: &Value, data: Option<&Value>) -> Vec<Part> {
        let of = |key: &str| prop_text(block, data, key);
        let pin = self.pin;
        let has = |key: &str| pin.pictures.iter().any(|picture| picture.key == key);
        match kind_of(block) {
            "text" => vec![Part::text(of("text"), MOST_TEXT)],
            "heading" => vec![Part::linked(of("text"), MOST_LABEL)],
            "callout" => vec![Part::linked(of("title"), MOST_LABEL), Part::text(of("text"), MOST_TEXT)],
            "stat" => vec![Part::plain(of("label"), MOST_LABEL), Part::plain(of("value"), MOST_LABEL), Part::plain(of("unit"), MOST_LABEL), Part::plain(of("detail"), MOST_ITEM)],
            "picture" => vec![Part::linked(of("caption"), MOST_ITEM).drawn(has(&of("picture")))],
            "pictures" => {
                let from = if matches!(block.get("items"), Some(Value::String(_))) { None } else { data };
                let of = |item: &Value, key: &str| item.get(key).map(|v| said(&bound_value(from, v))).unwrap_or_default();
                match prop(block, data, "items") {
                    Value::Array(items) => items.iter().take(crate::PIN_PICTURES_MOST).map(|item| Part::linked(of(item, "caption"), MOST_ITEM).drawn(has(&of(item, "picture")))).collect(),
                    _ => Vec::new(),
                }
            }
            "file" => {
                let note = block.get("note").is_some().then(|| of("note"));
                match pin.files.iter().find(|file| file.key == of("file")) {
                    Some(file) => {
                        self.placed.push(file.key.clone());
                        self.out.by_folds |= self.foldable > 0;
                        file_parts(file, note)
                    }
                    None => note.map(|note| Part::text(note, crate::files::NOTE_MAX).drawn(false)).into_iter().collect(),
                }
            }
            "progress" => vec![Part::plain(of("label"), MOST_LABEL), Part::plain(of("detail"), MOST_ITEM)],
            "tick" => vec![Part::plain(of("label"), MOST_ITEM), Part::plain(of("detail"), MOST_ITEM)],
            // (Its action, where it has no label.)
            "button" => vec![Part::plain(Some(of("label")).filter(|label| !label.is_empty()).unwrap_or_else(|| super::button_action(block, data)), MOST_LABEL)],
            "divider" | "time" | "field" | "checkbox" | "select" | "attach" => vec![Part::plain(of("label"), MOST_LABEL)],
            _ => Vec::new(),
        }
    }

    /// The `cells` of the `nth` row of the grid `block` at `path`, in the order they are drawn:
    /// each words, a block's or blocks', which are its `row`'s.
    fn cells(&mut self, block: &Value, data: Option<&Value>, (nth, cells): (usize, &[Value]), path: &mut Vec<usize>, depth: usize, row: &mut Vec<Read>) {
        let (app, data) = (app_words(block), cells_data(block, data));
        path.push(nth);
        for (column, cell) in cells.iter().take(across(block)).enumerate() {
            path.push(column);
            // (Words with a look of their own are a text block, as the app draws them.)
            let words = cell.as_object().filter(|map| !map.contains_key("type")).map(|map| {
                let mut words = map.clone();
                words.insert("type".into(), Value::String("text".into()));
                Value::Object(words)
            });
            let held = match cell {
                Value::Array(blocks) => blocks.as_slice(),
                Value::Object(_) => std::slice::from_ref(words.as_ref().unwrap_or(cell)),
                _ => &[],
            };
            for (i, held) in held.iter().take(CELL_BLOCKS).enumerate() {
                path.push(i);
                self.in_cell(held, data, path, depth + 1, row);
                path.pop();
            }
            if !matches!(cell, Value::Null | Value::Array(_) | Value::Object(_)) {
                self.push_cell(Kind::Block, links_of(vec![Part::text(said(&bound_value(data, cell)), MOST_TEXT)], app), path, None, row);
            }
            path.pop();
        }
        path.pop();
    }

    /// The words of the block at `path` in a grid's cell, which are its `row`'s.
    fn in_cell(&mut self, block: &Value, data: Option<&Value>, path: &mut Vec<usize>, depth: usize, row: &mut Vec<Read>) {
        if !self.counted(depth) {
            return;
        }
        let shown = (self.shown.block)(block);
        let block = shown.as_ref();
        let app = app_words(block);
        match kind_of(block) {
            kind @ ("column" | "row" | "section") => {
                let section = kind == "section";
                let folded = section.then(|| {
                    let title = (self.shown.title)(block, data);
                    let folded = self.enter(block, path, true, title.clone());
                    self.push_cell(Kind::Section, [Part::plain(title, MOST_LABEL)], path, None, row);
                    self.push_cell(Kind::Block, [Part::plain(prop_text(block, data, "detail"), MOST_ITEM)], path, None, row);
                    folded
                });
                for (i, child) in block.get("children").and_then(Value::as_array).into_iter().flatten().enumerate() {
                    if section || !left_out(child, data) {
                        path.push(i);
                        self.in_cell(child, data, path, depth + 1, row);
                        path.pop();
                    }
                }
                if let Some(folded) = folded {
                    self.leave(folded);
                }
            }
            kind @ ("list" | "steps") => {
                self.out.folds.extend(Fold::of(block, path, true));
                if kind == "steps" {
                    self.push_cell(Kind::Block, steps_label(block, data), path, None, row);
                }
                for (i, item) in items_of(block, data, "items").iter().take(MOST_LIST_ITEMS).enumerate() {
                    self.push_cell(Kind::Block, links_of(item_parts(item, kind), app), path, Some(i), row);
                }
            }
            "facts" => {
                for (i, facts) in facts_of(block, data).into_iter().take(MOST_FACTS).enumerate() {
                    self.push_cell(Kind::Block, links_of(facts_parts(facts), app), path, Some(i), row);
                }
            }
            "command" => {
                self.push_cell(Kind::Block, [Part::plain(prop_text(block, data, "label"), MOST_LABEL)], path, None, row);
                for (i, line) in command_lines(&prop_text(block, data, "command")).0.into_iter().enumerate() {
                    self.push_cell(Kind::Block, [line_part(line)], path, Some(i), row);
                }
            }
            "table" => {
                for (i, cells) in table_rows(block, data).into_iter().enumerate() {
                    self.push_cell(Kind::Block, cells.into_iter().map(|cell| Part::plain(cell, MOST_ITEM)), path, Some(i), row);
                }
            }
            "grid" => {
                for (i, (_, cells)) in grid_rows(block, data).into_iter().enumerate() {
                    self.cells(block, data, (i, &cells), path, depth, row);
                }
            }
            _ => {
                let parts = links_of(self.block_parts(block, data), app);
                self.push_cell(Kind::Block, parts, path, None, row);
            }
        }
    }
}

/// A block's `parts`, with no links where its words are the app's.
fn links_of(mut parts: Vec<Part>, app: bool) -> Vec<Part> {
    if app {
        parts.iter_mut().for_each(|part| part.links = false);
        parts.retain(|part| !part.undrawn);
    }
    parts
}

/// The words of an item of a `kind`: a list's, or steps', which say who does each.
fn item_parts(item: &Value, kind: &str) -> Vec<Part> {
    let Value::Object(map) = item else { return vec![Part::linked(said(item), MOST_ITEM)] };
    let of = |key: &str| map.get(key).map(said).unwrap_or_default();
    let mut parts = vec![Part::linked(of("text"), MOST_ITEM), Part::linked(of("detail"), MOST_ITEM)];
    if kind == "steps" {
        parts.push(Part::plain(of("who"), MOST_LABEL));
    }
    parts
}

/// A facts row's key and value.
fn facts_parts((key, value): (String, String)) -> Vec<Part> {
    vec![Part::plain(key, MOST_LABEL), Part::linked(value, MOST_ITEM)]
}

/// The label over a `steps` block's bar, where it has steps and its bar is drawn.
fn steps_label(block: &Value, data: Option<&Value>) -> Option<Part> {
    let bar = block.get("bar") != Some(&Value::Bool(false)) && !items_of(block, data, "items").is_empty();
    bar.then(|| Part::plain(prop_text(block, data, "label"), MOST_LABEL))
}

/// A pin's file as its row says it: its name, and its note (`note`, a block's, in place of
/// its own).
fn file_parts(file: &PinFile, note: Option<String>) -> Vec<Part> {
    vec![Part::plain(file.name.clone(), FILE_NAME), Part::text(note.unwrap_or_else(|| file.note.clone()), crate::files::NOTE_MAX)]
}

/// A command's line, whole.
fn line_part(line: &str) -> Part {
    let line = command_line(line);
    let most = line.chars().count();
    Part::plain(line, most)
}

/// A table's rows as they are drawn, each its cells in its columns' order (to
/// [`MOST_TABLE_ROWS`]).
fn table_rows(block: &Value, data: Option<&Value>) -> Vec<Vec<String>> {
    let keys: Vec<String> = block
        .get("columns")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|c| match c {
            Value::Object(map) => map.get("key").map(said).unwrap_or_else(|| map.get("title").map(said).unwrap_or_default().to_lowercase()),
            other => said(other).to_lowercase(),
        })
        .collect();
    let Value::Array(rows) = prop(block, data, "rows") else { return Vec::new() };
    if keys.is_empty() {
        return Vec::new();
    }
    let cells = |row: &Value| match row {
        Value::Array(cells) => cells.iter().take(keys.len()).map(said).collect(),
        Value::Object(map) => keys.iter().map(|k| map.get(k).map(said).unwrap_or_default()).collect(),
        other => vec![said(other)],
    };
    rows.iter().take(MOST_TABLE_ROWS).map(cells).collect()
}

/// Words on one line: line ends and tabs as spaces.
fn one_line(words: &str) -> String {
    words.chars().map(|c| if matches!(c, '\n' | '\t' | '\r') { ' ' } else { c }).collect()
}

/// A result of Find.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct Found {
    pub pin: String,
    pub kind: Kind,
    /// What matched, on one line.
    pub words: String,
    /// Each word's matches in `words`, in order (bytes).
    pub spans: Vec<(usize, usize)>,
    pub place: Place,
    /// The section it is in (its title), where it is in one.
    pub section: Option<String>,
    /// Its pin is resolved.
    pub resolved: bool,
}

/// What every word of `query` (split at spaces, any case) occurs in, each within one thing:
/// pins and sections first, then what is in the pins, each in the outline's order and then
/// the view's. At most [`MOST_FOUND`] + 1, so a caller can say there were more. `pins` are
/// the outline's pins with what was gathered of each.
pub fn find<'a>(pins: impl IntoIterator<Item = (&'a PinInfo, &'a Gathered)>, query: &str, stop: &dyn Fn() -> bool) -> Vec<Found> {
    let words: Vec<String> = query.split_whitespace().map(str::to_lowercase).collect();
    if words.is_empty() {
        return Vec::new();
    }
    // (Each no longer than is given: many of one kind take no other's place.)
    let (mut titles, mut sections, mut inside) = (Vec::new(), Vec::new(), Vec::new());
    for (pin, gathered) in pins {
        if stop() || titles.len() > MOST_FOUND {
            break;
        }
        let resolved = pin.resolved.is_some();
        for thing in gathered.things.iter().filter(|thing| matches(thing, &words)) {
            let to = match thing.kind {
                Kind::Pin => &mut titles,
                Kind::Section => &mut sections,
                Kind::Block => &mut inside,
            };
            if to.len() > MOST_FOUND {
                continue;
            }
            // (Where each word is in the words as shown: a match only in an address bolds
            // nothing.)
            let spans = words.iter().filter_map(|w| thing.lower.span(&thing.words, w)).collect();
            to.push(Found { pin: pin.name.clone(), kind: thing.kind, words: thing.words.clone(), spans, place: thing.place.clone(), section: thing.section.clone(), resolved });
        }
    }
    titles.into_iter().chain(sections).chain(inside).take(MOST_FOUND + 1).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn pin(name: &str, view: Value, data: Value) -> PinInfo {
        serde_json::from_value(json!({ "tree_id": "t", "name": name, "title": name, "owner": "lead", "view": view, "data": data, "created_at": 1, "updated_at": 2, "data_updated_at": 3, "wide": false })).unwrap()
    }

    /// The outline as `oa pin outline` says it: the board's groups in its order (no band,
    /// the bands, Resolved last), each pin with its look and its thread counted for the
    /// reader, and the first level's titled sections with their marks (one of the four) and
    /// folds. Faults caught: an outline that disagrees with the board's order, a resolved
    /// pin among the working ones, a reader's own comment counted as new to them, a mark
    /// outside the four drawn, new comments counted in a thread that is resolved.
    #[test]
    fn the_outline_follows_the_board_and_counts_the_readers_new_comments() {
        let board = json!({ "type": "column", "children": [
            { "type": "section", "id": "doing", "title": "In flight", "mark": "doing", "collapsed": true, "children": [] },
            { "type": "text", "text": "between" },
            { "type": "section", "title": "Review", "mark": "great", "children": [{ "type": "section", "id": "deep", "title": "Not first level" }] },
            { "type": "section", "id": "untitled", "mark": "waiting" },
        ]});
        let mut inband = pin("board", board, json!({}));
        let reader = crate::pin_board::Reader::Agent("cm-lead".into());
        inband.band = Some("Release".into());
        inband.emphasis = Some("strong".into());
        inband.thread = Some(crate::pin_board::PinThread {
            comments: [(1, "dana"), (2, "cm-lead"), (3, "dana")].map(|(id, by)| crate::pin_board::PinThreadEntry { id, by: by.into(), agent: by == "cm-lead", deleted: false }).to_vec(),
            resolved: None,
            seen: [(reader.key(), 1)].into(),
        });
        let mut done = pin("done", json!({ "type": "text", "text": "x" }), json!({}));
        done.resolved = Some(crate::pin_board::PinResolved { by: "dana".into(), at: 9 });
        done.thread = inband.thread.clone().map(|thread| crate::pin_board::PinThread { resolved: done.resolved.clone(), ..thread });
        let loose = pin("loose", json!({ "type": "text", "text": "x" }), json!({}));
        let bands = [crate::pin_board::PinBand { name: "Release".into(), folded: true, folded_by: Default::default() }];
        let o = outline(&[done, inband, loose], &bands, Some(&reader), &plain_title);
        let groups: Vec<(Option<&str>, bool, Vec<&str>)> = o.groups.iter().map(|g| (g.band.as_deref(), g.resolved, g.pins.iter().map(|p| p.name.as_str()).collect())).collect();
        assert_eq!(groups, [(None, false, vec!["loose"]), (Some("Release"), false, vec!["board"]), (None, true, vec!["done"])]);
        assert!(o.groups[1].folded);
        let board = &o.groups[1].pins[0];
        assert_eq!((board.emphasis.as_deref(), board.comments, board.new_comments), (Some("strong"), 3, 1));
        let done = &o.groups[2].pins[0];
        assert_eq!((done.comments, done.new_comments, done.thread_resolved), (3, 0, true));
        let sections: Vec<(&str, Option<&str>, bool)> = board.sections.iter().map(|s| (s.title.as_str(), s.mark.as_deref(), s.folded)).collect();
        assert_eq!(sections, [("In flight", Some("doing"), true), ("Review", None, false), ("untitled", Some("waiting"), false)]);
    }

    /// A section in a grid's cell is folded as it says itself, whatever the pin keeps of one of
    /// that id elsewhere in it: the file it places is in its row, and not at the pin's foot too.
    /// (Fault: `oa pin find` gave a file twice, once where no page has it.)
    #[test]
    fn a_section_in_a_grids_cell_is_not_folded_by_anothers_id() {
        let log = |block: Value| json!({ "type": "section", "id": "log", "title": "Log", "children": [block] });
        let grid = json!({ "type": "grid", "columns": [{}], "rows": [[[log(json!({ "type": "file", "file": "map" }))]]] });
        let mut p = pin("jobs", json!({ "type": "column", "children": [log(json!({ "type": "text", "text": "Quiet" })), grid] }), json!({}));
        p.files = vec![serde_json::from_value(json!({ "key": "map", "item_id": "i-map", "name": "map.pdf", "size": 4, "sha256": "", "note": "", "at_ms": 1, "by": "b-x" })).unwrap()];
        p.folds.insert("log".into(), true);
        let found = find([(&p, &gather(&p, &[], &plain_title))], "map.pdf", &|| false);
        assert_eq!(found.iter().map(|f| f.place.clone()).collect::<Vec<_>>(), [Place::GridRow(0, "0".into())]);
    }

    /// What Find matches, as the app and `oa pin find` show it: every word within one thing,
    /// any case; a link's address though it isn't shown; folded parts; pins and sections
    /// before what is in them; a grid's row named by its key; never more than 201. Faults
    /// caught: a hit across two blocks shown as one, an address that can't be found, a
    /// folded section's words missed, results without end, a span a byte or more past its
    /// word after a letter whose lowercase is longer, a match in a table's row past those the
    /// app draws, which Find then went to and showed nothing.
    #[test]
    fn find_matches_every_word_within_one_thing() {
        let view = json!({ "type": "column", "children": [
            { "type": "section", "id": "sheet", "title": "Sheet order", "collapsed": true, "children": [
                { "type": "text", "text": "Check each proof before we order the paper." },
                { "type": "text", "text": "See [the rule](https://example.org/upgrade-rule)." },
            ] },
            { "type": "grid", "columns": [{ "title": "Proof" }], "rows": [{ "key": "map", "cells": ["Map insert proof"] }] },
            { "type": "list", "items": ["proof", "order"] },
        ]});
        let p = pin("print", view, json!({}));
        let mut p2 = pin("proofs", json!({ "type": "text", "text": "nothing" }), json!({}));
        p2.title = "Print proofs".into();
        let (g, g2) = (gather(&p, &[], &plain_title), gather(&p2, &[], &plain_title));
        let found = find([(&p2, &g2), (&p, &g)], "PROOF order", &|| false);
        let said: Vec<(Kind, &str)> = found.iter().map(|f| (f.kind, f.words.as_str())).collect();
        assert_eq!(said, [(Kind::Block, "Check each proof before we order the paper.")]);
        assert_eq!(found[0].section.as_deref(), Some("Sheet order"));
        let found = find([(&p2, &g2), (&p, &g)], "proof", &|| false);
        assert_eq!(found[0], Found { pin: "proofs".into(), kind: Kind::Pin, words: "Print proofs".into(), spans: vec![(6, 11)], place: Place::Title, section: None, resolved: false });
        assert!(found.iter().any(|f| f.place == Place::GridRow(0, "map".into())));
        assert_eq!(find([(&p, &g)], "upgrade-rule", &|| false)[0].words, "See the rule.");
        // (A project's sections of the same words are no reason to leave a pin's title out.)
        let sections = pin("sections", json!({ "type": "column", "children": (0..=MOST_FOUND).map(|i| json!({ "type": "section", "title": format!("Proof {i}") })).collect::<Vec<_>>() }), json!({}));
        let gs = gather(&sections, &[], &plain_title);
        let found = find([(&sections, &gs), (&p2, &g2)], "proof", &|| false);
        assert_eq!((found[0].pin.as_str(), found[0].kind, found.len()), ("proofs", Kind::Pin, MOST_FOUND + 1), "a pin's title after many sections isn't found");
        let many = pin("many", json!({ "type": "list", "items": (0..60).map(|i| format!("proof {i}")).collect::<Vec<_>>() }), json!({}));
        let gm = gather(&many, &[], &plain_title);
        let pins: Vec<(&PinInfo, &Gathered)> = (0..5).map(|_| (&many, &gm)).collect();
        assert_eq!(find(pins, "proof", &|| false).len(), MOST_FOUND + 1);

        // (Words whose lowercase is longer, and a table with more rows than are drawn.)
        let turkish = pin("tr", json!({ "type": "text", "text": "İstanbul: ÖDEME SERVİSİ" }), json!({}));
        let g = gather(&turkish, &[], &plain_title);
        let bold = |query: &str| -> Vec<String> { find([(&turkish, &g)], query, &|| false).iter().flat_map(|f| f.spans.iter().map(|(a, b)| f.words[*a..*b].to_owned())).collect() };
        assert_eq!((bold("ödeme"), bold("i"), bold("servi")), (vec!["ÖDEME".to_owned()], vec!["İ".to_owned()], vec!["SERVİ".to_owned()]));
        let rows: Vec<Value> = (0..MOST_TABLE_ROWS + 1).map(|i| json!([format!("row-{i}.")])).collect();
        let table = pin("table", json!({ "type": "table", "columns": ["Name"], "rows": rows }), json!({}));
        let g = gather(&table, &[], &plain_title);
        let found = |n: usize| find([(&table, &g)], &format!("row-{n}."), &|| false).len();
        assert_eq!((found(MOST_TABLE_ROWS - 1), found(MOST_TABLE_ROWS)), (1, 0), "a row that isn't drawn is found");
    }

    /// A pin's words are found, and copied as text, as the app draws them: each place with its
    /// own limit, its line ends and its links, and nothing it doesn't draw. Faults caught: the
    /// last word of a line joined to the first of the next ("redwood" found in "red" over
    /// "wood", and copied so), a table's last column missed after two long cells, words of a
    /// cell past where the app cuts it found, a table's cell read as a link it isn't, a file's
    /// own note or a picture's caption missed; a match in words drawn nowhere (the caption of a
    /// picture and the note of a file the pin hasn't, who does a list's item); and what is drawn
    /// never found: a file at the pin's foot, a command, the label of steps, a table or a grid
    /// in a grid's cell.
    #[test]
    fn find_reads_each_place_as_the_app_draws_it() {
        let long = |last: &str| format!("{}{last}", "x".repeat(MOST_ITEM - last.len()));
        let view = json!({ "type": "column", "children": [
            { "type": "text", "text": "red\nwood" },
            { "type": "grid", "columns": ["Words"], "rows": [["blue\nbell"]] },
            { "type": "table", "columns": ["A", "B", "C"], "rows": [[long(""), long(""), "third"], [format!("{}past", long("")), "", "[link](https://example.org/a)"]] },
            { "type": "file", "file": "log" },
            { "type": "pictures", "items": [{ "picture": "one", "caption": "Before" }, { "picture": "gone", "caption": "Lost" }, { "picture": "two", "caption": "After" }] },
            { "type": "picture", "picture": "gone", "caption": "Lost too" },
            { "type": "file", "file": "gone", "note": "Lost as well" },
            { "type": "list", "items": [{ "text": "Fold the paper", "who": "Ana" }] },
            { "type": "steps", "label": "Sheet order", "items": [{ "text": "Print it", "who": "Bo" }] },
            { "type": "command", "label": "By hand", "command": "lpr map.pdf\n\tlpq\n\n" },
            { "type": "grid", "columns": ["Runs"], "rows": [
                [{ "type": "table", "columns": ["Press"], "rows": [["Heidelberg"]] }],
                [[{ "type": "grid", "columns": ["Ink"], "rows": [["Cyan"]] }, { "type": "command", "command": "lpstat" }]],
            ] },
        ]});
        let mut p = pin("p", view, json!({}));
        let file = |key: &str, note: &str| {
            serde_json::from_value(json!({ "key": key, "item_id": key, "name": format!("{key}.txt"), "size": 1, "note": note, "sha256": "", "at_ms": 1, "by": "lead" })).unwrap()
        };
        p.files = vec![file("log", "The night's log"), file("proof", "The proof to read")];
        p.pictures = ["one", "two"].map(|key| serde_json::from_value(json!({ "key": key, "item_id": key, "name": "a.png", "size": 1, "sha256": "", "width": 1, "height": 1 })).unwrap()).to_vec();
        let g = gather(&p, &[], &plain_title);
        let found = |query: &str| find([(&p, &g)], query, &|| false).len();
        for (query, times) in [("redwood", 0), ("red wood", 1), ("bluebell", 0), ("blue bell", 1), ("third", 1), ("past", 0), ("[link](https", 1), ("night", 1), ("before after", 1)] {
            assert_eq!(found(query), times, "{query}");
        }
        for (query, times) in
            [("lost", 0), ("ana", 0), ("bo", 1), ("sheet", 1), ("by hand", 1), ("lpr map.pdf", 1), ("lpq", 1), ("heidelberg", 1), ("cyan lpstat", 1), ("log.txt", 1), ("proof.txt read", 1)]
        {
            assert_eq!(found(query), times, "{query}");
        }
        let last = g.things.last().unwrap();
        assert_eq!((last.words.as_str(), &last.place), ("proof.txt The proof to read", &Place::File("proof".into())), "the file no block places, after them all");
        // (Each block's own things are looked up by its path.)
        let of = |path: &[usize]| g.things[g.of_block(path)].iter().map(|t| t.item).collect::<Vec<_>>();
        assert_eq!((of(&[]), of(&[0]), of(&[2]), of(&[9]), of(&foot_path(1))), (vec![], vec![None], vec![Some(0), Some(1)], vec![None, Some(0), Some(1)], vec![None]));
    }

    /// Find ends where the app stops drawing, and a link is one to it where the app makes it
    /// one. Faults caught: a link to a pin the project hasn't found by its words alone, though
    /// all of it is drawn as written, or by that writing once the pin is there; the same of a
    /// link past the 500 a pin may have, those of a picture's caption that isn't drawn counted;
    /// a match in a block after a grid whose cells hold all that are drawn; none in a block, nor
    /// a link to a section, after a long section that is folded, which isn't drawn.
    #[test]
    fn find_ends_where_the_app_stops_drawing() {
        let found = |p: &PinInfo, pins: &[PinInfo], query: &str| find([(p, &gather(p, pins, &plain_title))], query, &|| false).len();
        let start = pin("start", json!({ "type": "text", "text": "See [the paper](pin:print)." }), json!({}));
        let print = pin("print", json!({ "type": "text", "text": "A4" }), json!({}));
        let pins = [start.clone(), print];
        assert_eq!((found(&start, &pins[..1], "paper](pin:print"), found(&start, &pins, "paper](pin:print")), (1, 0));
        assert_eq!(found(&start, &pins, "pin:print"), 1, "where it goes");

        let links = |from: usize, n: usize| (from..from + n).map(|i| format!("[n{i}](https://example.org/{i})")).collect::<Vec<_>>().join(" ");
        let mut children: Vec<Value> = (0..9).map(|i| json!({ "type": "text", "text": links(i * 50, 50) })).collect();
        children.push(json!({ "type": "picture", "picture": "gone", "caption": links(450, 10) }));
        children.push(json!({ "type": "text", "text": links(460, 41) }));
        let many = pin("many", json!({ "type": "column", "children": children }), json!({}));
        assert_eq!((found(&many, &[], "[n499](https"), found(&many, &[], "[n500](https")), (0, 1), "the 500th link, and the one after it");

        let words = |i: usize| json!({ "type": "text", "text": format!("cell {i}.") });
        let rows: Vec<Value> = (0..GRID_ROWS).map(|r| json!([(0..CELL_BLOCKS).map(|b| words(r * CELL_BLOCKS + b)).collect::<Vec<_>>()])).collect();
        let full = pin("full", json!({ "type": "column", "children": [{ "type": "grid", "columns": ["Runs"], "rows": rows }, { "type": "text", "text": "After it all" }] }), json!({}));
        // (The column and the grid are two of them.)
        assert_eq!((found(&full, &[], "397."), found(&full, &[], "398."), found(&full, &[], "after")), (1, 0, 0));

        // (398 lines in a section, in another: with the column and the two, one more than all.)
        let log = |outer: bool, inner: bool| {
            let lines: Vec<Value> = (0..398).map(|i| json!({ "type": "text", "text": format!("line {i}.") })).collect();
            let inner = json!({ "type": "section", "id": "log", "title": "Log", "collapsed": inner, "children": lines });
            let children = json!([
                { "type": "section", "id": "nights", "title": "Nights", "collapsed": outer, "children": [inner, { "type": "text", "text": "Robin" }] },
                { "type": "section", "id": "last", "title": "Last", "children": [{ "type": "text", "text": "Finch, as [here](#last)" }] },
            ]);
            pin("log", json!({ "type": "column", "children": children }), json!({}))
        };
        for (outer, inner, robin, finch) in [(true, true, 1, 1), (false, true, 1, 1), (true, false, 0, 1), (false, false, 0, 0)] {
            let log = log(outer, inner);
            assert_eq!((found(&log, &[], "robin"), found(&log, &[], "finch")), (robin, finch), "the outer folded: {outer}, the inner: {inner}");
            assert_eq!((found(&log, &[], "line 396."), found(&log, &[], "here](")), (1, 0), "the outer folded: {outer}, the inner: {inner}");
        }
    }

    /// A file that only a folded section places is in both places, as the app draws it: at the
    /// pin's foot with its own note, and in the section with the section's once that is opened.
    /// Open, it is in the section alone. (Fault: found by the note that isn't drawn, and not by
    /// the one that is.)
    #[test]
    fn a_file_in_a_folded_section_is_found_at_the_foot_too() {
        let found = |folded: bool, query: &str| {
            let view = json!({ "type": "section", "id": "maps", "title": "Maps", "collapsed": folded, "children": [{ "type": "file", "file": "map", "note": "Robin" }] });
            let mut p = pin("p", view, json!({}));
            p.files = vec![serde_json::from_value(json!({ "key": "map", "item_id": "map", "name": "map.pdf", "size": 1, "note": "Finch", "sha256": "", "at_ms": 1, "by": "lead" })).unwrap()];
            find([(&p, &gather(&p, &[], &plain_title))], query, &|| false).iter().map(|f| f.section.clone()).collect::<Vec<_>>()
        };
        let maps = Some("Maps".to_owned());
        assert_eq!((found(true, "finch"), found(true, "robin")), (vec![None], vec![maps.clone()]));
        assert_eq!((found(false, "finch"), found(false, "robin")), (vec![], vec![maps]));
    }
}
