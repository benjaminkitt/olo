//! Review a transaction by operation. Undo and redo stop at a successful commit.

mod rows;

use super::{
    controls::{action_footer, pane, row, well},
    *,
};
use anyhow::ensure;
use olo_kit::{
    metrics as m, px, tr,
    widgets::{Column, ColumnListView, MenuField, StringView, button_row, heading},
};
use std::fmt::Write;

pub(super) const BATCH_BYTES: usize = 2 * 1024 * 1024;

#[derive(Default)]
pub(super) struct History {
    pub active: bool,
    pub showing: bool,
    pub groups: Arc<Vec<db::Group>>,
    pub redo: Vec<db::Group>,
    pub detached: bool,
    pub selection: Option<ListModel>,
    preview: Option<rows::Rows>,
}

impl History {
    pub fn dirty(&self) -> bool {
        !self.groups.is_empty()
    }

    pub fn undo_name(&self) -> Option<&str> {
        self.groups.last().map(|g| g.label.as_str())
    }

    pub fn redo_name(&self) -> Option<&str> {
        self.redo.last().map(|g| g.label.as_str())
    }

    fn push(&mut self, group: db::Group) -> Result<()> {
        ensure!(!self.detached, "Recovered changes can only be copied.");
        ensure!(!group.sql.is_empty() || !group.changes.is_empty(), "No values have changed.");
        ensure!(self.groups.len() < 256 && self.groups.iter().map(db::Group::bytes).sum::<usize>() + group.bytes() <= BATCH_BYTES, "Commit this transaction before adding more changes.");
        self.active = true;
        Arc::make_mut(&mut self.groups).push(group);
        self.redo.clear();
        Ok(())
    }

    // The text view only needs the beginning of a large import. Copy
    // walks the whole group on a worker and stops between records.
    fn text(group: &db::Group, limit: usize, stopped: impl Fn() -> bool) -> String {
        let mut out = String::new();
        for change in &group.changes {
            let row = |r: &Record| r.copied(&(0..r.cells.len()).collect::<Vec<_>>());
            match change {
                Change::Create { name, columns } => {
                    let _ = writeln!(out, "CREATE TABLE {} (id INTEGER PRIMARY KEY, {columns})", db::ident(name));
                }
                Change::Save { original, cells } => {
                    if let Some(old) = original {
                        let _ = writeln!(out, "− {}", row(old));
                    }
                    let _ = writeln!(out, "+ {}", row(&Record { rowid: None, cells: cells.clone() }));
                }
                Change::Delete(old) => {
                    let _ = writeln!(out, "− {}", row(old));
                }
            }
            if stopped() {
                return String::new();
            }
            if out.len() > limit {
                out.push('…');
                return out;
            }
        }
        for sql in &group.sql {
            if stopped() {
                return String::new();
            }
            let _ = writeln!(out, "{};", sql.trim_end_matches(';'));
            if out.len() > limit {
                out.push('…');
                return out;
            }
        }
        out
    }
}

impl Workspace {
    pub(super) fn stage(&mut self, mut group: db::Group, review: bool, cx: &mut Cx<Self>) -> bool {
        if !self.can_write() || self.busy() {
            return false;
        }
        if !group.changes.is_empty()
            && group.sql.is_empty()
            && let Some(schema) = self.browser.as_ref().filter(|b| b.at.name == group.table).and_then(|b| b.schema.as_ref())
            && schema.columns.iter().map(|c| c.name.len()).sum::<usize>() <= db::MAX_ROW
        {
            group.columns = schema.columns.iter().map(|c| c.name.clone()).collect();
        }
        if let Err(error) = self.history.push(group) {
            self.error(error.to_string(), cx);
            return false;
        }
        self.history.showing = review;
        self.history_changed(cx);
        true
    }

    pub(super) fn undo_batch(&mut self, redo: bool, cx: &mut Cx<Self>) {
        if !self.free() || self.history.detached {
            return;
        }
        let history = &mut self.history;
        if redo {
            if let Some(group) = history.redo.pop() {
                Arc::make_mut(&mut history.groups).push(group);
            }
        } else if let Some(group) = Arc::make_mut(&mut history.groups).pop() {
            history.redo.push(group);
        }
        self.history_changed(cx);
    }

