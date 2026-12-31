//! Session handoff may reopen local files. A crash copy has no destination
//! and displays pending changes without attaching them to a database.

use super::*;
use db::{Cell, Group};
use notebook::Draft;

// Older handoffs stored a bare Location. Keep its fields at the top level.
#[derive(serde::Serialize, serde::Deserialize)]
struct SavedSource {
    #[serde(flatten)]
    at: Location,
    #[serde(default)]
    filter: db::Filter,
}

impl Workspace {
    pub fn recovery_revision(&self, cx: &WindowCx) -> Option<u64> {
        (self.dirty_sql() || self.history.dirty() || self.design_dirty(cx) || self.draft.is_some() || self.resume.as_ref().is_some_and(|r| r.draft.is_some())).then_some(self.revision)
    }

    pub fn recovery(&self, cx: &WindowCx) -> Box<dyn FnOnce() -> Value + Send> {
        let draft = self.resume.as_ref().and_then(|r| r.draft.clone()).or_else(|| self.draft.clone());
        let mut groups = self.history.groups.clone();
        let design = self.design_snapshot(cx).filter(design::Draft::dirty).map(|draft| {
            let table = self.resume.as_ref().map(|r| &r.at.name).or_else(|| self.browser.as_ref().map(|b| &b.at.name));
            draft.recovered(table.map(String::as_str).unwrap_or_default())
        });
        let mut editors = self.drafts(cx);
        editors.retain(|d| d.dirty);
        for d in &mut editors {
            d.title.clear();
        }
        Box::new(move || {
            if let Some(group) = design {
                Arc::make_mut(&mut groups).push(group);
            }
            json!({"version":1, "editors":editors, "changes":groups.as_slice(), "draft":draft})
        })
    }

    pub fn recover(&mut self, state: &Value, cx: &mut Cx<Self>) -> bool {
        if !self.can_switch() || self.browser.is_some() || self.dirty_sql() || state["version"] != 1 {
            return false;
        }
        let Ok(mut drafts) = serde_json::from_value::<Vec<Draft>>(state["editors"].clone()) else { return false };
        let Ok(mut groups) = serde_json::from_value::<Vec<Group>>(state["changes"].clone()) else { return false };
        if let Ok(draft) = serde_json::from_value::<Change>(state["draft"].clone()) {
            groups.push(Group { label: olo_kit::tr!("Unfinished edit").into(), table: String::new(), version: -1, columns: vec![], changes: vec![draft], sql: vec![] });
        }
        if groups.is_empty() && drafts.is_empty()
            || drafts.len() > 16
            || drafts.iter().any(|d| d.text.len() > notebook::SQL_LIMIT * 4)
            || groups.len() > 257
            || groups.iter().map(Group::bytes).sum::<usize>() > history::BATCH_BYTES + 64 * 1024
        {
            return false;
        }
        for d in &mut drafts {
            d.dirty = true;
            d.title.clear();
        }
        if !drafts.is_empty() {
            self.restore_sql(drafts, 0, cx);
        }
        self.choose("query", cx);
        self.history.active = !groups.is_empty();
        self.history.detached = !groups.is_empty();
        self.history.showing = !groups.is_empty();
        self.history.groups = Arc::new(groups);
        self.history_changed(cx);
        true
    }

    pub fn layout_preferences(&self) -> Value {
        json!({"width":self.sidebar.width(),"collapsed":self.sidebar.collapsed(),"pane":self.pinned})
    }

    pub fn restore_layout_preferences(&mut self, state: &Value, cx: &mut Cx<Self>) {
        self.pinned = match state["pane"].as_str() {
            Some("browse") => Some("browse"),
            Some("schema") => Some("schema"),
            Some("query") => Some("query"),
            _ => None,
        };
        let width = state["width"].as_f64().filter(|n| n.is_finite() && *n > 0.).map(|n| n.min(1200.) as f32);
        self.sidebar = olo_kit::widgets::SidePane::new(196., 140.).restored(width, state["collapsed"].as_bool().unwrap_or(false));
        cx.invalidate();
    }

