//! SQL editors keep their own undo stacks. Results keep the statement that produced them.

use super::{
    controls::{multiline, pane, row, well},
    *,
};
use olo_kit::{
    FontWeight, px, style, tr,
    widgets::{Column, ColumnListView, EmptyState, MenuField, STRIP_HEIGHT, StripAction, StripTab, TabStrip, inline_error},
};
use serde::{Deserialize, Serialize};
use std::{ops::Range, rc::Rc};

pub(super) const SQL_LIMIT: usize = 32768;
const MAX_EDITORS: usize = 16;

#[derive(Clone, Default, Serialize, Deserialize)]
pub(super) struct Draft {
    pub title: String,
    pub text: String,
    pub dirty: bool,
}

pub(super) struct Output {
    pub source: String,
    pub plan: bool,
    pub page: Page,
    tree: Vec<PlanStep>,
}

pub(super) struct Book {
    pub editors: Vec<Draft>,
    hidden: Vec<Option<(Child<TextField>, ScrollHandle)>>,
    pub active: usize,
    pub history: Vec<String>,
    pub outputs: Vec<Output>,
    pub selected: usize,
    pub error: Option<String>,
    completion: Option<(Range<usize>, Vec<String>)>,
    origin: Option<usize>,
}

impl Default for Book {
    fn default() -> Self {
        Self { editors: vec![Draft::default()], hidden: vec![None], active: 0, history: Vec::new(), outputs: Vec::new(), selected: 0, error: None, completion: None, origin: None }
    }
}

impl Book {
    pub fn result(&self) -> Option<&Page> {
        self.outputs.get(self.selected).map(|o| &o.page)
    }

    pub(super) fn clear_messages(&mut self) {
        self.completion = None;
        self.error = None;
    }

    pub fn clear_results(&mut self) {
        self.clear_messages();
        self.outputs.clear();
        self.selected = 0;
    }

    fn remember(&mut self, sql: &str) {
        self.history.retain(|s| s != sql);
        self.history.insert(0, sql.to_owned());
        self.history.truncate(32);
    }
}

pub(super) fn editor(cx: &mut Cx<Workspace>) -> (Child<TextField>, ScrollHandle) {
    let scroll = ScrollHandle::new();
    let field = cx.new_view(|_| TextField::new().name("SQL query").hint("SELECT …").font(style::mono_font(FontWeight::NORMAL)).max_len(SQL_LIMIT).multiline(false).scrolled_by(&scroll));
    field.update(cx, |f, cx| f.set_colors(Some(Rc::new(sql::colors())), cx));
    cx.subscribe(&field, |v: &mut Workspace, e: &TextFieldEvent, cx| {
        if matches!(e, TextFieldEvent::Changed) {
            v.revision = v.revision.wrapping_add(1);
            v.book.clear_messages();
            v.sql_changed = !v.sql.read(cx).text().is_empty();
            v.book.editors[v.book.active].dirty = v.sql_changed;
            cx.invalidate();
        }
    });
    (field, scroll)
}

impl Workspace {
    pub(super) fn dirty_sql(&self) -> bool {
        self.sql_changed || self.book.editors.iter().enumerate().any(|(i, e)| i != self.book.active && e.dirty)
    }

    pub(super) fn drafts(&self, cx: &WindowCx) -> Vec<Draft> {
        let mut drafts = self.book.editors.clone();
        drafts[self.book.active].text = self.sql.read(cx).text().to_owned();
        drafts[self.book.active].dirty = self.sql_changed;
        drafts
    }

    pub(super) fn restore_sql(&mut self, drafts: Vec<Draft>, active: usize, cx: &mut Cx<Self>) {
        if drafts.is_empty() || drafts.len() > MAX_EDITORS || drafts.iter().any(|d| d.text.len() > SQL_LIMIT * 4 || d.title.len() > 1024) {
            return;
        }
        self.book = Book::default();
        self.book.active = active.min(drafts.len() - 1);
        self.book.hidden.resize_with(drafts.len(), || None);
        self.book.editors = drafts;
        let current = &self.book.editors[self.book.active];
        self.sql_changed = current.dirty;
        self.sql.update(cx, |f, cx| {
            f.clear_secret(cx);
            f.set_text(&current.text, cx);
        });
    }

