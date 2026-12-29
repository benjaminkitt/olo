//! The controls of a pin's view that a person fills in: its fields, check boxes and selects,
//! whose values a press of its buttons sends by their ids. How many blocks of a pin an app
//! draws depends on its layout (a narrow grid leaves out its blank cells, a row's buttons
//! give way to the words of their press), so each app says here which controls it drew, and
//! what it knows of the sections it drew folded.

use std::collections::{BTreeMap, BTreeSet, btree_map::Entry};
use std::sync::Arc;

use serde_json::Value;

use super::links::{Folded, Stands};
use super::{AttachBlock, Blocks, CELL_BLOCKS, GRID_COLUMNS, GRID_ROWS, MOST_BLOCKS, blank_cell, kind_of, left_out, lookup, path_alone, prop_flag, said, section_fold};

/// The most blocks read of all a pin's folded sections: as many as its view and its data
/// hold, of 16 bytes at the least, so that only grids that read the same rows over and over
/// come to it.
const MOST_READ: usize = crate::PIN_MAX_BYTES / 8;

/// What a pin asks for, by the controls' ids: those an app drew ([`Self::add`]), and those in
/// the sections it drew folded ([`Self::add_folded`]).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Controls {
    /// Each field, and whether its words stay once a press sends them (`"keep": true`).
    pub fields: BTreeMap<String, bool>,
    pub checks: BTreeSet<String>,
    /// File controls in the order they appear on the pin.
    pub attachments: Vec<AttachBlock>,
    /// Each select's options, as a press says them.
    pub selects: BTreeMap<String, Arc<BTreeSet<String>>>,
    /// Several fields can use one list from this pin's data.
    options: BTreeMap<String, Arc<BTreeSet<String>>>,
    /// The blocks read in its folded sections so far.
    read: usize,
}

/// The press said of a row, by what is drawn in it: none where none is, and true where its
/// words stand in place of the row's buttons, if it has nothing else.
pub type RowPress<'a> = &'a dyn Fn(&[&Value]) -> Option<bool>;

/// Which grids the app drew with their columns stacked, skipping blank cells.
pub type GridFolds<'a> = &'a dyn Fn(&[usize]) -> bool;

/// A list written in the view or bound to the pin's data. Many grids
/// can use the same rows without copying the whole list for each one.
fn list<'a>(block: &'a Value, data: Option<&'a Value>, key: &str) -> Option<(&'a [Value], Option<&'a str>)> {
    match block.get(key)? {
        Value::Array(values) => Some((values, None)),
        Value::String(text) => {
            let path = path_alone(text)?.trim();
            Some((lookup(data?, path)?.as_array()?, Some(path)))
        }
        _ => None,
    }
}