    pub(super) fn history_changed(&mut self, cx: &mut Cx<Self>) {
        self.revision = self.revision.wrapping_add(1);
        self.rebuild_overlay();
        let model = ListModel::new(false);
        let count = self.history.groups.len();
        if count != 0 {
            model.select_row(count - 1);
            model.keep_in_sight(count - 1);
        }
        self.history.selection = Some(model);
        self.history.preview = None;
        if self.history.showing {
            self.review_detail(cx);
        }
        self.focus.focus(cx);
        cx.invalidate();
    }

    fn review_detail(&mut self, cx: &mut Cx<Self>) {
        let selected = self.history.selection.as_ref().and_then(ListModel::selected_row);
        let operation = selected.and_then(|i| self.history.groups.get(i).map(|op| (i, op)));
        self.history.preview = operation.and_then(|(i, op)| rows::Rows::new(i, op));
        let text = operation.filter(|_| self.history.preview.is_none()).map(|(_, group)| History::text(group, 48 * 1024, || false)).unwrap_or_default();
        self.detail.update(cx, |v, cx| v.set_text(text, None, cx));
        cx.invalidate();
    }

    pub(super) fn copy_operation(&mut self, cx: &mut Cx<Self>) -> bool {
        let Some(index) = self.history.selection.as_ref().and_then(ListModel::selected_row) else { return false };
        if !self.history.showing || !self.free() || index >= self.history.groups.len() {
            return false;
        }
        let groups = self.history.groups.clone();
        self.run(
            "Copying…",
            move |stop| {
                let text = History::text(&groups[index], usize::MAX, || stop.load(Ordering::Relaxed));
                Ok(Done::Copied(olo_kit::ClipboardItem::new_string(text)))
            },
            cx,
        );
        true
    }

    pub(super) fn finish(&mut self, commit: bool, cx: &mut Cx<Self>) {
        if !self.free() || !self.history.active {
            return;
        }
        if !self.history.dirty() {
            self.history = History::default();
            self.history_changed(cx);
            return;
        }
        if commit && (self.history.detached || !self.can_write()) {
            return;
        }
        let message = match (commit, self.history.groups.len()) {
            (true, 1) => tr!("Commit this operation? You can’t undo it after it’s saved.").into(),
            (false, 1) => tr!("Discard this pending operation?").into(),
            (true, count) => tr!("Commit all {} operations? You can’t undo them after they’re saved.", count),
            (false, count) => tr!("Discard all {} pending operations?", count),
        };
        let action = if commit { "Commit" } else { "Discard" };
        let answer = cx.listener(move |v, choice: &Option<usize>, cx| {
            v.asking = false;
            if *choice == Some(0) {
                if commit {
                    if let Some(b) = &v.browser {
                        let at = b.at.clone();
                        let groups = v.history.groups.clone();
                        v.run("Committing changes…", move |stop| db::commit(&at, &groups, stop).map(Done::Saved), cx);
                    }
                } else {
                    v.history = History::default();
                    v.history_changed(cx);
                }
            }
            cx.invalidate();
        });
        self.asking = open_alert(cx, "Databases", "warning", &message, &[action, "Cancel"], answer).is_some();
        cx.invalidate();
    }