    pub(super) fn add_editor(&mut self, draft: Draft, cx: &mut Cx<Self>) {
        if !self.free() || self.sql.read(cx).is_composing() {
            return;
        }
        if self.book.editors.len() >= MAX_EDITORS {
            self.error("Close a query tab before opening another.", cx);
            return;
        }
        self.book.editors.push(draft);
        self.book.hidden.push(None);
        self.choose("query", cx);
        self.select_editor(self.book.editors.len() - 1, cx);
    }

    fn select_editor(&mut self, index: usize, cx: &mut Cx<Self>) {
        if !self.free() || index >= self.book.editors.len() || self.sql.read(cx).is_composing() {
            return;
        }
        let old = self.book.active;
        if old == index {
            self.sql.focus(cx);
            return;
        }
        self.book.editors[old].text = self.sql.read(cx).text().to_owned();
        self.book.editors[old].dirty = self.sql_changed;
        let (field, scroll) = self.book.hidden[index].take().unwrap_or_else(|| {
            let (field, scroll) = editor(cx);
            field.update(cx, |f, cx| f.set_text(&self.book.editors[index].text, cx));
            (field, scroll)
        });
        self.book.hidden[old] = Some((std::mem::replace(&mut self.sql, field), std::mem::replace(&mut self.sql_scroll, scroll)));
        self.book.active = index;
        self.sql_changed = self.book.editors[index].dirty;
        self.book.clear_messages();
        self.revision = self.revision.wrapping_add(1);
        self.sql.focus(cx);
        cx.invalidate();
    }

    fn remove_editor(&mut self, index: usize, cx: &mut Cx<Self>) {
        if self.book.editors.len() == 1 {
            self.book.clear_messages();
            self.book.editors[0] = Draft::default();
            self.sql.update(cx, TextField::clear_secret);
            self.sql_changed = false;
        } else {
            if index == self.book.active {
                self.select_editor(if index == 0 { 1 } else { index - 1 }, cx);
            }
            if self.book.active > index {
                self.book.active -= 1;
            }
            self.book.editors.remove(index);
            self.book.hidden.remove(index);
        }
        self.revision = self.revision.wrapping_add(1);
        cx.invalidate();
    }

    pub(super) fn close_editor(&mut self, index: usize, cx: &mut Cx<Self>) {
        if !self.free() || index >= self.book.editors.len() || self.sql.read(cx).is_composing() {
            return;
        }
        let dirty = if index == self.book.active { self.sql_changed } else { self.book.editors[index].dirty };
        if !dirty {
            self.remove_editor(index, cx);
            return;
        }
        let answer = cx.listener(move |v, choice: &Option<usize>, cx| {
            v.asking = false;
            if *choice == Some(0) {
                v.remove_editor(index, cx);
            }
            cx.invalidate();
        });
        self.asking = open_alert(cx, "Databases", "warning", "Discard the unsaved query in this tab?", &["Discard", "Cancel"], answer).is_some();
    }

    pub(super) fn complete_sql(&mut self, cx: &mut Cx<Self>) {
        if !self.free() || self.mode != "query" || !self.has_part("SqlEditor") {
            return;
        }
        let Some(db) = &self.browser else { return };
        let editor = self.sql.read(cx);
        if editor.is_composing() {
            return;
        }
        let (range, choices) = sql::candidates(editor.text(), editor.selection().start, db, self.remote.as_ref());
        self.book.clear_messages();
        if choices.is_empty() {
            self.book.error = Some(tr!("No matching columns, tables or keywords.").into());
        } else {
            self.book.completion = Some((range, choices));
            if self.book.completion.as_ref().unwrap().1.len() == 1 {
                self.complete(0, cx);
            }
        }
        cx.invalidate();
    }

