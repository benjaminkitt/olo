//! A revision shares unchanged rows with its predecessor. Each row keeps its
//! CSV record so a handoff only has to join the records, even on a large sheet.

mod handoff;
pub use handoff::HISTORY_LIMIT;

use std::{fmt, sync::Arc};

use olo_kit::undo::{History, Purpose};
use rpds::RedBlackTreeMapSync as Tree;
use serde::{Deserialize, Serialize};

use crate::{
    format::Style,
    workbook::{Chart, Layout, PageSetup, Pivot, Rule, RuleKind, Workbook},
};

/// Store text without reinterpreting a number, formula or leading apostrophe.
pub fn literal(value: &str) -> String {
    if value.starts_with(['=', '\'']) || value.trim().parse::<f64>().is_ok() { format!("'{value}") } else { value.to_string() }
}

pub const ROWS: usize = 65_536;
pub const COLS: usize = 1_024;
pub const MAX_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_CELLS: usize = 524_288;
pub const MAX_FIELD: usize = 32_768;
const TOO_LARGE: &str = "A sheet can hold 524,288 fields and 8 MiB of CSV or TSV text.";

#[derive(Clone, Copy, Debug, Default, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
pub struct Cell {
    pub row: usize,
    pub col: usize,
}

impl Cell {
    pub fn valid(self) -> bool {
        self.row < ROWS && self.col < COLS
    }

    pub fn offset(self, rows: isize, cols: isize) -> Self {
        Self { row: self.row.saturating_add_signed(rows).min(ROWS - 1), col: self.col.saturating_add_signed(cols).min(COLS - 1) }
    }
}

impl fmt::Display for Cell {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}{}", column(self.col), self.row + 1)
    }
}

pub fn column(mut col: usize) -> String {
    let mut letters = String::new();
    loop {
        letters.insert(0, char::from(b'A' + (col % 26) as u8));
        if col < 26 {
            return letters;
        }
        col = col / 26 - 1;
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq, Serialize, Deserialize)]
pub struct Selection {
    pub anchor: Cell,
    pub cursor: Cell,
}

impl Selection {
    pub fn valid(self) -> bool {
        self.anchor.valid() && self.cursor.valid()
    }

    pub fn cells(self) -> impl Iterator<Item = Cell> {
        let (a, b) = self.corners();
        (a.row..=b.row).flat_map(move |row| (a.col..=b.col).map(move |col| Cell { row, col }))
    }

    pub fn single(at: Cell) -> Self {
        Self { anchor: at, cursor: at }
    }

    pub fn corners(self) -> (Cell, Cell) {
        let a = self.anchor;
        let b = self.cursor;
        (Cell { row: a.row.min(b.row), col: a.col.min(b.col) }, Cell { row: a.row.max(b.row), col: a.col.max(b.col) })
    }

    pub fn contains(self, at: Cell) -> bool {
        let (a, b) = self.corners();
        (a.row..=b.row).contains(&at.row) && (a.col..=b.col).contains(&at.col)
    }

    pub fn count(self) -> usize {
        let (a, b) = self.corners();
        (b.col - a.col + 1) * (b.row - a.row + 1)
    }
}

#[derive(Clone)]
struct Row {
    cells: Vec<Arc<str>>,
    csv: String,
    escaped: usize,
}

#[derive(Clone, Default)]
pub struct Sheet {
    rows: Tree<usize, Row>,
    pub formulas: Tree<Cell, ()>,
    bytes: usize,
    escaped: usize,
    pub fields: usize,
    pub last: Cell,
    pub name: String,
    pub layout: Layout,
    pub page: PageSetup,
    pub styles: Tree<Cell, Arc<Style>>,
    pub charts: Vec<Chart>,
    pub rules: Vec<Rule>,
    pub pivot: Option<Pivot>,
}

