//! A structural change is built on a private revision. Only a complete
//! revision can replace the visible workbook, including references from
//! other sheets and the ranges used by charts, filters and validation.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use crate::{
    references,
    sheet::{COLS, Cell, ROWS, Selection, Sheet},
    workbook::{Layout, Workbook},
};

#[derive(Clone, Copy, Debug)]
pub enum Axis {
    Row,
    Column,
}
impl Axis {
    pub fn index(self, at: Cell) -> usize {
        match self {
            Self::Row => at.row,
            Self::Column => at.col,
        }
    }
    pub fn put(self, at: Cell, value: usize) -> Cell {
        match self {
            Self::Row => Cell { row: value, ..at },
            Self::Column => Cell { col: value, ..at },
        }
    }
    pub fn limit(self) -> usize {
        match self {
            Self::Row => ROWS,
            Self::Column => COLS,
        }
    }
}

#[derive(Clone, Copy)]
pub enum Operation {
    Insert,
    Delete,
    Move(usize),
}

#[derive(Clone, Copy)]
pub struct Change {
    pub axis: Axis,
    pub first: usize,
    pub last: usize,
    pub op: Operation,
}

impl Change {
    pub fn selected(axis: Axis, selection: Selection, op: Operation) -> Self {
        let (a, b) = selection.corners();
        Self { axis, first: axis.index(a), last: axis.index(b), op }
    }

    fn length(self) -> usize {
        self.last - self.first + 1
    }

    fn map(self, i: usize) -> Option<usize> {
        let n = self.length();
        let index = match self.op {
            Operation::Insert if i >= self.first => i + n,
            Operation::Delete if (self.first..=self.last).contains(&i) => return None,
            Operation::Delete if i > self.last => i - n,
            Operation::Move(to) if (self.first..=self.last).contains(&i) => to + (i - self.first),
            Operation::Move(to) if (to..self.first).contains(&i) => i + n,
            Operation::Move(to) if i > self.last && i < to + n => i - n,
            _ => i,
        };
        (index < self.axis.limit()).then_some(index)
    }

    fn cell(self, at: Cell) -> Option<Cell> {
        Some(self.axis.put(at, self.map(self.axis.index(at))?))
    }

    fn range(self, range: Selection) -> Option<Selection> {
        let a = self.axis.index(range.anchor);
        let b = self.axis.index(range.cursor);
        let (lo, hi) = (a.min(b), a.max(b));
        let (mut first, mut last) = (lo, hi);
        if matches!(self.op, Operation::Delete) {
            if lo >= self.first && hi <= self.last {
                return None;
            }
            if (self.first..=self.last).contains(&lo) {
                first = self.last + 1;
            }
            if (self.first..=self.last).contains(&hi) {
                last = self.first.checked_sub(1)?;
            }
        }
        let (x, y) = (self.map(first)?, self.map(last)?);
        let (mut min, mut max) = (x.min(y), x.max(y));
        if let Operation::Move(to) = self.op {
            for i in [self.first.saturating_sub(1), self.first, self.last, self.last + 1, to.saturating_sub(1), to, to + self.length() - 1, to + self.length()] {
                if (lo..=hi).contains(&i)
                    && let Some(mapped) = self.map(i)
                {
                    min = min.min(mapped);
                    max = max.max(mapped);
                }
            }
        }
        let (start, end) = if a <= b { (min, max) } else { (max, min) };
        Some(Selection { anchor: self.axis.put(range.anchor, start), cursor: self.axis.put(range.cursor, end) })
    }

    fn layout(self, layout: &mut Layout) {
        let remap = |sizes: &mut BTreeMap<usize, u16>, hidden: &mut BTreeSet<usize>| {
            *sizes = sizes.iter().filter_map(|(&i, &v)| self.map(i).map(|n| (n, v))).collect();
            *hidden = hidden.iter().filter_map(|&i| self.map(i)).collect();
        };
        match self.axis {
            Axis::Row => remap(&mut layout.heights, &mut layout.hidden_rows),
            Axis::Column => remap(&mut layout.widths, &mut layout.hidden_cols),
        }
        let frozen = self.axis.index(layout.freeze);
        if frozen > self.first {
            let value = match self.op {
                Operation::Insert => frozen + self.length(),
                Operation::Delete => frozen - (frozen - self.first).min(self.length()),
                Operation::Move(_) => frozen,
            };
            layout.freeze = self.axis.put(layout.freeze, value.min(self.axis.limit() - 1));
        }
        layout.filter = layout.filter.take().and_then(|mut f| {
            f.range = self.range(f.range)?;
            if matches!(self.axis, Axis::Column) {
                f.col = self.map(f.col)?;
            }
            Some(f)
        });
    }
}