    fn complete(&mut self, index: usize, cx: &mut Cx<Self>) {
        if let Some((range, choices)) = self.book.completion.take()
            && let Some(choice) = choices.get(index)
        {
            let text = self.sql.read(cx).text();
            if text.get(range.clone()).is_none() {
                cx.invalidate();
                return;
            }
            if text.len() - range.len() + choice.len() > SQL_LIMIT {
                self.error("Use one statement of at most 32 KiB.", cx);
                return;
            }
            self.sql.update(cx, |f, cx| {
                f.set_selection(range, cx);
                f.insert(choice, cx);
            });
        }
        self.sql.focus(cx);
        cx.invalidate();
    }

    pub(super) fn run_sql(&mut self, plan: bool, cx: &mut Cx<Self>) {
        if !self.free() || self.mode != "query" || !self.has_part("SqlEditor") || self.sql.read(cx).is_composing() {
            return;
        }
        let Some(db) = self.browser.as_ref() else { return };
        let field = self.sql.read(cx);
        let range = field.selection();
        let range = if range.is_empty() { 0..field.text().len() } else { range };
        let raw = &field.text()[range.clone()];
        if raw.trim().is_empty() {
            return;
        }
        let (span, first) = match sql::statement_range(raw) {
            Ok(pair) => pair,
            Err(e) => {
                self.book.error = Some(olo_kit::words::of_text(&e.to_string()).to_string());
                cx.invalidate();
                return;
            }
        };
        let origin = range.start + span.start;
        let source = raw[span].to_owned();
        self.book.clear_messages();
        if matches!(first.to_ascii_uppercase().as_str(), "CREATE" | "ALTER" | "DROP" | "INSERT" | "UPDATE" | "DELETE") {
            if plan || !self.can_write() {
                self.error("Choose a read-only query.", cx);
                return;
            }
            let mut group = db::Group::new(&db.at, &tr!("SQL statement"), vec![]);
            group.sql.push(source.clone());
            self.book.remember(&source);
            self.stage(group, true, cx);
            return;
        }
        self.book.origin = Some(origin);
        self.fetch_query(source, plan, 0, false, cx);
    }

    pub(super) fn fetch_query(&mut self, source: String, plan: bool, offset: usize, paging: bool, cx: &mut Cx<Self>) {
        let Some(b) = self.browser.as_ref() else { return };
        if plan && self.remote.is_some() {
            return;
        }
        if paging {
            self.book.origin = None;
        }
        let file = b.at.file.clone();
        let remote = self.remote.clone();
        self.run_with_login(
            "Running query…",
            remote.as_ref().and_then(remote::Connection::saved_login),
            move |stop| {
                let page = if let Some(connection) = remote {
                    connection.query(&source, offset, stop)?
                } else if plan {
                    db::read(&file, &source, offset, true, stop)?
                } else {
                    db::query(&file, &source, offset, stop)?
                };
                let tree = if plan { plan_tree(&page) } else { vec![] };
                Ok(Done::Query(Output { source, plan, page, tree }, paging))
            },
            cx,
        );
    }

    pub(super) fn show_output(&mut self, output: Output, paging: bool, cx: &mut Cx<Self>) {
        self.revision = self.revision.wrapping_add(1);
        self.book.origin = None;
        self.book.remember(&output.source);
        if paging && self.book.selected < self.book.outputs.len() {
            self.book.outputs[self.book.selected] = output;
        } else {
            if self.book.outputs.len() == 8 {
                self.book.outputs.remove(0);
            }
            self.book.outputs.push(output);
            self.book.selected = self.book.outputs.len() - 1;
        }
        self.result_rows = ListModel::new(true);
        self.result_widths = RefCell::default();
        self.focus_view(cx);
    }

