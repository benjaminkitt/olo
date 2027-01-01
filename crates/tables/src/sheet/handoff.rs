//! Only the private upgrade snapshot includes undo and redo. A recent
//! cell edit on a large sheet needs its former cells and row widths,
//! independent of the rest of the workbook.

use olo_kit::undo::{Purpose, Step};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

use super::{COLS, Cell, Document, Revision, Selection, Sheet};
use crate::workbook::Workbook;

pub const HISTORY_LIMIT: usize = 1024 * 1024;
const STEPS: usize = 32;
const FIELDS: usize = 512;

#[derive(Serialize, Deserialize)]
struct Stack {
    format: u8,
    revision: u64,
    sequence: u64,
    saved: u64,
    undo: Vec<Entry>,
    redo: Vec<Entry>,
}

#[derive(Serialize, Deserialize)]
struct Entry {
    name: String,
    revision: u64,
    selection: Selection,
    change: Change,
}

#[derive(Serialize, Deserialize)]
enum Change {
    Workbook(String),
    Cells { sheet: usize, active: usize, range: Selection, rows: Vec<(usize, Vec<String>)> },
}

impl Entry {
    fn capture(step: &Step<Revision>, left: &mut usize) -> Option<Self> {
        let Revision { book, selection, revision, cells } = &step.change;
        let change = if let Some((index, range)) = *cells {
            if !range.valid() || range.count() > FIELDS {
                return None;
            }
            let sheet = book.sheets.get(index)?;
            let (a, b) = range.corners();
            let mut remaining = *left;
            let mut rows = Vec::new();
            for row in a.row..=b.row {
                let record = sheet.row(row);
                let mut data = Vec::new();
                for field in record.iter().take(b.col + 1).skip(a.col) {
                    remaining = remaining.checked_sub(field.len() + 2)?;
                    data.push(field.to_string());
                }
                rows.push((record.len(), data));
            }
            Change::Cells { sheet: index, active: book.active, range, rows }
        } else {
            // Avoid joining a large workbook merely to reject it.
            if book.estimated_bytes() > *left {
                return None;
            }
            Change::Workbook(book.encode().ok()?)
        };
        let entry = Self { name: step.name.clone(), revision: *revision, selection: *selection, change };
        let size = serde_json::to_vec(&entry).ok()?.len() + 1;
        *left = left.checked_sub(size)?;
        Some(entry)
    }

    fn restore(self, source: &Workbook, tick: &mut impl FnMut(usize) -> Result<(), String>) -> Option<(String, Revision)> {
        if !self.selection.valid() || self.name.is_empty() || self.name.len() > 96 || self.name.chars().any(char::is_control) {
            return None;
        }
        let (book, cells) = match self.change {
            Change::Workbook(raw) => (Workbook::decode(raw.as_bytes(), tick).ok()?, None),
            Change::Cells { sheet, active, range, rows } => {
                if !range.valid() || range.count() > FIELDS || active >= source.sheets.len() {
                    return None;
                }
                let mut book = source.clone();
                book.active = active;
                book.sheets.get_mut(sheet)?.restore_rows(range, rows, tick)?;
                book.fits(book.sheet()).ok()?;
                (book, Some((sheet, range)))
            }
        };
        Some((self.name, Revision { book, selection: self.selection, revision: self.revision, cells }))
    }
}

