//! Table-wide search, inline edits and a typed clipboard with a TSV fallback.

use super::{controls::row, *};
use anyhow::{Context, ensure};
use db::{Cell, Filter, Group};
use olo_kit::{
    ClipboardItem, clipboard, px, tr,
    widgets::{Column, MenuField, TextControl},
};

// Other apps receive escaped TSV. Databases also offers one typed JSON array
// per row so a second process can distinguish SQL NULL, text and binary data.
const TYPED: &str = "application/x-olo-database-rows";
const TSV: &str = "text/tab-separated-values";
const CSV: &str = "text/csv";
const ROW_LIMIT: usize = 6 * db::MAX_ROW + 256 * 32;

pub(super) fn can_paste() -> bool {
    clipboard::has_text() || clipboard::types().iter().any(|m| matches!(m.as_str(), TYPED | TSV | CSV))
}

pub(super) struct Grid {
    pub filter: Filter,
    pub applied: Filter,
    pub search: Child<TextField>,
    pub finding: bool,
    pub cell: Child<TextField>,
    pub inline: Option<usize>,
    pub column: usize,
    pub overlays: Vec<Option<Record>>,
    pub deleted: Vec<bool>,
    pub epoch: u64,
}

impl Grid {
    pub fn new(cx: &mut Cx<Workspace>) -> Self {
        let search = cx.new_view(|_| TextField::new().name("Search table").no_controls().max_len(256).keeps_enter());
        cx.subscribe(&search, |v: &mut Workspace, event: &TextFieldEvent, cx| {
            if matches!(event, TextFieldEvent::Entered) {
                v.search(cx);
            }
        });
        let cell = cx.new_view(|_| TextField::new().name("Cell value").max_len(db::MAX_VALUE).keeps_enter());
        cx.subscribe(&cell, |v: &mut Workspace, event: &TextFieldEvent, cx| {
            if v.grid.inline.is_none() {
                return;
            }
            if matches!(event, TextFieldEvent::Entered) {
                v.save_inline(cx);
            }
            if matches!(event, TextFieldEvent::Changed) {
                v.revision = v.revision.wrapping_add(1);
                if let Some(Change::Save { cells, .. }) = &mut v.draft {
                    let col = &mut cells[v.field];
                    col.text = v.grid.cell.read(cx).text().to_owned();
                    if col.kind == Kind::Null {
                        col.kind = Kind::Text;
                    }
                }
                cx.invalidate();
            }
        });
        Self { filter: Filter::default(), applied: Filter::default(), search, finding: false, cell, inline: None, column: 0, overlays: Vec::new(), deleted: Vec::new(), epoch: 0 }
    }

    pub fn restore_filter(&mut self, filter: Filter, cx: &mut Cx<Workspace>) {
        self.reset(cx);
        self.finding = !filter.search.is_empty() || !filter.equals.is_empty();
        self.search.update(cx, |field, cx| {
            field.set_text(&filter.search, cx);
            if let [(_, value)] = filter.equals.as_slice()
                && filter.column.is_some()
            {
                field.set_hint(format!("= {}", value.display()), cx);
            } else if !filter.equals.is_empty() {
                field.set_hint("Related rows", cx);
            }
        });
        self.filter = filter;
    }

    pub fn reset(&mut self, cx: &mut Cx<Workspace>) {
        self.column = 0;
        self.finding = false;
        self.filter = Filter::default();
        self.search.update(cx, |f, cx| {
            f.clear_secret(cx);
            f.set_hint("", cx);
        });
    }
}

impl Workspace {
    pub(super) fn grid_hit(&mut self, columns: &[Column], row: usize, at: olo_kit::Point<Pixels>) {
        let model = if self.mode == "query" { &self.result_rows } else { &self.rows };
        let x = at.x - model.rows_bounds().left() - model.scroll().offset().x;
        if let Some(column) = (0..columns.len()).find(|&i| {
            let bounds = model.cell_bounds(columns, row, i);
            x >= bounds.left() && x < bounds.right()
        }) {
            self.grid.column = column;
        }
    }

    pub(super) fn row_at(&self, i: usize) -> Option<&Record> {
        if self.mode == "browse"
            && let Some(Some(row)) = self.grid.overlays.get(i)
        {
            return Some(row);
        }
        self.visible_page()?.rows.get(i)
    }