    pub(super) fn sql_error(&mut self, err: &anyhow::Error, cx: &mut Cx<Self>) {
        let Some(rusqlite::Error::SqlInputError { offset, sql, msg, .. }) = err.downcast_ref::<rusqlite::Error>() else {
            self.book.error = Some(olo_kit::words::of_text(&err.to_string()).chars().take(360).collect());
            return;
        };
        let prefix = "EXPLAIN QUERY PLAN ";
        let source = sql.strip_prefix(prefix).unwrap_or(sql);
        let text = self.sql.read(cx).text();
        // Paging can re-run a statement that is no longer in the editor.
        // A comment can also contain an exact copy of the selected SQL.
        let Some(base) = self.book.origin.take().filter(|&i| text.get(i..).is_some_and(|t| t.starts_with(source))) else {
            self.book.error = Some(msg.chars().take(360).collect());
            return;
        };
        let relative = (*offset).max(0) as usize;
        let at = text.floor_char_boundary(base + relative.saturating_sub(sql.len() - source.len()).min(source.len()));
        let line = text[..at].matches('\n').count() + 1;
        let col = text[..at].rsplit('\n').next().unwrap_or_default().chars().count() + 1;
        let end = at + text[at..].chars().next().map_or(0, char::len_utf8);
        self.book.error = Some(tr!("Line {}, column {} · {}", line, col, msg));
        self.sql.update(cx, |f, cx| f.set_selection(at..end, cx));
        self.sql.focus(cx);
    }

    pub(super) fn sql_tabs(&self, cx: &Cx<Self>) -> Element {
        let strip = div().w_full().min_w_0().h(px(STRIP_HEIGHT)).flex_shrink_0();
        let tabs = self
            .book
            .editors
            .iter()
            .enumerate()
            .map(|(i, e)| {
                let title = if e.title.is_empty() { tr!("Query {}", i + 1) } else { e.title.clone() };
                let dirty = if i == self.book.active { self.sql_changed } else { e.dirty };
                StripTab { label: format!("{}{title}", if dirty { "• " } else { "" }).into(), ..Default::default() }
            })
            .collect();
        strip.child(TabStrip::new("db-sql-tabs", tabs, self.book.active).with_overflow().on_action(cx.listener(|v, action, cx| match *action {
            StripAction::New => v.add_editor(Draft::default(), cx),
            StripAction::Select(i) => v.select_editor(i, cx),
            StripAction::Close(i) => v.close_editor(i, cx),
            StripAction::Move { from, to, .. } if from != to && to < v.book.editors.len() => {
                let tab = v.book.editors.remove(from);
                let field = v.book.hidden.remove(from);
                v.book.editors.insert(to, tab);
                v.book.hidden.insert(to, field);
                let active = v.book.active;
                v.book.active = if active == from {
                    to
                } else if active > from && active <= to {
                    active - 1
                } else if active < from && active >= to {
                    active + 1
                } else {
                    active
                };
                cx.invalidate();
            }
            _ => {}
        })))
    }

    pub(super) fn sql_editor(&self, lines: usize, cx: &Cx<Self>) -> Element {
        let line = f32::from(TextField::line_height_for(cx.scale_factor(), style::PLAIN_SIZE));
        let requested = line * lines.clamp(1, 16) as f32 + 2. * olo_kit::metrics::TIGHT;
        let height = requested.min((f32::from(self.area.height) * 0.46).max(32.));
        div().min_w_0().flex_1().min_h(px(height)).max_h(px(height)).child(multiline(cx, &self.sql, &self.sql_scroll, height))
    }

    pub(super) fn sql_actions(&self, plan: bool, width: f32, cx: &Cx<Self>) -> Element {
        let ready = self.free() && self.browser.is_some() && !self.sql.read(cx).text().trim().is_empty();
        let run = self.button("Run", "run-query", ready, cx).min_width(52.);
        let mut bar = div().flex().items_center().gap(px(olo_kit::metrics::TIGHT)).flex_shrink_0().child(run);
        if plan && width > 412. && self.remote.is_none() {
            bar = bar.child(self.button("Plan", "plan", ready, cx).min_width(56.));
        }
        bar
    }

    pub(super) fn sql_messages(&self, width: f32, cx: &Cx<Self>) -> Option<Element> {
        if self.book.completion.is_none() && self.book.error.is_none() {
            return None;
        }
        let mut body = div().w_full().flex().flex_col().gap(px(olo_kit::metrics::TIGHT)).flex_shrink_0();
        if let Some((_, choices)) = &self.book.completion {
            let mut labels = vec![tr!("Choose a completion").into()];
            labels.extend(choices.iter().cloned().map(Into::into));
            body = body.child(MenuField::new("db-complete", labels, 0).name("SQL completion").width(width.min(368.)).on_change(cx.listener(|v, &i, cx| {
                if i > 0 {
                    v.complete(i - 1, cx);
                }
            })));
        }
        if let Some(error) = &self.book.error {
            body = body.child(inline_error(error.clone()));
        }
        Some(body)
    }