    pub(super) fn operation_list(&self, width: f32, height: f32, cx: &Cx<Self>) -> Element {
        let Some(model) = &self.history.selection else { return pane() };
        if height < 210. || width < 395. {
            if self.history.groups.is_empty() {
                return row().child(StringView::new("No pending changes.").dim(true).cut(true));
            }
            let labels = self
                .history
                .groups
                .iter()
                .map(|g| {
                    let table = olo_kit::style::one_line(&g.table);
                    let count = g.changes.len() + g.sql.len();
                    if table.is_empty() { format!("{} · {count}", g.label).into() } else { format!("{} · {table} · {count}", g.label).into() }
                })
                .collect();
            let picker = MenuField::new("db-pending", labels, model.selected_row().unwrap_or(0)).name("Operation").width(width.max(90.)).opens_below().on_change(cx.listener(|v, &i, cx| {
                if i < v.history.groups.len()
                    && let Some(model) = &v.history.selection
                {
                    model.select_row(i);
                    v.review_detail(cx);
                }
            }));
            return row().child(picker);
        }
        let first = width * 0.31;
        let count = (width * 0.25).min(150.);
        let middle = width - first - count - olo_kit::widgets::SCROLL_BAR - m::TIGHT;
        let columns = vec![Column::new("Operation", first).no_sort(), Column::new("Table", middle).no_sort(), Column::new("Changes", count).right().no_sort()];
        let list = ColumnListView::new(cx, "db-review", model, columns, self.history.groups.len(), |v, cell, g| {
            let Some(op) = v.history.groups.get(cell.row) else { return };
            let text = match cell.column {
                0 => op.label.clone(),
                1 => olo_kit::style::one_line(&op.table).into_owned(),
                _ => (op.changes.len() + op.sql.len()).to_string(),
            };
            cell.text(g, text);
        })
        .empty_text("No pending changes.")
        .on_select(cx.listener(|v, _, cx| v.review_detail(cx)));
        let mut body = pane().w_full();
        if height > 188. {
            let title = if self.history.detached { "Recovered changes" } else { "Pending changes" };
            let label = olo_kit::words::tr(title).to_string();
            let measured = olo_kit::style::text_width(label, olo_kit::style::PLAIN_SIZE, olo_kit::style::ui_font(olo_kit::FontWeight::BOLD));
            let room = (f32::from(measured).ceil() + m::TIGHT).min(width);
            let mut header = row().child(div().w(px(room)).flex_shrink_0().child(heading(title).cut(true)));
            if width > 560. {
                header =
                    header.child(div().flex_1().min_w_0().child(
                        StringView::new(if self.history.detached { "Copy these changes before closing." } else { "Commit saves all operations together." }).dim(true).right(true).cut_words(true),
                    ));
            }
            body = body.child(header);
        }
        if self.has_part("ChangePreview") && height > 284. {
            let count = self.history.groups.len().clamp(2, 8) as f32;
            let header = olo_kit::metrics::CONTROL_HEIGHT + olo_kit::metrics::TIGHT;
            let rows = (count + 1.) * olo_kit::metrics::LABEL_ROW;
            body = body.max_h(px(header + rows + olo_kit::metrics::TIGHT));
        }
        body.child(well().child(list))
    }

    pub(super) fn transaction_actions(&self, width: f32, cx: &Cx<Self>) -> Element {
        let mut actions = button_row().flex_shrink_0().mt(px(m::TIGHT / 2.));
        let detached = self.history.detached;
        let gap = m::SPACING + 2.;
        let back = self.button("Back", "back-review", true, cx).min_width(56.);
        let finish =
            if detached { self.button("Copy", "copy-operation", self.history.dirty(), cx) } else { self.button("Commit…", "commit", self.can_write() && self.history.dirty(), cx).default(true) };
        let mut rollback = self.button(if detached { "Discard…" } else { "Roll Back…" }, "rollback", self.history.active, cx);
        let remaining = width - finish.natural_width() - back.natural_width() - 2. * gap - m::TIGHT;
        if !detached && rollback.natural_width() > remaining {
            rollback = self.button("Discard…", "rollback", self.history.active, cx).min_width(56.);
        }
        if detached {
            actions = actions.child(finish).child(back).child(rollback);
        } else {
            let undo = self.button("Undo", "undo-change", self.history.undo_name().is_some(), cx);
            let redo = self.button("Redo", "redo-change", self.history.redo_name().is_some(), cx);
            if remaining >= rollback.natural_width() + undo.natural_width() + redo.natural_width() + 2. * gap {
                actions = actions.child(undo).child(redo);
            }
            actions = actions.child(back);
            if remaining >= rollback.natural_width() {
                actions = actions.child(rollback);
            }
            actions = actions.child(finish);
        }
        if detached { actions } else { action_footer(actions) }
    }

    pub(super) fn change_preview(&self, width: f32, cx: &Cx<Self>) -> Element {
        self.history.preview.as_ref().map_or_else(|| well().child(&self.detail), |preview| preview.view(width, cx))
    }

    pub(super) fn history_panel(&self, width: f32, height: f32, cx: &Cx<Self>) -> Element {
        let mut body = pane().w_full();
        if width > 760. && height < 310. {
            body = body.child(div().flex().flex_row().gap(px(20.)).min_h_0().flex_1().child(self.operation_list((width - 20.) / 2., height, cx)).child(self.change_preview((width - 20.) / 2., cx)));
        } else {
            body = body.child(self.operation_list(width, height, cx)).child(self.change_preview(width, cx));
        }
        body.child(self.transaction_actions(width, cx))
    }
}