impl Workbook {
    pub fn restructure(&mut self, change: Change, tick: &mut impl FnMut(usize) -> Result<(), String>) -> Result<(), String> {
        let limit = change.axis.limit();
        if change.first > change.last || change.last >= limit || matches!(change.op,Operation::Move(to) if to>limit-change.length()) {
            return Err("Choose a destination within the sheet.".into());
        }
        let original = self.sheet();
        let name = original.name.clone();
        if matches!(change.op, Operation::Insert) && (change.map(change.axis.index(original.last)).is_none() || original.styles.keys().any(|&at| change.cell(at).is_none())) {
            return Err("Inserting here would push data off the sheet.".into());
        }
        let mut moved = Sheet::default();
        moved.name = name.clone();
        moved.pivot = original.pivot.clone();
        if let (Some(pivot), Some(output)) = (&mut moved.pivot, crate::data::pivot_output(original)) {
            // Refresh replaces every cell in this rectangle. Widening it
            // could claim a note moved in from an adjacent row or column.
            pivot.output = change.range(output);
            if pivot.output.is_some_and(|next| next.count() > output.count()) {
                return Err("This would split the pivot table. Insert or move rows or columns outside it.".into());
            }
            if pivot.output.is_none() {
                moved.pivot = None;
            }
        }
        for (row, fields) in original.populated() {
            tick(row)?;
            match change.axis {
                Axis::Row => {
                    if let Some(at) = change.map(row) {
                        moved.set_row(at, fields.to_vec())?;
                    }
                }
                Axis::Column => {
                    let mut dest = Vec::new();
                    for (col, field) in fields.iter().enumerate() {
                        let Some(target) = change.map(col) else { continue };
                        if target >= dest.len() {
                            dest.resize(target + 1, Arc::from(""));
                        }
                        dest[target] = field.clone();
                    }
                    if dest.is_empty() {
                        dest.push(Arc::from(""));
                    }
                    moved.set_row(row, dest)?;
                }
            }
        }
        for (index, (&at, style)) in original.styles.iter().enumerate() {
            if index % 512 == 0 {
                tick(index)?;
            }
            if let Some(cell) = change.cell(at) {
                moved.styles.insert_mut(cell, style.clone());
            }
        }
        moved.layout = original.layout.clone();
        change.layout(&mut moved.layout);
        moved.page = original.page.clone();
        moved.page.area = moved.page.area.and_then(|s| change.range(s));
        moved.charts = original
            .charts
            .iter()
            .cloned()
            .filter_map(|mut chart| {
                chart.range = change.range(chart.range)?;
                Some(chart)
            })
            .collect();
        moved.rules = original
            .rules
            .iter()
            .cloned()
            .filter_map(|mut rule| {
                rule.range = change.range(rule.range)?;
                Some(rule)
            })
            .collect();
        *self.sheet_mut() = moved;
        self.names.retain(|_, r| {
            if r.sheet != self.active {
                return true;
            }
            if let Some(mapped) = change.range(r.range) {
                r.range = mapped;
                true
            } else {
                false
            }
        });
        for (i, sheet) in self.sheets.iter_mut().enumerate() {
            if let Some(p) = &mut sheet.pivot
                && p.source.eq_ignore_ascii_case(&name)
            {
                p.range = change.range(p.range).ok_or("A pivot table uses all the data you would delete.")?;
                if matches!(change.axis, Axis::Column) {
                    p.group = change.map(p.group).ok_or("A pivot table groups by this column.")?;
                    p.measure = change.map(p.measure).ok_or("A pivot table uses this measure.")?;
                    p.across = p.across.and_then(|col| change.map(col));
                }
            }
            adjust_formulas(sheet, tick, |r| {
                if !r.sheet.as_ref().map_or(i == self.active, |s| s.eq_ignore_ascii_case(&name)) {
                    return true;
                }
                let Some(new) = change.range(r.selection()) else { return false };
                r.set_range(new);
                true
            })?;
        }
        Ok(())
    }

    pub fn rename(&mut self, name: &str, tick: &mut impl FnMut(usize) -> Result<(), String>) -> Result<(), String> {
        let name = name.trim();
        let old = self.sheet().name.clone();
        if self.index(name).is_some_and(|i| i != self.active) || !crate::workbook::valid_title(name) {
            return Err("Choose a unique sheet name of up to 63 characters.".into());
        }
        for sheet in &mut self.sheets {
            adjust_formulas(sheet, tick, |r| {
                if r.sheet.as_ref().is_some_and(|s| s.eq_ignore_ascii_case(&old)) {
                    r.sheet = Some(name.to_owned());
                }
                true
            })?;
            if let Some(pivot) = &mut sheet.pivot
                && pivot.source.eq_ignore_ascii_case(&old)
            {
                pivot.source = name.to_owned();
            }
        }
        self.sheet_mut().name = name.to_owned();
        Ok(())
    }

    pub fn remove_sheet(&mut self, tick: &mut impl FnMut(usize) -> Result<(), String>) -> Result<(), String> {
        if self.sheets.len() == 1 {
            return Err("Keep at least one sheet in the workbook.".into());
        }
        let index = self.active;
        let old = self.sheets.remove(index).name;
        self.active = index.min(self.sheets.len() - 1);
        self.names.retain(|_, r| {
            if r.sheet == index {
                return false;
            }
            if r.sheet > index {
                r.sheet -= 1;
            }
            true
        });
        for sheet in &mut self.sheets {
            adjust_formulas(sheet, tick, |r| r.sheet.as_ref().is_none_or(|s| !s.eq_ignore_ascii_case(&old)))?;
            if sheet.pivot.as_ref().is_some_and(|p| p.source.eq_ignore_ascii_case(&old)) {
                sheet.pivot = None;
            }
        }
        Ok(())
    }
}

fn adjust_formulas(sheet: &mut Sheet, tick: &mut impl FnMut(usize) -> Result<(), String>, mut rewrite: impl FnMut(&mut references::Reference) -> bool) -> Result<(), String> {
    let formulas = sheet.formulas.clone();
    let mut last = None;
    let mut values = Vec::new();
    for (i, &at) in formulas.keys().enumerate() {
        if i % 256 == 0 {
            tick(i)?;
        }
        let source = sheet.text(at);
        let updated = references::rewrite(source, &mut rewrite);
        if updated.as_ref() == source {
            continue;
        }
        if last != Some(at.row) {
            if let Some(row) = last {
                sheet.set_row(row, std::mem::take(&mut values))?;
            }
            last = Some(at.row);
            values = sheet.row(at.row).to_vec();
        }
        values[at.col] = updated;
    }
    if let Some(row) = last {
        sheet.set_row(row, values)?;
    }
    Ok(())
}