    pub(super) fn rebuild_overlay(&mut self) {
        self.grid.epoch = self.grid.epoch.wrapping_add(1);
        self.grid.overlays.clear();
        self.grid.deleted.clear();
        let Some(browser) = &self.browser else { return };
        let Some(page) = &browser.page else { return };
        if self.history.detached || self.remote.is_some() || !self.history.dirty() {
            return;
        }
        self.grid.overlays.resize(page.rows.len(), None);
        self.grid.deleted.resize(page.rows.len(), false);
        for group in self.history.groups.iter().filter(|g| g.table == browser.at.name) {
            for edit in &group.changes {
                let (original, cells) = match edit {
                    Change::Save { original: Some(r), cells } => (r, Some(cells)),
                    Change::Delete(r) => (r, None),
                    _ => continue,
                };
                for (i, row) in page.rows.iter().enumerate() {
                    if self.grid.overlays[i].as_ref().unwrap_or(row) == original {
                        if let Some(cells) = cells {
                            self.grid.overlays[i] = Some(Record { rowid: row.rowid, cells: cells.clone() });
                        } else {
                            self.grid.deleted[i] = true;
                        }
                        break;
                    }
                }
            }
        }
    }

    pub(super) fn edit_cell(&mut self, cx: &mut Cx<Self>) {
        if !self.writable() {
            return;
        }
        let Some(index) = self.rows.selected_row() else { return };
        let Some(record) = self.selected().cloned() else { return };
        let col = self.grid.column;
        let Some(cell) = record.cells.get(col) else { return };
        let Some(column) = self.browser.as_ref().and_then(|b| b.schema.as_ref()).and_then(|s| s.columns.get(col)) else { return };
        if column.generated {
            return;
        }
        if cell.text.contains(['\n', '\r', '\t']) || cell.kind == Kind::Blob {
            self.start_draft(Change::Save { cells: record.cells.clone(), original: Some(record) }, col, cx);
            return;
        }
        self.grid.inline = Some(index);
        self.field = col;
        self.grid.cell.update(cx, |f, cx| {
            f.clear_secret(cx);
            f.set_name(column.name.clone(), cx);
            f.set_hint(if cell.kind == Kind::Null { "NULL" } else { "" }, cx);
            f.set_text(cell.text.clone(), cx);
            f.select_all_text(cx);
        });
        self.draft = Some(Change::Save { cells: record.cells.clone(), original: Some(record) });
        self.revision = self.revision.wrapping_add(1);
        self.grid.cell.focus(cx);
        cx.invalidate();
    }

    pub(super) fn save_inline(&mut self, cx: &mut Cx<Self>) {
        if self.busy() || self.grid.inline.is_none() {
            return;
        }
        let Some(Change::Save { original: Some(old), cells }) = &self.draft else { return };
        if old.cells == *cells {
            self.cancel_draft(cx);
            return;
        }
        if let Err(err) = cells[self.field].value() {
            self.error(err.to_string(), cx);
            return;
        }
        if !self.valid_draft(self.draft.as_ref().unwrap()) {
            self.error("Use at most 4 KiB per value and 8 KiB per row.", cx);
            return;
        }
        self.history.active = true;
        self.save(cx);
        self.rows.focus(cx);
    }

    pub(super) fn search(&mut self, cx: &mut Cx<Self>) {
        if !self.free() {
            return;
        }
        self.grid.filter.equals.clear();
        self.grid.filter.search = self.grid.search.read(cx).text().to_owned();
        self.refresh_grid(cx);
    }

    pub(super) fn refresh_grid(&mut self, cx: &mut Cx<Self>) {
        if !self.free() {
            return;
        }
        if let Some(b) = &self.browser {
            self.load(Location { offset: 0, ..b.at.clone() }, cx);
        }
    }

