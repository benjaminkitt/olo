//! Keep edits in the native form until Save. A delete confirmation owns
//! the row it names, even if another row gets the keyboard meanwhile.

use super::{Change, Cx, Done, Kind, ListModel, Record, Workspace, db, open_alert};

impl Workspace {
    pub(super) fn writable(&self) -> bool {
        self.free()
            && self.remote.is_none()
            && !self.history.showing
            && self.mode == "browse"
            && self.browser.as_ref().is_some_and(|db| db.page.is_some() && db.schema.as_ref().is_some_and(|info| info.read_only.is_none()))
    }

    pub(super) fn selected(&self) -> Option<&Record> {
        let index = self.rows.selected_row()?;
        if self.mode != "browse" || self.grid.deleted.get(index) == Some(&true) {
            return None;
        }
        self.row_at(index).filter(|r| r.editable())
    }

    pub(super) fn valid_draft(&self, change: &Change) -> bool {
        if !self.can_write() {
            return false;
        }
        match change {
            Change::Create { name, columns } => name.chars().count() <= 128 && columns.chars().count() <= 2048,
            Change::Save { original, cells } => {
                let Some(info) = self.browser.as_ref().and_then(|b| b.schema.as_ref()) else { return false };
                info.read_only.is_none()
                    && cells.len() == info.columns.len()
                    && !cells.is_empty()
                    && db::size(cells) <= db::MAX_ROW
                    && cells.iter().all(|c| c.text.len() <= db::MAX_VALUE && c.kind != Kind::Preview)
                    && original.as_ref().is_none_or(|r| r.editable() && r.cells.len() == cells.len())
            }
            Change::Delete(_) => false,
        }
    }

    pub(super) fn start_draft(&mut self, change: Change, field: usize, cx: &mut Cx<Self>) {
        if !self.free() || !self.can_write() || self.history.showing || !self.valid_draft(&change) {
            return;
        }
        self.revision = self.revision.wrapping_add(1);
        self.fields = ListModel::new(false);
        self.draft = Some(change);
        if let Some(Change::Create { name, columns }) = &self.draft {
            self.name.update(cx, |f, cx| f.set_text(name, cx));
            self.columns.update(cx, |f, cx| f.set_text(columns, cx));
            self.name.focus(cx);
        } else {
            self.show_field(field, cx);
        }
        cx.invalidate();
    }

    pub(super) fn new_table(&mut self, cx: &mut Cx<Self>) {
        self.start_draft(Change::Create { name: String::new(), columns: String::new() }, 0, cx);
    }

    pub(super) fn edit(&mut self, existing: bool, cx: &mut Cx<Self>) {
        if !self.writable() {
            return;
        }
        let Some(info) = self.browser.as_ref().and_then(|db| db.schema.as_ref()) else { return };
        let (original, cells) = if existing {
            let Some(row) = self.selected() else { return };
            (Some(row.clone()), row.cells.clone())
        } else {
            (None, vec![db::Cell { kind: Kind::Default, text: String::new() }; info.columns.len()])
        };
        let first = info.columns.iter().position(|c| c.key == 0 && !c.generated).unwrap_or(0);
        self.start_draft(Change::Save { original, cells }, first, cx);
    }

    pub(super) fn show_field(&mut self, index: usize, cx: &mut Cx<Self>) {
        let Some(Change::Save { cells, .. }) = &self.draft else { return };
        let Some(info) = self.browser.as_ref().and_then(|db| db.schema.as_ref()) else { return };
        let index = index.min(cells.len() - 1);
        self.field = index;
        self.fields.select_row(index);
        self.fields.keep_in_sight(index);
        let column = &info.columns[index];
        let cell = &cells[index];
        self.value.update(cx, |f, cx| {
            // A paste already on its way and the undo history belong to the previous column.
            f.clear_secret(cx);
            f.set_byte_limit(Some(db::edit_limit(cells, index)));
            f.set_enabled(!column.generated, cx);
            f.set_name(column.name.clone(), cx);
            f.set_hint(
                match cell.kind {
                    Kind::Blob => "Hexadecimal bytes",
                    Kind::Default => "Leave blank for the column default",
                    Kind::Null => "Type to replace NULL",
                    _ => "",
                },
                cx,
            );
            f.set_text(&cell.text, cx);
        });
        if !column.generated {
            self.value.focus(cx);
        }
        cx.invalidate();
    }

    pub(super) fn set_kind(&mut self, kind: Kind, cx: &mut Cx<Self>) {
        let Some(Change::Save { cells, original }) = &mut self.draft else { return };
        let cell = &mut cells[self.field];
        if kind == Kind::Preview || kind == Kind::Default && original.is_some() {
            return;
        }
        self.revision = self.revision.wrapping_add(1);
        cell.kind = kind;
        if matches!(kind, Kind::Default | Kind::Null) {
            cell.text.clear();
        }
        self.show_field(self.field, cx);
    }