    pub fn snapshot(&self, cx: &WindowCx) -> Value {
        let (at, draft, field) = match &self.resume {
            Some(pending) => (Some(&pending.at), &pending.draft, pending.field),
            None => (self.browser.as_ref().filter(|_| self.remote.is_none()).map(|b| &b.at), &self.draft, self.field),
        };
        let locations: Vec<_> = self.connections.iter().filter(|s| s.remote.is_none()).map(|s| SavedSource { at: s.at.clone(), filter: s.filter.clone() }).collect();
        json!({"at":at, "locations":locations, "draft":draft, "field":field, "design":self.design_snapshot(cx),
            "sql":self.sql.read(cx).text(), "changed":self.sql_changed, "editors":self.drafts(cx), "active":self.book.active,
            "changes":self.history.groups.as_slice(), "redo":self.history.redo, "begun":self.history.active, "detached":self.history.detached,
            "filter":if self.remote.is_none() { Some(&self.grid.filter) } else { None },
            "pinned":self.pinned,"collapsed":self.sidebar.collapsed(),"side":self.sidebar.width()})
    }

    pub fn restore(&mut self, state: &Value, cx: &mut Cx<Self>) {
        if !self.can_switch() || self.browser.is_some() || self.dirty_sql() {
            return;
        }
        if state.get("side").is_some() {
            self.restore_layout_preferences(&json!({"width":state["side"],"collapsed":state["collapsed"],"pane":state["pinned"]}), cx);
        }
        if let Ok(drafts) = serde_json::from_value::<Vec<Draft>>(state["editors"].clone()) {
            self.restore_sql(drafts, state["active"].as_u64().unwrap_or(0) as usize, cx);
        } else if let Some(sql) = state["sql"].as_str().filter(|s| s.chars().count() <= 4096) {
            self.sql_changed = state["changed"].as_bool().unwrap_or(false);
            self.sql.update(cx, |f, cx| f.set_text(sql, cx));
        }
        let at = serde_json::from_value::<Location>(state["at"].clone()).ok().filter(|a| a.file.path.is_absolute() && a.offset <= i64::MAX as usize);
        if let Ok(locations) = serde_json::from_value::<Vec<SavedSource>>(state["locations"].clone()) {
            self.connections =
                locations.into_iter().filter(|l| l.at.file.path.is_absolute() && l.at.offset <= i64::MAX as usize).map(|s| connections::Source { at: s.at, filter: s.filter, remote: None }).collect();
            self.source = self.connections.iter().position(|s| at.as_ref().is_some_and(|a| s.at.file == a.file));
        }
        if let Ok(groups) = serde_json::from_value::<Vec<Group>>(state["changes"].clone()) {
            self.history.active = state["begun"].as_bool().unwrap_or(false) || !groups.is_empty();
            self.history.detached = state["detached"].as_bool().unwrap_or(false) || at.is_none() && !groups.is_empty();
            self.history.showing = self.history.detached;
            self.history.groups = Arc::new(groups);
            self.history.redo = serde_json::from_value(state["redo"].clone()).unwrap_or_default();
            self.history_changed(cx);
        }
        let Some(at) = at else {
            cx.invalidate();
            return;
        };
        if let Ok(filter) = serde_json::from_value::<db::Filter>(state["filter"].clone()) {
            self.grid.restore_filter(filter, cx);
        }
        let draft = serde_json::from_value::<Change>(state["draft"].clone()).ok().filter(|c| !matches!(c, Change::Delete(_)));
        let design = serde_json::from_value::<design::Draft>(state["design"].clone()).ok().filter(|_| draft.is_none());
        if draft.is_some() || design.is_some() || self.dirty_sql() || self.history.dirty() {
            self.resume = Some(Recovery { at: at.clone(), draft, design, field: state["field"].as_u64().unwrap_or_default() as usize });
        }
        self.load(at, cx);
    }

    /// Keep a pending approval tied to its page, selection and query.
    /// SQLite jobs advance revision on completion, even on clean pages.
    pub fn agent_revision(&self, cx: &WindowCx) -> u64 {
        let rows = if self.mode == "query" { self.result_rows.state() } else { self.rows.state() };
        let editor = self.sql.read(cx);
        let page = self.visible_page().map(|p| (p.offset, p.rows.len(), p.more));
        let target = (
            (self.revision, self.grid.epoch, self.mode, self.source, page),
            (self.grid.column, &rows.selected, rows.cursor, rows.sort, self.schema.selected_row(), self.field),
            (self.book.active, self.book.selected, self.book.outputs.len(), editor.written(), editor.selection()),
            (self.free(), self.history.showing, self.history.selection.as_ref().and_then(ListModel::selected_row)),
        );
        // Retain all bits through a client that represents JSON numbers as doubles.
        olo_kit::style::key(target) & ((1_u64 << 53) - 1)
    }