    fn different_result(&self, cx: &WindowCx) -> Option<&str> {
        if !self.free() || self.history.showing || self.mode != "query" || !self.has_part("SqlEditor") {
            return None;
        }
        let query = self.book.outputs.get(self.book.selected)?.source.as_str();
        (query != self.sql.read(cx).text().trim().trim_end_matches(';').trim_end()).then_some(query)
    }

    pub(super) fn open_result_query(&mut self, cx: &mut Cx<Self>) {
        let Some(source) = self.different_result(cx) else { return };
        let existing = self.book.editors.iter().enumerate().position(|(i, draft)| i != self.book.active && draft.text.trim().trim_end_matches(';').trim_end() == source);
        if let Some(i) = existing {
            self.select_editor(i, cx);
        } else {
            self.add_editor(Draft { text: source.to_owned(), dirty: true, ..Draft::default() }, cx);
        }
    }

    pub(super) fn result_tabs(&self, width: f32, cx: &Cx<Self>) -> Option<Element> {
        if self.book.outputs.is_empty() {
            return None;
        }
        let tabs = self.book.outputs.iter().enumerate().map(|(i, o)| StripTab { label: if o.plan { tr!("Plan {}", i + 1) } else { tr!("Result {}", i + 1) }.into(), ..Default::default() }).collect();
        let strip = TabStrip::new("db-output", tabs, self.book.selected).with_overflow().no_new_tab().on_action(cx.listener(|v, action, cx| {
            match *action {
                StripAction::Select(i) => v.book.selected = i,
                StripAction::Close(i) => {
                    v.book.outputs.remove(i);
                    v.book.selected = v.book.selected.saturating_sub(usize::from(i <= v.book.selected)).min(v.book.outputs.len().saturating_sub(1));
                }
                _ => return,
            }
            v.result_rows = ListModel::new(true);
            v.result_widths = RefCell::default();
            cx.invalidate();
        }));
        let mut bar = row().child(div().min_w_0().flex_1().h(px(STRIP_HEIGHT)).child(strip));
        if self.different_result(cx).is_some() {
            let open = self.button("Open Result Query", "result-query", true, cx);
            if width >= 170. + open.natural_width() {
                bar = bar.child(open);
            }
        }
        Some(bar)
    }

    pub(super) fn query_grid(&self, width: f32, height: f32, compact: bool, cx: &Cx<Self>) -> Element {
        if let Some(output) = self.book.outputs.get(self.book.selected) {
            if !output.plan {
                return self.data_grid(&output.page, width, compact, cx);
            }
            let first = (width * 0.28).clamp(136., 216.);
            let columns = vec![Column::new("Query plan", first).no_sort(), Column::new("Details", (width - first - 26.).max(348.)).no_sort()];
            let list = ColumnListView::new(cx, "db-plan", &self.result_rows, columns, output.tree.len(), |v, cell, g| {
                let Some(step) = v.book.outputs.get(v.book.selected).and_then(|o| o.tree.get(cell.row)) else { return };
                if cell.column == 0 {
                    cell.text_with(g, step.title.clone(), style::ui_font(if step.parent { FontWeight::BOLD } else { FontWeight::NORMAL }), cell.text_color);
                } else {
                    cell.text_read_as(g, step.description.clone(), step.original.clone(), style::ui_font(FontWeight::NORMAL), cell.text_color);
                }
            })
            .on_select(cx.listener(|_, _, cx| cx.invalidate()));
            well().child(list)
        } else if height >= 365. && self.book.error.is_none() {
            well().child(EmptyState::new("Query results").icon("query").detail("Run a SELECT to see its rows. SQLite writes go to review."))
        } else {
            well()
        }
    }