impl Sheet {
    fn missing(&self) -> usize {
        if self.rows.is_empty() { 0 } else { self.last.row + 1 - self.rows.size() }
    }
    pub fn stored_fields(&self) -> usize {
        self.fields + self.missing()
    }
    pub fn data_bytes(&self) -> usize {
        self.escaped + self.missing() * 6
    }
    pub fn has_formats(&self) -> bool {
        !self.styles.is_empty()
    }
    pub fn has_extras(&self) -> bool {
        !self.charts.is_empty() || !self.rules.is_empty() || self.pivot.is_some() || self.page != PageSetup::default()
    }

    pub fn style(&self, at: Cell) -> Style {
        self.styles.get(&at).map(|s| s.as_ref().clone()).unwrap_or_default()
    }

    pub fn set_style(&mut self, range: Selection, style: Style) -> Result<(), String> {
        if !range.valid() || !style.valid() || range.count() > MAX_CELLS {
            return Err("Choose a smaller range or a valid cell format.".into());
        }
        let clear = style == Style::default();
        let style = Arc::new(style);
        for at in range.cells() {
            if clear {
                self.styles.remove_mut(&at);
            } else {
                if self.styles.size() >= MAX_CELLS && !self.styles.contains_key(&at) {
                    return Err(TOO_LARGE.into());
                }
                self.styles.insert_mut(at, style.clone());
            }
        }
        Ok(())
    }

    pub fn fit_text(&mut self, row: usize, size: u16) {
        let height = (olo_kit::style::line_row(f32::from(size)) + 4.) as u16;
        if height > self.layout.heights.get(&row).copied().unwrap_or(24) {
            self.layout.heights.insert(row, height);
        }
    }

    /// Subtract the selection from each rule. The cells outside it keep
    /// their validation and conditional formatting in the original order.
    pub fn remove_rules(&mut self, cut: Selection) {
        let (a, b) = cut.corners();
        let mut rules = Vec::new();
        for rule in &self.rules {
            let (lo, hi) = rule.range.corners();
            let top = a.row.max(lo.row);
            let bottom = b.row.min(hi.row);
            let left = a.col.max(lo.col);
            let right = b.col.min(hi.col);
            if top > bottom || left > right {
                rules.push(rule.clone());
                continue;
            }
            let mut keep = |anchor, cursor| rules.push(Rule { range: Selection { anchor, cursor }, kind: rule.kind.clone() });
            if top > lo.row {
                keep(lo, Cell { row: top - 1, ..hi });
            }
            if bottom < hi.row {
                keep(Cell { row: bottom + 1, ..lo }, hi);
            }
            if left > lo.col {
                keep(Cell { row: top, ..lo }, Cell { row: bottom, col: left - 1 });
            }
            if right < hi.col {
                keep(Cell { row: top, col: right + 1 }, Cell { row: bottom, ..hi });
            }
        }
        self.rules = rules;
    }

    pub fn validation(&self, at: Cell) -> Option<&RuleKind> {
        self.rules.iter().rev().find(|r| r.range.contains(at) && r.kind.validates()).map(|r| &r.kind)
    }

    pub fn populated(&self) -> impl Iterator<Item = (usize, &[Arc<str>])> {
        self.rows.iter().map(|(&row, record)| (row, record.cells.as_slice()))
    }

    pub fn text(&self, cell: Cell) -> &str {
        self.rows.get(&cell.row).and_then(|row| row.cells.get(cell.col)).map_or("", AsRef::as_ref)
    }

    pub fn row(&self, row: usize) -> &[Arc<str>] {
        self.rows.get(&row).map_or(&[], |v| v.cells.as_slice())
    }

    pub fn range(&self, range: Selection) -> impl Iterator<Item = (Cell, &str)> {
        let (a, b) = range.corners();
        self.rows.range(a.row..=b.row).flat_map(move |(&row, record)| record.cells.iter().enumerate().take(b.col + 1).skip(a.col).map(move |(col, text)| (Cell { row, col }, text.as_ref())))
    }

