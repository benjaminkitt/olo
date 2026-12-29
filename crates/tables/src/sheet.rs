//! A revision shares unchanged rows with its predecessor. Each row keeps its
//! CSV record so a handoff only has to join the records, even on a large sheet.

use std::{fmt, sync::Arc};

use olo_kit::undo::{History, Purpose};
use rpds::RedBlackTreeMapSync as Tree;
use serde::{Deserialize, Serialize};

pub const ROWS: usize = 65_536;
pub const COLS: usize = 1_024;
pub const MAX_BYTES: usize = 8 * 1024 * 1024;
const MAX_CELLS: usize = 524_288;
const MAX_FIELD: usize = 32_768;
const TOO_LARGE: &str = "A sheet can hold 524,288 fields and 8 MiB of CSV text.";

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
}

#[derive(Clone, Default)]
pub struct Sheet {
    rows: Tree<usize, Row>,
    pub formulas: Tree<Cell, ()>,
    bytes: usize,
    fields: usize,
    pub last: Cell,
    revision: u64,
}

impl Sheet {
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
    fn set_row(&mut self, row: usize, cells: Vec<Arc<str>>) -> Result<(), String> {
        if row >= ROWS || cells.len() > COLS {
            return Err("Tables supports 65,536 rows and 1,024 columns.".into());
        }
        if self.row(row) == cells {
            return Ok(());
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
        if let Some(old) = old {
            for (col, field) in old.cells.iter().enumerate() {
                if field.starts_with('=') {
                    self.formulas.remove_mut(&Cell { row, col });
                }
            }
        }
        for (col, field) in cells.iter().enumerate() {
            if field.starts_with('=') {
                self.formulas.insert_mut(Cell { row, col }, ());
            }
        }
        self.bytes = bytes;
        self.fields = fields;
        self.last.row = height - 1;
        self.last.col = self.last.col.max(cells.len().saturating_sub(1));
        self.rows.insert_mut(row, Row { cells, csv });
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

    pub fn from_csv(input: &str, tick: &mut impl FnMut(usize) -> Result<(), String>) -> Result<Self, String> {
        let mut sheet = Sheet::default();
        records(input, b',', |row, fields| {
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

    pub fn fill(&mut self, selection: Selection, down: bool, tick: &mut impl FnMut(usize) -> Result<(), String>) -> Result<(), String> {
        let (a, b) = selection.corners();
        if selection.count() > MAX_CELLS {
            return Err(TOO_LARGE.into());
        }
        for row in a.row + usize::from(down)..=b.row {
            tick(row - a.row)?;
            let mut fields = self.row(row).to_vec();
            if fields.len() <= b.col {
                fields.resize(b.col + 1, Arc::from(""));
            }
            let source = if down { Cell { row: a.row, col: 0 } } else { Cell { row, col: a.col } };
            for (col, value) in fields.iter_mut().enumerate().take(b.col + 1).skip(a.col + usize::from(!down)) {
                let from = if down { Cell { col, ..source } } else { source };
                *value = crate::formula::copied(self.text(from), from, Cell { row, col });
            }
            self.set_row(row, fields)?;
        }
        Ok(())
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
fn records(input: &str, delimiter: u8, mut take: impl FnMut(usize, &csv::StringRecord) -> Result<(), String>) -> Result<(), String> {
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

#[derive(Default)]
pub struct Document {
    pub sheet: Sheet,
    pub history: History<(Sheet, Selection)>,
    sequence: u64,
    saved: u64,
}

impl Document {
    pub fn open(sheet: Sheet, dirty: bool) -> Self {
        Self { sheet, saved: if dirty { u64::MAX } else { 0 }, ..Self::default() }
    }

    pub fn dirty(&self) -> bool {
        self.sheet.revision != self.saved
    }

    pub fn saved(&mut self) {
        self.saved = self.sheet.revision;
    }

    pub fn changed(&mut self, mut next: Sheet, selection: Selection, label: &'static str) {
        if self.sheet.rows.ptr_eq(&next.rows) {
            return;
        }
        self.sequence += 1;
        next.revision = self.sequence;
        let before = std::mem::replace(&mut self.sheet, next);
        self.history.done(label, (before, selection));
    }

    pub fn undo(&mut self, selection: Selection, redo: bool) -> Option<Selection> {
        let step = if redo { self.history.take_redo() } else { self.history.take_undo() }?;
        let (sheet, before) = step.change;
        let previous = std::mem::replace(&mut self.sheet, sheet);
        self.history.record(if redo { Purpose::Redo } else { Purpose::Undo }, step.name, (previous, selection));
        Some(before)
    }
}