    pub(super) fn query_panel(&self, width: f32, height: f32, cx: &Cx<Self>) -> Element {
        let mut body = pane();
        if height >= 245. || height >= 176. && self.book.editors.len() > 1 {
            body = body.child(self.sql_tabs(cx));
        }
        body = body.child(row().child(self.sql_editor(if height >= 365. { 6 } else { 1 }, cx)).child(self.sql_actions(width > 510., width, cx)));
        if let Some(message) = self.sql_messages(width, cx) {
            body = body.child(message);
        }
        if (height >= 365. || height >= 228. && self.book.outputs.len() > 1)
            && let Some(tabs) = self.result_tabs(width, cx)
        {
            body = body.child(tabs);
        }
        body = body.child(self.query_grid(width, height, true, cx));
        if let Some(page) = self.book.result() {
            body = body.child(row().child(self.page_navigation(page, cx)));
        }
        body
    }

    pub(super) fn sql_menu(&self, cx: &WindowCx) -> Menu {
        let available = self.free() && !self.history.showing;
        let query = available && self.mode == "query" && self.has_part("SqlEditor");
        let ready = query && self.browser.is_some() && !self.sql.read(cx).text().trim().is_empty();
        let mut past = Menu::new("Query History");
        for (i, sql) in self.book.history.iter().enumerate() {
            past = past.item(style::one_line(sql).chars().take(62).collect::<String>(), format!("sql-history-{i}")).enabled(available);
        }
        Menu::new("SQL")
            .item("New Query Tab", "new-query")
            .enabled(available)
            .item("Close Query Tab", "close-query")
            .enabled(query)
            .item("Open Query…", "open-query")
            .enabled(available)
            .item("Save Query As…", "save-query")
            .enabled(query)
            .item("Open Result Query", "result-query")
            .enabled(self.different_result(cx).is_some())
            .submenu(past)
            .separator()
            .item("Run Query", "run-query")
            .key("enter")
            .enabled(ready)
            .item("Complete Word", "complete")
            .key("space")
            .enabled(query && self.browser.is_some())
            .item("Format SQL", "format")
            .enabled(query)
            .item("Show Query Plan", "plan")
            .shift_key("enter")
            .enabled(ready && self.remote.is_none())
    }
}

struct PlanStep {
    title: String,
    description: String,
    original: String,
    parent: bool,
}

fn plan_tree(page: &Page) -> Vec<PlanStep> {
    use std::collections::HashMap;
    let mut children = HashMap::<&str, Vec<&str>>::new();
    let nodes = page.rows.iter().filter(|row| row.cells.len() >= 4).map(|r| (r.cells[0].text.as_str(), r.cells[1].text.as_str(), r.cells[3].display())).collect::<Vec<_>>();
    for (id, parent, _) in &nodes {
        children.entry(*parent).or_default().push(*id);
    }
    let mut guides = HashMap::<&str, String>::new();
    nodes
        .into_iter()
        .map(|(id, parent, original)| {
            let prefix = if let Some(ancestor) = guides.get(parent).cloned() {
                let last = children[parent].last().copied() == Some(id);
                guides.insert(id, format!("{ancestor}{}", if last { "    " } else { "│   " }));
                format!("{ancestor}{} ", if last { "└─" } else { "├─" })
            } else {
                guides.insert(id, String::new());
                String::new()
            };
            let (label, rest) = if let Some(rest) = original.strip_prefix("SEARCH ") {
                (tr!("Index lookup"), rest)
            } else if let Some(rest) = original.strip_prefix("SCAN ") {
                (tr!("Scan"), rest)
            } else if let Some(rest) = original.strip_prefix("USE TEMP B-TREE FOR ") {
                (tr!("Temporary index"), rest)
            } else if original.contains("SUBQUERY") {
                (tr!("Subquery"), original.as_str())
            } else if original.contains("FILTER") {
                (tr!("Filter"), original.as_str())
            } else {
                (tr!("Operation"), original.as_str())
            };
            let description = rest.replace(" USING COVERING INDEX ", " · ").replace(" USING INDEX ", " · ");
            PlanStep { title: format!("{prefix}{label}"), description, original, parent: children.contains_key(id) }
        })
        .collect()
}