    // Preserve trailing empty fields and the widths of ragged CSV records.
    pub fn set_row(&mut self, row: usize, cells: Vec<Arc<str>>) -> Result<(), String> {
        if row >= ROWS || cells.len() > COLS {
            return Err("Tables supports 65,536 rows and 1,024 columns.".into());
        }
        if self.row(row) == cells {
            return Ok(());
        }
        if !self.rules.is_empty() {
            for (col, field) in cells.iter().enumerate() {
                let at = Cell { row, col };
                if self.text(at) != field.as_ref() && self.validation(at).is_some_and(|rule| !rule.accepts(field)) {
                    return Err(olo_kit::tr!("The value in {} doesn’t meet the validation rule.", at));
                }
            }
        }
        if cells.iter().any(|field| field.len() > MAX_FIELD || field.contains('\0')) {
            return Err("Cells can hold up to 32 KiB of text and can’t contain a null character.".into());
        }
        let mut writer = csv::WriterBuilder::new().buffer_capacity(256).from_writer(Vec::new());
        writer.write_record(cells.iter().map(|s| s.as_bytes())).map_err(|e| e.to_string())?;
        let csv = String::from_utf8(writer.into_inner().map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
        let old = self.rows.get(&row);
        let bytes = self.bytes - old.map_or(0, |r| r.csv.len()) + csv.len();
        let fields = self.fields - old.map_or(0, |r| r.cells.len()) + cells.len();
        let height = row.max(self.last.row) + 1;
        let missing = height - self.rows.size() - usize::from(old.is_none());
        if bytes + missing * 3 > MAX_BYTES || fields + missing > MAX_CELLS {
            return Err(TOO_LARGE.into());
        }
        for col in 0..cells.len().max(old.map_or(0, |r| r.cells.len())) {
            let before = old.and_then(|r| r.cells.get(col)).is_some_and(|v| v.starts_with('='));
            let after = cells.get(col).is_some_and(|v| v.starts_with('='));
            if before != after {
                if after {
                    self.formulas.insert_mut(Cell { row, col }, ());
                } else {
                    self.formulas.remove_mut(&Cell { row, col });
                }
            }
        }
        // Keep the contribution of this CSV record to the JSON archive.
        // The editor can check recovery space without serializing other rows.
        let escaped = csv
            .bytes()
            .map(|c| match c {
                b'"' | b'\\' | b'\t' | b'\n' | b'\r' | 8 | 12 => 2,
                0..=31 => 6,
                _ => 1,
            })
            .sum::<usize>();
        self.escaped = self.escaped - old.map_or(0, |v| v.escaped) + escaped;
        self.bytes = bytes;
        self.fields = fields;
        self.last.row = height - 1;
        self.last.col = self.last.col.max(cells.len().saturating_sub(1));
        self.rows.insert_mut(row, Row { cells, csv, escaped });
        Ok(())
    }

    pub fn edit(&mut self, at: Cell, value: &str) -> Result<(), String> {
        if !at.valid() {
            return Err("The cell is outside the sheet.".into());
        }
        let mut fields = self.row(at.row).to_vec();
        if fields.len() <= at.col {
            fields.resize(at.col + 1, Arc::from(""));
        }
        fields[at.col] = Arc::from(value);
        self.set_row(at.row, fields)
    }

    pub fn csv(&self) -> String {
        let mut text = String::with_capacity(self.bytes);
        let mut next = 0;
        for (&row, fields) in self.rows.iter() {
            for _ in next..row {
                text.push_str("\"\"\n");
            }
            text.push_str(&fields.csv);
            next = row + 1;
        }
        text
    }

    pub(crate) fn tsv(&self, tick: &mut impl FnMut(usize) -> Result<(), String>) -> Result<Vec<u8>, String> {
        let mut writer = csv::WriterBuilder::new().delimiter(b'\t').flexible(true).from_writer(Vec::with_capacity(self.bytes));
        let mut next = 0;
        for (row, fields) in self.populated() {
            for gap in next..row {
                tick(gap)?;
                writer.write_record([""]).map_err(|e| e.to_string())?;
            }
            tick(row)?;
            writer.write_record(fields.iter().map(|s| s.as_bytes())).map_err(|e| e.to_string())?;
            next = row + 1;
        }
        let bytes = writer.into_inner().map_err(|e| e.to_string())?;
        // Quoting tabs can push a sheet that fits in CSV past the reader's limit.
        if bytes.len() > MAX_BYTES {
            return Err(TOO_LARGE.into());
        }
        Ok(bytes)
    }

    pub fn from_csv(input: &str, tick: &mut impl FnMut(usize) -> Result<(), String>) -> Result<Self, String> {
        Self::from_delimited(input, b',', tick)
    }

    pub(crate) fn from_delimited(input: &str, delimiter: u8, tick: &mut impl FnMut(usize) -> Result<(), String>) -> Result<Self, String> {
        let mut sheet = Sheet::default();
        records(input, delimiter, |row, fields| {
            tick(row)?;
            sheet.set_row(row, fields.iter().map(Arc::from).collect())
        })?;
        Ok(sheet)
    }

    pub fn paste(&mut self, at: Cell, input: &str, from: Option<Cell>, tick: &mut impl FnMut(usize) -> Result<(), String>) -> Result<Selection, String> {
        let mut end = at;
        records(input, b'\t', |offset, fields| {
            tick(offset)?;
            let row = at.row + offset;
            let width = at.col + fields.len();
            let mut dest = self.row(row).to_vec();
            if width > dest.len() {
                dest.resize(width, Arc::from(""));
            }
            for (i, text) in fields.iter().enumerate() {
                dest[at.col + i] = from.map_or_else(|| Arc::from(text), |from| crate::formula::copied(text, from, at));
            }
            self.set_row(row, dest)?;
            end = Cell { row, col: end.col.max(width - 1) };
            Ok(())
        })?;
        Ok(Selection { anchor: at, cursor: end })
    }

    pub fn copy(&self, selection: Selection, tick: &mut impl FnMut(usize) -> Result<(), String>) -> Result<String, String> {
        if selection.count() > MAX_CELLS {
            return Err("Select fewer cells to copy.".into());
        }
        let (a, b) = selection.corners();
        let mut writer = csv::WriterBuilder::new().delimiter(b'\t').from_writer(Vec::new());
        for row in a.row..=b.row {
            tick(row - a.row)?;
            writer.write_record((a.col..=b.col).map(|col| self.text(Cell { row, col }))).map_err(|e| e.to_string())?;
        }
        let mut text = String::from_utf8(writer.into_inner().map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
        text.pop();
        Ok(text)
    }

    pub fn clear(&mut self, selection: Selection, tick: &mut impl FnMut(usize) -> Result<(), String>) -> Result<(), String> {
        let (a, b) = selection.corners();
        for row in a.row..=b.row.min(self.last.row) {
            tick(row - a.row)?;
            let mut cells = self.row(row).to_vec();
            if a.col < cells.len() {
                let end = cells.len().min(b.col + 1);
                cells[a.col..end].fill(Arc::from(""));
                self.set_row(row, cells)?;
            }
        }
        Ok(())
    }
}

// The CSV reader skips blank lines. Make those records explicit, leaving
// line breaks inside quoted fields untouched. Reject unfinished quotes so
// editing one malformed file can never merge its remaining rows on save.
pub(crate) fn records(input: &str, delimiter: u8, mut take: impl FnMut(usize, &csv::StringRecord) -> Result<(), String>) -> Result<(), String> {
    if input.len() > MAX_BYTES {
        return Err(TOO_LARGE.into());
    }
    let input = input.strip_prefix('\u{feff}').unwrap_or(input);
    let mut bytes = Vec::with_capacity(input.len());
    let mut quoted = false;
    let mut start = true;
    let mut empty = true;
    let mut closed = false;
    let mut chars = input.bytes().peekable();
    while let Some(b) = chars.next() {
        if quoted {
            if b == b'"' {
                if chars.peek() == Some(&b'"') {
                    bytes.push(chars.next().unwrap());
                } else {
                    quoted = false;
                    closed = true;
                }
            }
        } else if matches!(b, b'\r' | b'\n') {
            if empty {
                bytes.extend_from_slice(b"\"\"");
            }
            if b == b'\r' && chars.peek() == Some(&b'\n') {
                chars.next();
            }
            bytes.push(b'\n');
            empty = true;
            start = true;
            closed = false;
            continue;
        } else if b == delimiter {
            start = true;
            closed = false;
        } else {
            if closed {
                return Err("A quoted field has text after its closing quote.".into());
            }
            quoted = start && b == b'"';
            start = false;
        }
        bytes.push(b);
        empty = false;
    }
    if quoted {
        return Err("A quoted field is missing its closing quote.".into());
    }
    let mut reader = csv::ReaderBuilder::new().has_headers(false).flexible(true).delimiter(delimiter).from_reader(bytes.as_slice());
    let mut fields = csv::StringRecord::new();
    let mut row = 0;
    while reader.read_record(&mut fields).map_err(|e| e.to_string())? {
        if fields.len() > COLS || row >= ROWS {
            return Err("Tables supports 65,536 rows and 1,024 columns.".into());
        }
        take(row, &fields)?;
        row += 1;
    }
    Ok(())
}

/// A cell edit can travel across an upgrade as its old fields. Other
/// revisions keep the whole workbook if it fits the history budget.
pub struct Revision {
    book: Workbook,
    selection: Selection,
    revision: u64,
    cells: Option<(usize, Selection)>,
}

#[derive(Default)]
pub struct Document {
    pub book: Workbook,
    pub history: History<Revision>,
    pub steps: Vec<String>,
    pub cursor: usize,
    sequence: u64,
    revision: u64,
    saved: u64,
}

impl Document {
    pub fn from_book(book: Workbook, dirty: bool) -> Self {
        Self { book, saved: if dirty { u64::MAX } else { 0 }, ..Self::default() }
    }

    pub fn sheet(&self) -> &Sheet {
        self.book.sheet()
    }
    pub fn revision(&self) -> u64 {
        self.revision
    }
    pub fn dirty(&self) -> bool {
        self.revision != self.saved
    }
    pub fn saved(&mut self) {
        self.saved = self.revision;
    }

    pub fn changed(&mut self, sheet: Sheet, selection: Selection, label: &'static str, edited: Selection) {
        let old = self.sheet();
        if old.rows.ptr_eq(&sheet.rows)
            && old.styles.ptr_eq(&sheet.styles)
            && old.layout == sheet.layout
            && old.rules == sheet.rules
            && old.charts == sheet.charts
            && old.page == sheet.page
            && old.pivot == sheet.pivot
            && old.name == sheet.name
        {
            return;
        }
        let mut next = self.book.clone();
        *next.sheet_mut() = sheet;
        self.record(next, selection, label, Some(edited));
    }

    pub fn record(&mut self, next: Workbook, selection: Selection, label: &'static str, edited: Option<Selection>) {
        let cells = edited.map(|range| (next.active, range));
        let before = std::mem::replace(&mut self.book, next);
        self.history.done(label, Revision { book: before, selection, revision: self.revision, cells });
        self.steps.truncate(self.cursor);
        self.steps.push(label.to_owned());
        if self.steps.len() > 100 {
            self.steps.remove(0);
        }
        self.cursor = self.steps.len();
        self.sequence += 1;
        self.revision = self.sequence;
    }

    pub fn undo(&mut self, selection: Selection, redo: bool) -> Option<Selection> {
        let step = if redo { self.history.take_redo() } else { self.history.take_undo() }?;
        let Revision { book, selection: before, revision, cells } = step.change;
        let previous = std::mem::replace(&mut self.book, book);
        self.history.record(if redo { Purpose::Redo } else { Purpose::Undo }, step.name, Revision { book: previous, selection, revision: self.revision, cells });
        if redo {
            self.cursor += 1;
        } else {
            self.cursor -= 1;
        }
        self.revision = revision;
        Some(before)
    }
}