    pub(super) fn value_too_long(&mut self, _: &olo_kit::widgets::ByteLimitExceeded, cx: &mut Cx<Self>) {
        self.error("Use at most 4 KiB per value and 8 KiB per row.", cx);
    }

    pub(super) fn value_changed(&mut self, cx: &mut Cx<Self>) {
        let Some(Change::Save { cells, .. }) = &mut self.draft else { return };
        let input = if self.grid.inline.is_some() { &self.grid.cell } else { &self.value };
        let text = input.read(cx).text();
        let previous = &cells[self.field].text;
        if text == previous {
            return;
        }
        if text.len() > db::edit_limit(cells, self.field) {
            input.update(cx, |f, cx| f.set_text(previous, cx));
            self.error("Use at most 4 KiB per value and 8 KiB per row.", cx);
            return;
        }
        let cell = &mut cells[self.field];
        if matches!(cell.kind, Kind::Null | Kind::Default) {
            cell.kind = Kind::Text;
        }
        self.revision = self.revision.wrapping_add(1);
        cell.text = text.to_owned();
        cx.invalidate();
    }

    pub(super) fn clear_draft(&mut self, cx: &mut Cx<Self>) {
        self.draft = None;
        self.grid.inline = None;
        self.grid.cell.update(cx, super::TextField::clear_secret);
        self.revision = self.revision.wrapping_add(1);
        for field in [&self.name, &self.columns, &self.value] {
            field.update(cx, |f, cx| f.clear_secret(cx));
        }
        self.focus_view(cx);
        cx.invalidate();
    }

    pub(super) fn cancel_draft(&mut self, cx: &mut Cx<Self>) {
        if !self.busy() {
            self.clear_draft(cx);
        }
    }

    pub(super) fn can_save(&self) -> bool {
        if self.busy() {
            return false;
        }
        match &self.draft {
            Some(Change::Create { name, columns }) => !name.trim().is_empty() && !columns.trim().is_empty(),
            Some(Change::Save { original, cells }) => original.as_ref().is_none_or(|row| row.cells != *cells),
            _ => false,
        }
    }

    pub(super) fn save(&mut self, cx: &mut Cx<Self>) {
        if self.can_save()
            && let Some(change) = self.draft.clone()
        {
            self.commit(change, cx);
        }
    }

    fn commit(&mut self, change: Change, cx: &mut Cx<Self>) {
        let Some(db) = &self.browser else { return };
        if !self.can_write() {
            return;
        }
        if self.history.active {
            let label = match &change {
                Change::Create { .. } => "Create Table",
                Change::Save { original: Some(_), .. } => "Edit Row",
                Change::Save { .. } => "Add Row",
                Change::Delete(_) => "Delete Row",
            };
            let group = db::Group::new(&db.at, &olo_kit::words::tr(label), vec![change]);
            if self.stage(group, false, cx) {
                self.clear_draft(cx);
            }
            return;
        }
        let mut at = db.at.clone();
        if matches!(change, Change::Delete(_)) && db.page.as_ref().is_some_and(|p| !p.more && p.rows.len() == 1) {
            at.offset = at.offset.saturating_sub(db::PAGE);
        }
        self.run("Saving changes…", move |stop| db::apply(&at, &change, stop).map(Done::Saved), cx);
    }

    pub(super) fn delete(&mut self, cx: &mut Cx<Self>) {
        if !self.writable() {
            return;
        }
        let Some(row) = self.selected().cloned() else { return };
        let Some(db) = &self.browser else { return };
        let selected = self.rows.selected_rows();
        if selected.len() > 1 {
            let changes = selected.iter().map(|&i| self.row_at(i).filter(|r| r.editable() && self.grid.deleted.get(i) != Some(&true)).cloned().map(Change::Delete)).collect::<Option<Vec<_>>>();
            if let Some(changes) = changes {
                let group = db::Group::new(&db.at, &olo_kit::tr!("Delete rows"), changes);
                self.stage(group, true, cx);
            } else {
                self.error("Select complete rows that haven’t been deleted.", cx);
            }
            return;
        }
        if self.history.active {
            self.commit(Change::Delete(row), cx);
            return;
        }
        let title = db.at.name.chars().take(96).collect::<String>();
        let number = db.at.offset + self.rows.selected_row().unwrap_or(0) + 1;
        let detail: String = row.cells.iter().take(3).map(db::Cell::display).collect::<Vec<_>>().join(" · ").chars().take(120).collect();
        let message = olo_kit::tr!("Delete row {} from “{}”?\n\n{}\n\nYou can’t undo this deletion.", number, title, detail);
        let reply = cx.listener(move |v, answer: &Option<usize>, cx| {
            v.asking = false;
            if *answer == Some(0) {
                v.commit(Change::Delete(row.clone()), cx);
            }
            cx.invalidate();
        });
        self.asking = open_alert(cx, "Databases", "warning", &message, &["Delete Row", "Cancel"], reply).is_some();
        cx.invalidate();
    }
}