    pub(super) fn search_bar(&self, width: f32, cx: &Cx<Self>) -> Element {
        let mut labels = vec![tr!("All columns").into()];
        let mut selected = 0;
        if let Some(info) = self.browser.as_ref().and_then(|b| b.schema.as_ref()) {
            for (i, col) in info.columns.iter().enumerate() {
                labels.push(olo_kit::style::one_line(&col.name).into_owned().into());
                if Some(&col.name) == self.grid.filter.column.as_ref() {
                    selected = i + 1;
                }
            }
        }
        let menu = MenuField::new("db-find-column", labels, selected).name("Search column").width((width * 0.33).clamp(112., 195.)).on_change(cx.listener(|v, &i: &usize, cx| {
            v.grid.filter.column = i.checked_sub(1).and_then(|n| v.browser.as_ref()?.schema.as_ref()?.columns.get(n)).map(|c| c.name.clone());
            v.grid.search.focus(cx);
            cx.invalidate();
        }));
        row()
            .child(menu)
            .child(div().min_w(px(38.)).flex_1().child(TextControl::new(cx, &self.grid.search)))
            .child(self.button("Find", "find-table", self.free(), cx).min_width(48.))
            .child(self.button("Clear", "clear-filter", self.free(), cx).min_width(48.))
    }

    pub(super) fn filter_value(&mut self, cx: &mut Cx<Self>) {
        if !self.free() || self.mode != "browse" {
            return;
        }
        let Some(index) = self.rows.selected_row() else { return };
        let i = self.grid.column;
        let Some(name) = self.browser.as_ref().and_then(|b| b.schema.as_ref()).and_then(|s| s.columns.get(i)).map(|c| c.name.clone()) else { return };
        let Some(cell) = self.row_at(index).and_then(|r| r.cells.get(i)).filter(|c| c.kind != Kind::Preview).cloned() else { return };
        self.grid.reset(cx);
        self.grid.filter.column = Some(name.clone());
        self.grid.filter.equals = vec![(name, cell.clone())];
        self.grid.finding = true;
        self.grid.search.update(cx, |f, cx| f.set_hint(format!("= {}", cell.display()), cx));
        self.refresh_grid(cx);
    }

    fn ordered_columns(&self, model: &ListModel) -> Vec<usize> {
        let Some(page) = self.visible_page() else { return vec![] };
        let columns = page.columns.iter().map(|name| Column::new(olo_kit::style::one_line(name).into_owned(), 0.)).collect::<Vec<_>>();
        model.column_order(&columns)
    }

    pub(super) fn copy_grid(&mut self, cx: &mut Cx<Self>) -> bool {
        let Some((_, model)) = self.copy_source(cx) else { return false };
        let order = self.ordered_columns(model);
        let mut rows = Vec::new();
        for index in model.selected_rows() {
            let Some(row) = self.row_at(index).filter(|r| r.editable() && r.cells.len() == order.len()) else { return false };
            rows.push(row.clone());
        }
        self.run(
            "Copying…",
            move |stop| {
                let mut typed = Vec::new();
                let mut text = String::new();
                for row in rows {
                    ensure!(!stop.load(Ordering::Relaxed), "Stopped.");
                    if !typed.is_empty() {
                        typed.push(b'\n');
                        text.push('\n');
                    }
                    text.push_str(&row.copied(&order));
                    serde_json::to_writer(&mut typed, &order.iter().map(|&i| &row.cells[i]).collect::<Vec<_>>())?;
                }
                Ok(Done::Copied(ClipboardItem::new_string(text.clone()).and_data(TSV, text.into_bytes()).and_data(TYPED, typed)))
            },
            cx,
        );
        true
    }