    /// The host checks grants. Document edits can only prepare a change
    /// in the current page. Saving and executing SQL are separate UI actions.
    pub fn agent_document(&mut self, request: &Value, cx: &mut Cx<Self>) -> Result<Value, String> {
        match request["action"].as_str() {
            Some("inspect") => {
                let first = request["start"].as_u64().unwrap_or(0).min(db::PAGE as u64) as usize;
                let limit = request["limit"].as_u64().unwrap_or(8).min(16) as usize;
                let page = self.visible_page();
                let rows: Vec<_> = (first..first + limit)
                    .map_while(|i| self.row_at(i))
                    .map(|row| {
                        row.cells
                            .iter()
                            .take(64)
                            .map(|c| {
                                // Preserve tabs, line breaks and the distinction between
                                // an empty string, literal “NULL” and a SQL NULL.
                                let end = c.text.floor_char_boundary(c.text.len().min(256));
                                let value = (c.kind != Kind::Null).then(|| &c.text[..end]);
                                json!({"kind": c.kind, "value": value, "truncated": c.kind == Kind::Preview || end != c.text.len()})
                            })
                            .collect::<Vec<_>>()
                    })
                    .collect();
                let columns = page.map(|p| p.columns.iter().take(64).collect::<Vec<_>>()).unwrap_or_default();
                let table = self.browser.as_ref().map(|b| &b.at.name);
                let mut operations = Vec::new();
                if self.writable() {
                    operations.push("set-cell");
                }
                if self.free() && !self.history.detached {
                    if self.history.dirty() {
                        operations.push("undo");
                    }
                    if !self.history.redo.is_empty() {
                        operations.push("redo");
                    }
                }
                Ok(json!({"view":self.mode, "table":table, "columns":columns, "rows":rows, "start":first,
                    "offset":page.map(|p|p.offset), "more":page.is_some_and(|p| p.more), "operations":operations,
                    "pending":self.history.groups.len(),"revision":self.agent_revision(cx)}))
            }
            Some("edit") if self.free() && !self.history.detached => {
                if request.get("revision").is_some_and(|r| r.as_u64() != Some(self.agent_revision(cx))) {
                    return Err("The page changed. Inspect it again.".into());
                }
                match request["op"].as_str() {
                    Some("undo") if self.history.dirty() => self.undo_batch(false, cx),
                    Some("redo") if !self.history.redo.is_empty() => self.undo_batch(true, cx),
                    Some("set-cell") if self.writable() => {
                        let index = request["row"].as_u64().ok_or("Choose a row.")? as usize;
                        let column = request["column"].as_u64().ok_or("Choose a column.")? as usize;
                        let db = self.browser.as_ref().ok_or("Open a database.")?;
                        let Some(info) = db.schema.as_ref().and_then(|s| s.columns.get(column)).filter(|c| !c.generated) else { return Err("Choose an editable column.".into()) };
                        let record = self.row_at(index).filter(|r| r.editable() && self.grid.deleted.get(index) != Some(&true)).ok_or("Choose an editable row.")?;
                        let mut cells = record.cells.clone();
                        let kind = serde_json::from_value(request["kind"].clone()).map_err(|_| "Choose a value type.")?;
                        let text = if kind == Kind::Null && request["value"].is_null() { String::new() } else { request["value"].as_str().ok_or("Check the cell value.")?.to_owned() };
                        let cell = Cell { kind, text };
                        if cell.text.len() > db::MAX_VALUE || cell.text.contains('\0') || cell.kind == Kind::Null && (!cell.text.is_empty() || info.required) {
                            return Err("Check the cell value.".into());
                        }
                        cell.value().map_err(|e| e.to_string())?;
                        cells[column] = cell;
                        if cells == record.cells || db::size(&cells) > db::MAX_ROW {
                            return Err("The row is unchanged or too large.".into());
                        }
                        let edit = Change::Save { original: Some(record.clone()), cells };
                        let group = Group::new(&db.at, &olo_kit::tr!("Edit Cell"), vec![edit]);
                        if !self.stage(group, false, cx) {
                            return Err("The pending changes are full.".into());
                        }
                    }
                    _ => return Err("This edit isn’t available.".into()),
                }
                Ok(json!({"revision":self.agent_revision(cx),"pending":self.history.groups.len()}))
            }
            _ => Err("This document action isn’t available.".into()),
        }
    }
}