impl Sheet {
    fn restore_rows(&mut self, range: Selection, rows: Vec<(usize, Vec<String>)>, tick: &mut impl FnMut(usize) -> Result<(), String>) -> Option<()> {
        let (a, b) = range.corners();
        if rows.len() != b.row - a.row + 1 {
            return None;
        }
        // Existing values can predate a validation rule. Restore the
        // recorded data and keep the rule for future entries.
        let rules = std::mem::take(&mut self.rules);
        let mut shorter = false;
        for (i, (width, fields)) in rows.into_iter().enumerate() {
            tick(i).ok()?;
            if width > COLS || fields.len() != width.min(b.col + 1).saturating_sub(a.col) {
                return None;
            }
            let row = a.row + i;
            let old = self.row(row);
            shorter |= old.len() > width;
            if old.iter().enumerate().skip(width).any(|(c, text)| !(a.col..=b.col).contains(&c) && !text.is_empty()) {
                return None;
            }
            if width == 0 {
                if let Some(record) = self.rows.get(&row) {
                    self.bytes -= record.csv.len();
                    self.escaped -= record.escaped;
                    self.fields -= record.cells.len();
                    for (col, field) in record.cells.iter().enumerate() {
                        if field.starts_with('=') {
                            self.formulas.remove_mut(&Cell { row, col });
                        }
                    }
                    self.rows.remove_mut(&row);
                }
            } else {
                let mut restored = old.to_vec();
                restored.resize(width, Arc::from(""));
                for (offset, value) in fields.into_iter().enumerate() {
                    restored[a.col + offset] = Arc::from(value);
                }
                self.set_row(row, restored).ok()?;
            }
        }
        if shorter {
            let last = self.populated().fold(Cell::default(), |last, (row, fields)| Cell { row, col: last.col.max(fields.len().saturating_sub(1)) });
            self.last = last;
        }
        self.rules = rules;
        Some(())
    }
}

impl Document {
    pub fn history_snapshot(&self) -> Option<String> {
        if self.sequence == 0 {
            return None;
        }
        let mut stack = Stack { format: 1, revision: self.revision, sequence: self.sequence, saved: self.saved, undo: Vec::new(), redo: Vec::new() };
        // Allow room for both arrays, their field names and the counters.
        let mut left = HISTORY_LIMIT - 256;
        let mut undo = self.history.undo_steps();
        let mut redo = self.history.redo_steps();
        let (mut past, mut future) = (true, true);
        while (past || future) && stack.undo.len() + stack.redo.len() < STEPS {
            if past {
                if let Some(entry) = undo.next().and_then(|s| Entry::capture(s, &mut left)) {
                    stack.undo.push(entry);
                } else {
                    past = false;
                }
            }
            if future && stack.undo.len() + stack.redo.len() < STEPS {
                if let Some(entry) = redo.next().and_then(|s| Entry::capture(s, &mut left)) {
                    stack.redo.push(entry);
                } else {
                    future = false;
                }
            }
        }
        let raw = serde_json::to_string(&stack).ok()?;
        (raw.len() <= HISTORY_LIMIT).then_some(raw)
    }

    pub fn from_snapshot(book: Workbook, dirty: bool, history: Option<&str>, tick: &mut impl FnMut(usize) -> Result<(), String>) -> Self {
        let mut document = Self::from_book(book, dirty);
        let Some(stack) = history.filter(|s| s.len() <= HISTORY_LIMIT).and_then(|s| serde_json::from_str::<Stack>(s).ok()) else { return document };
        if stack.format != 1
            || stack.undo.len() + stack.redo.len() > STEPS
            || stack.sequence >= u64::MAX / 2
            || stack.revision > stack.sequence
            || dirty != (stack.revision != stack.saved)
            || (stack.saved > stack.sequence && stack.saved != u64::MAX)
        {
            return document;
        }
        document.sequence = stack.sequence;
        document.revision = stack.revision;
        document.saved = stack.saved;
        for (past, entries) in [(true, stack.undo), (false, stack.redo)] {
            let mut kept = Vec::<(String, Revision)>::new();
            for entry in entries {
                let (prior, revision) = kept.last().map_or((&document.book, document.revision), |(_, state)| (&state.book, state.revision));
                if entry.revision > document.sequence || (past && entry.revision >= revision) || (!past && entry.revision <= revision) {
                    break;
                }
                let Some(step) = entry.restore(prior, tick) else {
                    break;
                };
                kept.push(step);
            }
            if past {
                for (name, step) in kept.into_iter().rev() {
                    document.steps.push(name.clone());
                    document.history.record(Purpose::Redo, name, step);
                }
                document.cursor = document.steps.len();
            } else {
                document.steps.extend(kept.iter().map(|(name, _)| name.clone()));
                for (name, step) in kept.into_iter().rev() {
                    document.history.record(Purpose::Undo, name, step);
                }
            }
        }
        document
    }
}