    pub(super) fn paste_grid(&mut self, cx: &mut Cx<Self>) {
        if !self.writable() {
            return;
        }
        let Some(b) = &self.browser else { return };
        let at = b.at.clone();
        let order = self.ordered_columns(&self.rows);
        let first = self.rows.selected_row();
        let col = if first.is_some() { self.grid.column } else { order.first().copied().unwrap_or(0) };
        let revision = self.agent_revision(cx);
        let view = cx.doer();
        clipboard::paste_bounded_first(
            |offered| {
                [TYPED, TSV, CSV]
                    .into_iter()
                    .chain(clipboard::TEXT_TYPES)
                    .find(|mime| offered.iter().any(|m| m == mime))
                    .map(|mime| (mime, if mime == TYPED { (ROW_LIMIT + 1) * db::PAGE } else { 1024 * 1024 }))
                    .into_iter()
                    .collect()
            },
            |mime, data| match data {
                Ok(bytes) => Some(pasted(mime, &bytes)),
                Err(clipboard::ReadError::TooLarge) => Some(Err(anyhow::anyhow!("Paste up to 1 MiB at a time."))),
                Err(clipboard::ReadError::Unavailable) => None,
            },
            move |item| {
                let Some(item) = item else { return };
                view.run(move |v, cx| {
                    // A slow owner can answer after the selection, column order
                    // or connection has changed. Never retarget that paste.
                    if revision != v.agent_revision(cx) || !v.writable() || v.active(cx).is_some() || v.ordered_columns(&v.rows) != order {
                        return;
                    }
                    let input = match item {
                        Ok(rows) if !rows.is_empty() => rows,
                        Ok(_) => return,
                        Err(error) => return v.error(error.to_string(), cx),
                    };
                    let Some(info) = v.browser.as_ref().and_then(|b| b.schema.clone()) else { return };
                    let existing = first.map(|index| (index..db::PAGE).take(input.len()).take_while(|&i| v.grid.deleted.get(i) != Some(&true)).map_while(|i| v.row_at(i).cloned()).collect::<Vec<_>>());
                    v.run(
                        "Reading clipboard…",
                        move |stop| {
                            ensure!(input.len() * info.columns.len() <= 49152, "Paste fewer rows at a time.");
                            let mut edits = Vec::new();
                            let start = order.iter().position(|&i| i == col).context("Choose a destination column.")?;
                            for (n, cells) in input.into_iter().enumerate() {
                                ensure!(!stop.load(Ordering::Relaxed), "Stopped.");
                                let original =
                                    existing.as_ref().map(|rows| rows.get(n).filter(|r| r.editable()).cloned().context("The paste extends beyond the editable rows on this page.")).transpose()?;
                                let mut values = original.as_ref().map(|r| r.cells.clone()).unwrap_or_else(|| vec![Cell { kind: Kind::Default, text: String::new() }; info.columns.len()]);
                                ensure!(start + cells.len() <= order.len(), "The paste extends beyond the last column.");
                                for (i, value) in cells.into_iter().enumerate() {
                                    let index = order[start + i];
                                    ensure!(!info.columns[index].generated, "Generated columns are read-only.");
                                    ensure!(value.text.len() <= db::MAX_VALUE, "Use at most 4 KiB per value and 8 KiB per row.");
                                    ensure!(!value.text.contains('\0') && (value.kind != Kind::Null || value.text.is_empty()), "Choose a value type.");
                                    value.value()?;
                                    values[index] = value;
                                }
                                ensure!(db::size(&values) <= db::MAX_ROW, "Use at most 4 KiB per value and 8 KiB per row.");
                                if original.as_ref().is_none_or(|r| r.cells != values) {
                                    edits.push(Change::Save { original, cells: values });
                                }
                            }
                            Ok(Done::Staged(Group::new(&at, &tr!("Paste rows"), edits)))
                        },
                        cx,
                    );
                });
            },
        );
    }
}

fn pasted(mime: &str, bytes: &[u8]) -> Result<Vec<Vec<Cell>>> {
    let mut out: Vec<Vec<Cell>> = Vec::new();
    if mime == TYPED {
        for line in bytes.split(|&b| b == b'\n') {
            ensure!(out.len() < db::PAGE && line.len() <= ROW_LIMIT, "Paste fewer rows at a time.");
            let cells: Vec<Cell> = serde_json::from_slice(line)?;
            ensure!(!cells.is_empty() && cells.len() <= 256 && out.first().is_none_or(|r| r.len() == cells.len()), "Choose a value type.");
            out.push(cells);
        }
        return Ok(out);
    }
    let delimiter = if mime == CSV { b',' } else { b'\t' };
    let mut reader = csv::ReaderBuilder::new().delimiter(delimiter).has_headers(false).from_reader(bytes);
    for record in reader.records() {
        let record = record?;
        ensure!(out.len() < 1024 && record.len() <= 256, "Paste up to 1,024 rows and 256 columns at a time.");
        ensure!((out.len() + 1) * record.len() <= 49152, "Paste fewer rows at a time.");
        out.push(record.iter().map(|s| Cell { kind: Kind::Text, text: s.into() }).collect());
    }
    Ok(out)
}