impl Controls {
    /// `block`, where it is a control. `data`: none where the block came out of the data, whose
    /// words are as they are. (One with no id is kept by its type, as the apps keep it. A
    /// `tick` is a press of its own.)
    pub fn add(&mut self, block: &Value, data: Option<&Value>) {
        let kind = kind_of(block);
        let id = || block.get("id").and_then(Value::as_str).unwrap_or(kind).to_owned();
        match kind {
            "field" => _ = self.fields.insert(id(), prop_flag(block, "keep")),
            "checkbox" => _ = self.checks.insert(id()),
            "attach" => {
                if let Some(attach) = AttachBlock::of(block) {
                    self.attachments.push(attach);
                }
            }
            "select" => {
                let Some((options, bound)) = list(block, data, "options") else { return };
                if options.is_empty() {
                    return;
                }
                let read = || Arc::new(options.iter().map(said).collect::<BTreeSet<_>>());
                let words = match bound {
                    Some(path) => self.options.entry(path.to_owned()).or_insert_with(read).clone(),
                    None => read(),
                };
                match self.selects.entry(id()) {
                    Entry::Vacant(entry) => {
                        entry.insert(words);
                    }
                    // Two controls with the same ID can offer different choices.
                    Entry::Occupied(mut entry) if !Arc::ptr_eq(entry.get(), &words) => {
                        Arc::make_mut(entry.get_mut()).extend(words.iter().cloned());
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }

    /// Those in `section`, drawn folded where it `stands`: the ones that would be drawn now if
    /// it were opened, and those in the sections folded in it. What the person put in them is
    /// still the pin's. `folded` says whether a section in it is folded too, and `pressed`
    /// which rows a press is said of. Only a grid drawn narrow skips blank cells.
    pub fn add_folded(&mut self, section: &Value, data: Option<&Value>, stands: Stands, folded: Folded, pressed: RowPress, grids: GridFolds) {
        self.add_all(section, data, stands, folded, pressed, grids);
    }

    /// Those of `block`, where it `stands`.
    fn add_all(&mut self, block: &Value, data: Option<&Value>, stands: Stands, folded: Folded, pressed: RowPress, grids: GridFolds) {
        let blocks = Blocks::after(stands.before, MOST_READ - self.read);
        let mut add = |block: &Value, _: &[Value], data: Option<&Value>, grid: bool| {
            if !grid || kind_of(block) != "attach" {
                self.add(block, data);
            }
        };
        let mut walk = Walk { folded, pressed, grids, blocks, path: stands.path.to_vec(), cell: stands.cell, in_row: false, take: &mut add };
        walk.visit(block, &[], data, stands.depth);
        let read = MOST_READ - walk.blocks.left;
        self.read = read;
    }

    /// Check a press against the current view. Its fields, select options
    /// and button rows can change before the window draws it again.
    pub fn keep_those_of(&mut self, pin: &crate::PinInfo, folded: Folded, pressed: RowPress, grids: GridFolds) {
        if self.fields.is_empty() && self.checks.is_empty() && self.selects.is_empty() && self.attachments.is_empty() {
            return;
        }
        let mut now = Controls::default();
        let stands = Stands { before: 0, depth: 0, path: &[], cell: false };
        now.add_all(&pin.view, Some(&pin.data), stands, folded, pressed, grids);
        now.fields.retain(|id, _| self.fields.contains_key(id));
        now.checks.retain(|id| self.checks.contains(id));
        let ids = self.attachments.iter().map(|a| a.id.as_str()).collect::<std::collections::HashSet<_>>();
        now.attachments.retain(|a| ids.contains(a.id.as_str()));
        now.selects.retain(|id, _| self.selects.contains_key(id));
        *self = now;
    }
}

/// A control, its following siblings, its bindings and whether it's in a grid.
type Take<'a> = &'a mut dyn FnMut(&Value, &[Value], Option<&Value>, bool);

/// A folded section leaves room after it and a stacked grid omits
/// blank cells. A sender checks its own window's layout as well.
pub(super) fn possible(view: &Value, data: Option<&Value>, take: Take<'_>) {
    walk(view, data, &|_, _| true, &|_| None, &|_| true, take);
}

pub(super) fn walk(view: &Value, data: Option<&Value>, folded: Folded, pressed: RowPress, grids: GridFolds, take: Take<'_>) {
    let mut walk = Walk { folded, pressed, grids, blocks: Blocks::after(0, MOST_READ), path: Vec::new(), cell: false, in_row: false, take };
    walk.visit(view, &[], data, 0);
}

/// A pin's blocks on the way through them, counted as an app draws them.
struct Walk<'a> {
    folded: Folded<'a>,
    pressed: RowPress<'a>,
    grids: GridFolds<'a>,
    blocks: Blocks,
    /// Where the block it is at stands, and whether that is in a grid's cell, or in a row
    /// that a press is said under.
    path: Vec<usize>,
    cell: bool,
    in_row: bool,
    take: Take<'a>,
}

impl Walk<'_> {
    /// `block`, `depth` deep, and what is in it.
    fn visit(&mut self, block: &Value, after: &[Value], data: Option<&Value>, depth: usize) {
        if self.blocks.count >= MOST_BLOCKS || !self.blocks.one(depth) {
            return;
        }
        match kind_of(block) {
            "column" | "row" => self.children(block, data, depth),
            "section" => {
                let folded = section_fold(block).is_some() && (self.folded)(block, self.cell.then_some(&self.path));
                let was = self.blocks.enter(folded);
                self.children(block, data, depth);
                self.blocks.leave(was);
            }
            "grid" => self.cells(block, data, depth),
            _ => (self.take)(block, after, data, self.cell),
        }
    }

    fn children(&mut self, block: &Value, data: Option<&Value>, depth: usize) {
        let kind = kind_of(block);
        let children = block.get("children").and_then(Value::as_array).map_or(&[][..], Vec::as_slice);
        let (nths, drawn): (Vec<usize>, Vec<&Value>) = children.iter().enumerate().filter(|(_, child)| kind == "section" || !left_out(child, data)).unzip();
        let outer = self.in_row;
        if kind == "row" {
            let press = if self.cell || self.in_row { None } else { (self.pressed)(&drawn) };
            if press == Some(true) && drawn.iter().all(|child| kind_of(child) == "button") {
                return;
            }
            self.in_row = outer || press.is_some();
        }
        for (nth, child) in nths.into_iter().zip(drawn) {
            self.path.push(nth);
            self.visit(child, &children[nth + 1..], data, depth + 1);
            self.path.pop();
        }
        self.in_row = outer;
    }

    /// Each grid consumes only the blocks that fit in its section.
    fn cells(&mut self, block: &Value, data: Option<&Value>, depth: usize) {
        let across = block.get("columns").and_then(Value::as_array).map_or(0, |c| c.len().min(GRID_COLUMNS));
        let Some((rows, bound)) = list(block, data, "rows") else { return };
        let from = if bound.is_some() { None } else { data };
        let narrow = (self.grids)(&self.path);
        let outer = std::mem::replace(&mut self.cell, true);
        'rows: for (at, row) in rows.iter().take(GRID_ROWS).enumerate() {
            let Some(cells) = row.get("cells").unwrap_or(row).as_array() else { continue };
            for (column, cell) in cells.iter().take(across).enumerate() {
                if self.blocks.count >= MOST_BLOCKS {
                    break 'rows;
                }
                if narrow && blank_cell(from, cell) {
                    continue;
                }
                let blocks = cell.as_array().map_or(std::slice::from_ref(cell), Vec::as_slice);
                // (Bare words are no block, and aren't counted as one.)
                for (nth, block) in blocks.iter().take(CELL_BLOCKS).enumerate().filter(|(_, block)| block.is_object() || cell.is_array()) {
                    self.path.extend([at, column, nth]);
                    self.visit(block, &[], from, depth + 1);
                    self.path.truncate(self.path.len() - 3);
                }
            }
        }
        self.cell = outer;
    }
}
