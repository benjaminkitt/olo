//! The controls of a pin's view that a person fills in: its fields, check boxes and selects,
//! whose values a press of its buttons sends by their ids. How many blocks of a pin an app
//! draws depends on its layout (a narrow grid leaves out its blank cells, a row's buttons
//! give way to the words of their press), so each app says here which controls it drew, and
//! what it knows of the sections it drew folded.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::Value;

use super::links::{Folded, Stands};
use super::{Blocks, CELL_BLOCKS, GRID_COLUMNS, GRID_ROWS, blank_cell, kind_of, left_out, prop, prop_flag, said, section_fold};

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
    /// Each select's options, as a press says them.
    pub selects: BTreeMap<String, BTreeSet<String>>,
    /// The blocks read in its folded sections so far.
    read: usize,
}

/// The press said of a row, by what is drawn in it: none where none is, and true where its
/// words stand in place of the row's buttons, if it has nothing else.
pub type RowPress<'a> = &'a dyn Fn(&[&Value]) -> Option<bool>;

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
            "select" => {
                if let Value::Array(options) = prop(block, data, "options")
                    && !options.is_empty()
                {
                    self.selects.entry(id()).or_default().extend(options.iter().map(said));
                }
            }
            _ => {}
        }
    }

    /// Those in `section`, drawn folded where it `stands`: the ones that would be drawn now if
    /// it were opened, and those in the sections folded in it. What the person put in them is
    /// still the pin's. `folded` says whether a section in it is folded too, and `pressed`
    /// which rows a press is said of. (A grid's blank cells aren't counted: a grid too narrow
    /// for its columns leaves them out, and only the app knows its width.)
    pub fn add_folded(&mut self, section: &Value, data: Option<&Value>, stands: Stands, folded: Folded, pressed: RowPress) {
        self.add_all(section, data, stands, folded, pressed);
    }

    /// Those of `block`, where it `stands`.
    fn add_all(&mut self, block: &Value, data: Option<&Value>, stands: Stands, folded: Folded, pressed: RowPress) {
        let blocks = Blocks::after(stands.before, MOST_READ - self.read);
        let mut walk = Walk { folded, pressed, blocks, path: stands.path.to_vec(), cell: stands.cell, in_row: false, found: std::mem::take(self) };
        walk.visit(block, data, stands.depth);
        *self = Controls { read: MOST_READ - walk.blocks.left, ..walk.found };
    }

    /// Those that `pin` still has, with each field's `keep` and each select's options as they
    /// are now: its view may have been set since it was drawn. They are the ones its view can
    /// show now, counted with every section folded and every row of buttons pressed, which is
    /// the least it can come to. (Its data may still hold the rows of a grid that its view no
    /// longer has.)
    pub fn keep_those_of(&mut self, pin: &crate::PinInfo) {
        let mut now = Controls::default();
        let buttons = |row: &[&Value]| row.iter().all(|block| kind_of(block) == "button").then_some(true);
        let stands = Stands { before: 0, depth: 0, path: &[], cell: false };
        now.add_all(&pin.view, Some(&pin.data), stands, &|_, _| true, &buttons);
        now.fields.retain(|id, _| self.fields.contains_key(id));
        now.checks.retain(|id| self.checks.contains(id));
        now.selects.retain(|id, _| self.selects.contains_key(id));
        *self = now;
    }
}

/// A pin's blocks on the way through them, counted as an app draws them.
struct Walk<'a> {
    folded: Folded<'a>,
    pressed: RowPress<'a>,
    blocks: Blocks,
    /// Where the block it is at stands, and whether that is in a grid's cell, or in a row
    /// that a press is said under.
    path: Vec<usize>,
    cell: bool,
    in_row: bool,
    found: Controls,
}

impl Walk<'_> {
    /// `block`, `depth` deep, and what is in it.
    fn visit(&mut self, block: &Value, data: Option<&Value>, depth: usize) {
        if !self.blocks.one(depth) {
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
            _ => self.found.add(block, data),
        }
    }

    fn children(&mut self, block: &Value, data: Option<&Value>, depth: usize) {
        let kind = kind_of(block);
        let children = block.get("children").and_then(Value::as_array).into_iter().flatten().enumerate();
        let (nths, drawn): (Vec<usize>, Vec<&Value>) = children.filter(|(_, child)| kind == "section" || !left_out(child, data)).unzip();
        let outer = self.in_row;
        if kind == "row" {
            let press = if self.cell || self.in_row { None } else { (self.pressed)(&drawn) };
            if press == Some(true) && drawn.iter().all(|child| kind_of(child) == "button") {
                return;
            }
            self.in_row = press.is_some();
        }
        for (nth, child) in nths.into_iter().zip(drawn) {
            self.path.push(nth);
            self.visit(child, data, depth + 1);
            self.path.pop();
        }
        self.in_row = outer;
    }

    /// The blocks in the cells of the grid `block`, but the blank ones.
    fn cells(&mut self, block: &Value, data: Option<&Value>, depth: usize) {
        let across = block.get("columns").and_then(Value::as_array).map_or(0, |c| c.len().min(GRID_COLUMNS));
        let Value::Array(rows) = prop(block, data, "rows") else { return };
        let from = if matches!(block.get("rows"), Some(Value::String(_))) { None } else { data };
        let outer = std::mem::replace(&mut self.cell, true);
        for (at, row) in rows.iter().take(GRID_ROWS).enumerate() {
            let Some(cells) = row.get("cells").unwrap_or(row).as_array() else { continue };
            for (column, cell) in cells.iter().take(across).enumerate().filter(|(_, cell)| !blank_cell(from, cell)) {
                let blocks = cell.as_array().map_or(std::slice::from_ref(cell), Vec::as_slice);
                // (Bare words are no block, and aren't counted as one.)
                for (nth, block) in blocks.iter().take(CELL_BLOCKS).enumerate().filter(|(_, block)| block.is_object() || cell.is_array()) {
                    self.path.extend([at, column, nth]);
                    self.visit(block, from, depth + 1);
                    self.path.truncate(self.path.len() - 3);
                }
            }
        }
        self.cell = outer;
    }
}
