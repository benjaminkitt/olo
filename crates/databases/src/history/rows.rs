//! A pending edit shows the original and replacement on adjacent lines.
//! Keep an index into the staged operation. Only the width sample copies cells.

use super::*;
use crate::{controls::Widths, db::Cell};
use olo_kit::{FontWeight, metrics as m, style};

#[derive(Clone, Copy)]
struct Line {
    edit: usize,
    before: bool,
}

impl Line {
    fn values<'a>(&self, changes: &'a [Change]) -> Option<(&'static str, &'a [Cell], Option<&'a [Cell]>)> {
        match changes.get(self.edit)? {
            Change::Save { original: Some(old), cells } if self.before => Some(("Before", &old.cells, Some(cells))),
            Change::Save { original: Some(old), cells } => Some(("After", cells, Some(&old.cells))),
            Change::Save { original: None, cells } => Some(("Added", cells, None)),
            Change::Delete(old) => Some(("Removed", &old.cells, None)),
            Change::Create { .. } => None,
        }
    }
}

pub(super) struct Rows {
    group: usize,
    lines: Vec<Line>,
    order: Vec<usize>,
    sample: Page,
    widths: RefCell<Widths>,
    model: ListModel,
}

impl Rows {
    pub(super) fn new(group: usize, op: &db::Group) -> Option<Self> {
        if op.columns.is_empty() || op.changes.is_empty() || !op.sql.is_empty() {
            return None;
        }
        let mut lines = Vec::with_capacity(op.changes.len());
        let mut changed = vec![false; op.columns.len()];
        for (edit, change) in op.changes.iter().enumerate() {
            if matches!(change, Change::Create { .. }) {
                return None;
            }
            if let Change::Save { original: Some(old), cells } = change {
                for (differs, (before, after)) in changed.iter_mut().zip(old.cells.iter().zip(cells)) {
                    *differs |= before != after;
                }
                lines.push(Line { edit, before: true });
            }
            lines.push(Line { edit, before: false });
        }
        // Lead with edited fields so a narrow review shows the difference
        // without scrolling across the unchanged part of the record.
        let mut order = (0..op.columns.len()).collect::<Vec<_>>();
        order.sort_by_key(|&i| !changed[i]);
        let mut rows = Vec::with_capacity(lines.len().min(16));
        for line in lines.iter().take(16) {
            let (_, cells, _) = line.values(&op.changes)?;
            if cells.len() != op.columns.len() {
                return None;
            }
            // Keep the full before/after text for one edited note.
            if op.changes.len() == 1 && cells.iter().any(|c| c.text.len() > 256 || c.text.contains(['\n', '\t', '\r'])) {
                return None;
            }
            rows.push(Record { rowid: None, cells: order.iter().map(|&i| cells[i].clone()).collect() });
        }
        let columns = order.iter().map(|&i| op.columns[i].clone()).collect();
        let sample = Page { columns, rows, offset: 0, more: false };
        Some(Self { group, lines, order, sample, widths: RefCell::default(), model: ListModel::new(false) })
    }

    pub(super) fn view(&self, width: f32, cx: &Cx<Workspace>) -> Element {
        let first = (width * 0.16).clamp(82., 120.);
        let mut columns = vec![Column::new("Row", first).no_sort()];
        columns.extend(self.widths.borrow_mut().columns(&self.sample, width - first - m::TIGHT, cx.scale_factor()).into_iter().map(Column::no_sort));
        let list = ColumnListView::new(cx, "db-change-rows", &self.model, columns, self.lines.len(), |v, cell, g| {
            let Some(preview) = v.history.preview.as_ref() else { return };
            let Some(op) = v.history.groups.get(preview.group) else { return };
            let Some(line) = preview.lines.get(cell.row) else { return };
            let Some((label, values, other)) = line.values(&op.changes) else { return };
            if cell.column == 0 {
                cell.text(g, olo_kit::words::tr(label).to_string());
                return;
            }
            let Some(&i) = preview.order.get(cell.column - 1) else { return };
            let Some(value) = values.get(i) else { return };
            if !line.before && other.is_some_and(|old| old.get(i) != Some(value)) {
                cell.text_with(g, value.display(), style::ui_font(FontWeight::BOLD), cell.text_color);
            } else {
                cell.text(g, value.display());
            }
        });
        well().child(list)
    }
}
