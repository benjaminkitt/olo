//! A schema editor that shows the SQL before commit, and a relationship
//! inspector that follows all parts of a composite key together.

mod map;

use super::{
    controls::{action_footer, pane, row, well},
    *,
};
use anyhow::{Context, ensure};
use db::ident;
use olo_kit::{
    FontWeight, canvas, point, px, style, theme, tr,
    widgets::{CheckBox, Column, ColumnListView, MenuField, StringView, TextControl, button_row, heading},
    words,
};

pub(super) struct Diagram {
    links: Vec<db::Relation>,
    selection: ListModel,
    record: Option<Record>,
    graph: Arc<map::Graph>,
    keys: db::TableKeys,
    scroll: ScrollHandle,
}

impl Diagram {
    fn select(&mut self, cx: &mut Cx<Workspace>) {
        let selected = self.selection.selected_row().unwrap_or(0);
        if self.graph.local {
            self.graph = Arc::new(map::Graph::build(&self.links, &self.keys, selected));
            self.scroll.set_offset(cx, point(px(0.), px(0.)));
        }
        cx.invalidate();
    }
}

#[derive(Clone, Default, serde::Deserialize, serde::Serialize)]
pub(super) struct Draft {
    operation: usize,
    column: usize,
    kind: usize,
    target: usize,
    required: bool,
    unique: bool,
    name: String,
    default: String,
    // Only for the disconnected recovery copy. Review always builds
    // its SQL again from the current form and the live schema.
    preview: Vec<String>,
}

impl Draft {
    pub(super) fn dirty(&self) -> bool {
        !self.name.is_empty() || !self.default.is_empty()
    }

    pub(super) fn recovered(self, table: &str) -> db::Group {
        let sql = if self.preview.is_empty() { vec![format!("-- {} = {}\n-- {} = {}", words::tr("New name"), self.name, words::tr("Default value"), self.default)] } else { self.preview };
        db::Group { label: tr!("Unfinished edit").into(), table: table.to_owned(), version: -1, columns: vec![], changes: vec![], sql }
    }

    pub(super) fn valid(&self) -> bool {
        self.operation < OPS.len()
            && self.kind < TYPES.len()
            && self.name.chars().count() <= 128
            && self.default.chars().count() <= 256
            && !self.name.chars().chain(self.default.chars()).any(char::is_control)
    }
}

pub(super) struct Designer {
    operation: usize,
    column: usize,
    kind: usize,
    target: usize,
    required: bool,
    unique: bool,
    pub name: Child<TextField>,
    pub default: Child<TextField>,
    targets: Vec<String>,
    indexes: Vec<String>,
}

const OPS: &[&str] = &["Add Column", "Rename Column", "Drop Column", "Create Index", "Drop Index", "Add Foreign Key"];
const TYPES: &[&str] = &["TEXT", "INTEGER", "REAL", "BLOB", "NUMERIC"];

impl Designer {
    fn statements(&self, b: &Browser, cx: &WindowCx) -> Result<Vec<String>> {
        let info = b.schema.as_ref().context("Choose a table.")?;
        let table = ident(&b.at.name);
        let column = if self.operation == 4 {
            // A table can have more indexes than columns.
            String::new()
        } else {
            ident(&info.columns.get(self.column).context("Choose a column.")?.name)
        };
        let name = self.name.read(cx).text().trim();
        if !matches!(self.operation, 2 | 4) {
            ensure!(!name.is_empty() && !name.chars().any(char::is_control), "Enter a name.");
        }
        let quoted = ident(name);
        let unique = if self.unique { "UNIQUE " } else { "" };
        let mut sql = Vec::new();
        match self.operation {
            0 | 5 => {
                let mut clause = format!("ALTER TABLE {table} ADD COLUMN {quoted} {}", TYPES[self.kind]);
                if self.required {
                    clause.push_str(" NOT NULL");
                }
                let default = self.default.read(cx).text();
                if self.operation == 5 {
                    let parent = self.targets.get(self.target).context("Choose a parent table.")?;
                    clause.push_str(&format!(" REFERENCES {}", ident(parent)));
                } else if !default.is_empty() {
                    clause.push_str(&format!(" DEFAULT '{}'", default.replace('\'', "''")));
                }
                sql.push(clause);
                if self.unique {
                    let index = ident(&format!("{}_{}_unique", b.at.name, name));
                    sql.push(format!("CREATE UNIQUE INDEX {index} ON {table} ({quoted})"));
                }
            }
            1 => sql.push(format!("ALTER TABLE {table} RENAME COLUMN {column} TO {quoted}")),
            2 => sql.push(format!("ALTER TABLE {table} DROP COLUMN {column}")),
            3 => sql.push(format!("CREATE {unique}INDEX {quoted} ON {table} ({column})")),
            _ => sql.push(format!("DROP INDEX {}", ident(self.indexes.get(self.column).context("Choose an index.")?))),
        }
        Ok(sql)
    }
}

impl Workspace {
    pub(super) fn design_dirty(&self, cx: &WindowCx) -> bool {
        self.resume.as_ref().and_then(|r| r.design.as_ref()).is_some_and(Draft::dirty)
            || self.tools.designer.as_ref().is_some_and(|d| !d.name.read(cx).text().is_empty() || !d.default.read(cx).text().is_empty())
    }

    pub(super) fn design_snapshot(&self, cx: &WindowCx) -> Option<Draft> {
        if let Some(pending) = &self.resume {
            return pending.design.clone();
        }
        let d = self.tools.designer.as_ref()?;
        Some(Draft {
            operation: d.operation,
            column: d.column,
            kind: d.kind,
            target: d.target,
            required: d.required,
            unique: d.unique,
            name: d.name.read(cx).text().to_owned(),
            default: d.default.read(cx).text().to_owned(),
            preview: d.statements(self.browser.as_ref()?, cx).unwrap_or_default(),
        })
    }

    pub(super) fn design(&mut self, cx: &mut Cx<Self>) {
        self.open_design(Draft { column: self.schema.selected_row().unwrap_or(0), ..Draft::default() }, cx);
    }

    pub(super) fn open_design(&mut self, draft: Draft, cx: &mut Cx<Self>) {
        let Some(b) = self.browser.as_ref() else { return };
        if !b.tables.iter().any(|t| !t.view && t.name == b.at.name) {
            self.error("Choose a table.", cx);
            return;
        }
        let Some(info) = b.schema.as_ref() else { return };
        let targets: Vec<_> = b.tables.iter().filter(|t| !t.view).map(|t| t.name.clone()).collect();
        let indexes: Vec<_> = info.definitions.iter().filter(|(kind, ..)| kind == "index").map(|(_, n, _)| n.clone()).collect();
        let name = cx.new_view(|_| TextField::new().name("New name").no_controls().hint("New name").max_len(128));
        let default = cx.new_view(|_| TextField::new().name("Default value").no_controls().hint("Default value").max_len(256));
        name.update(cx, |f, cx| f.set_text(draft.name, cx));
        default.update(cx, |f, cx| f.set_text(draft.default, cx));
        for field in [&name, &default] {
            cx.subscribe(field, |v: &mut Workspace, event: &TextFieldEvent, cx| {
                if matches!(event, TextFieldEvent::Changed) {
                    v.revision = v.revision.wrapping_add(1);
                    cx.invalidate();
                }
            });
        }
        let slots = if draft.operation == 4 { indexes.len() } else { info.columns.len() };
        let column = draft.column.min(slots.saturating_sub(1));
        let target = draft.target.min(targets.len().saturating_sub(1));
        self.tools.designer = Some(Designer { operation: draft.operation, column, kind: draft.kind, target, required: draft.required, unique: draft.unique, name, default, targets, indexes });
        if !matches!(draft.operation, 2 | 4) {
            self.tools.designer.as_ref().unwrap().name.focus(cx);
        } else {
            self.focus.focus(cx);
        }
        self.revision = self.revision.wrapping_add(1);
        cx.invalidate();
    }

    pub(super) fn stage_design(&mut self, cx: &mut Cx<Self>) {
        let Some(design) = &self.tools.designer else { return };
        let Some(db) = self.browser.as_ref().filter(|_| self.remote.is_none()) else { return };
        let sql = match design.statements(db, cx) {
            Ok(sql) => sql,
            Err(e) => {
                self.error(e.to_string(), cx);
                return;
            }
        };
        let mut group = db::Group::new(&db.at, &words::tr(OPS[design.operation]), vec![]);
        group.sql = sql;
        if self.stage(group, true, cx) {
            self.tools.designer = None;
        }
    }

    pub(super) fn designer_panel(&self, design: &Designer, width: f32, height: f32, cx: &Cx<Self>) -> Element {
        let Some(b) = &self.browser else { return pane() };
        let Some(info) = &b.schema else { return pane() };
        let mut body = pane().w_full();
        let op = design.operation;
        let mut top = row().child(MenuField::new("db-ddl-operation", OPS.iter().map(|s| words::tr(s).into()).collect(), op).name("Operation").on_change(cx.listener(|v, &i, cx| {
            if let Some(d) = &mut v.tools.designer {
                d.operation = i;
                d.column = 0;
                d.required = false;
                d.unique = false;
                if i == 5 {
                    d.kind = 1;
                }
            }
            if matches!(i, 2 | 4) {
                v.focus.focus(cx);
            }
            v.revision = v.revision.wrapping_add(1);
            cx.invalidate();
        })));
        if matches!(op, 0 | 5) {
            top = top.child(MenuField::new("db-ddl-type", TYPES.iter().map(|s| (*s).into()).collect(), design.kind).name("Column type").width((width * 0.39).min(140.)).on_change(cx.listener(
                |v, &i, cx| {
                    if let Some(d) = &mut v.tools.designer {
                        d.kind = i;
                    }
                    v.revision = v.revision.wrapping_add(1);
                    cx.invalidate();
                },
            )));
        } else {
            let names: Vec<_> = if op == 4 { design.indexes.iter().map(|s| s.clone().into()).collect() } else { info.columns.iter().map(|c| c.name.clone().into()).collect() };
            if !names.is_empty() {
                top = top.child(MenuField::new("db-ddl-column", names, design.column).name(if op == 4 { "Index" } else { "Column" }).width((width * 0.43).min(240.)).on_change(cx.listener(
                    |v, &i, cx| {
                        if let Some(d) = &mut v.tools.designer {
                            d.column = i;
                        }
                        v.revision = v.revision.wrapping_add(1);
                        cx.invalidate();
                    },
                )));
            } else {
                top = top.child(StringView::new("No indexes").dim(true));
            }
        }
        if height > 226. {
            body = body.child(heading(tr!("Edit “{}”", b.at.name)).height(olo_kit::metrics::CONTROL_HEIGHT).cut(true));
        }
        body = body.child(top);
        if !matches!(op, 2 | 4) {
            let mut fields = row().child(div().min_w_0().flex_1().child(TextControl::new(cx, &design.name)));
            if op == 0 {
                fields = fields.child(div().min_w_0().flex_1().child(TextControl::new(cx, &design.default)));
            }
            if op == 5 {
                fields = fields.child(
                    MenuField::new("db-ddl-parent", design.targets.iter().map(|s| s.clone().into()).collect(), design.target).name("Parent table").width((width * 0.46).min(244.)).on_change(
                        cx.listener(|v, &i, cx| {
                            if let Some(d) = &mut v.tools.designer {
                                d.target = i;
                            }
                            v.revision = v.revision.wrapping_add(1);
                            cx.invalidate();
                        }),
                    ),
                );
            }
            body = body.child(fields);
        }
        if matches!(op, 0 | 3 | 5) {
            let unique = CheckBox::new("Unique", design.unique).on_toggle(cx.listener(|v, &on, cx| {
                if let Some(d) = &mut v.tools.designer {
                    d.unique = on;
                }
                v.revision = v.revision.wrapping_add(1);
                cx.invalidate();
            }));
            let mut constraints = row().child(div().min_w_0().flex_1().child(unique));
            if op == 0 {
                let required = CheckBox::new("Required", design.required).on_toggle(cx.listener(|v, &on, cx| {
                    if let Some(d) = &mut v.tools.designer {
                        d.required = on;
                    }
                    v.revision = v.revision.wrapping_add(1);
                    cx.invalidate();
                }));
                constraints = constraints.child(div().min_w_0().flex_1().child(required));
            }
            body = body.child(constraints);
        }
        if op == 2 {
            body = body.child(StringView::new("Dropping a column deletes all its values.").lines(2));
        }
        if op == 5 && height > 226. {
            body = body.child(StringView::new("The new column references the parent table’s primary key.").dim(true).lines(2));
        }
        if height > 292. {
            body = body.child(self.schema_panel(b, width, height - 178., cx));
        }
        let cancel = self.button("Cancel", "back-tools", true, cx);
        let review = self.button("Review SQL…", "stage-design", op != 4 || !design.indexes.is_empty(), cx).default(true);
        body.child(action_footer(button_row().child(cancel).child(review)))
    }

    pub(super) fn relations(&mut self, follow: bool, cx: &mut Cx<Self>) {
        let Some(browser) = &self.browser else { return };
        let at = browser.at.clone();
        self.run("Reading relationships…", move |stop| Ok(Done::Links(db::relationships(&at, stop)?, follow)), cx);
    }

    pub(super) fn show_links(&mut self, relations: db::Relationships, follow: bool, cx: &mut Cx<Self>) {
        let Some(b) = &self.browser else { return };
        let db::Relationships { mut links, keys } = relations;
        let record = self.rows.selected_row().and_then(|i| self.row_at(i)).cloned().filter(|_| self.mode == "browse");
        if follow {
            links.retain(|r| r.child == b.at.name || r.parent == b.at.name);
        }
        if links.is_empty() {
            self.report("Relationships", tr!("SQLite found no foreign keys.").into(), cx);
            return;
        }
        let selection = ListModel::new(false);
        selection.select_row(links.iter().position(|r| r.child == b.at.name || r.parent == b.at.name).unwrap_or(0));
        let single = links.len() == 1;
        let graph = Arc::new(map::Graph::build(&links, &keys, selection.selected_row().unwrap_or(0)));
        self.tools.diagram = Some(Diagram { links, keys, selection, record, graph, scroll: ScrollHandle::new() });
        self.tools.diagram.as_ref().unwrap().selection.focus(cx);
        if single && follow {
            self.follow_key(cx);
        }
        cx.invalidate();
    }

    pub(super) fn follow_key(&mut self, cx: &mut Cx<Self>) {
        let Some(diagram) = &self.tools.diagram else { return };
        let Some(link) = diagram.selection.selected_row().and_then(|i| diagram.links.get(i)) else { return };
        let Some(b) = &self.browser else { return };
        let (Some(record), Some(info)) = (&diagram.record, &b.schema) else { return };
        let (name, filter) = match link.target(&b.at.name, &info.columns, record) {
            Ok(pair) => pair,
            Err(error) => {
                self.error(error.to_string(), cx);
                return;
            }
        };
        let at = Location { name, offset: 0, ..b.at.clone() };
        self.hide_tools(cx);
        self.grid.reset(cx);
        self.grid.filter = filter;
        self.grid.finding = true;
        self.grid.search.update(cx, |f, cx| f.set_hint("Related rows", cx));
        self.choose("browse", cx);
        self.load(at, cx);
    }

    pub(super) fn relationship_list(&self, diagram: &Diagram, width: f32, cx: &Cx<Self>) -> Element {
        let columns = vec![Column::new("From table", (width * 0.30).max(94.)).no_sort(), Column::new("To table", (width * 0.30).max(94.)).no_sort(), Column::new("Foreign key", 164.).no_sort()];
        let list = ColumnListView::new(cx, "db-relationships", &diagram.selection, columns, diagram.links.len(), |v, c, g| {
            let Some(link) = v.tools.diagram.as_ref().and_then(|d| d.links.get(c.row)) else { return };
            let label = match c.column {
                0 => link.child.clone(),
                1 => link.parent.clone(),
                _ => link.columns.iter().map(|(a, b)| format!("{a} → {b}")).collect::<Vec<_>>().join(", "),
            };
            c.text(g, style::one_line(&label).into_owned());
        })
        .on_select(cx.listener(|v, _, cx| {
            if let Some(d) = &mut v.tools.diagram {
                d.select(cx);
            }
        }))
        .on_open(cx.listener(|v, _, cx| v.follow_key(cx)));
        well().child(list)
    }

    pub(super) fn relationship_map(&self, diagram: &Diagram, width: f32, height: f32, cx: &Cx<Self>) -> Option<Element> {
        if width >= 680. && height >= 330. {
            return Some(map::panel(diagram, width, (height * 0.57).floor(), cx));
        }
        if let Some(link) = diagram.selection.selected_row().and_then(|i| diagram.links.get(i)) {
            if height >= 206. {
                let edge = link.clone();
                let lines = edge.columns.len().min(if height > 360. { 5 } else { 2 });
                return Some(
                    canvas(move |g, bounds| {
                        let p = theme::palette();
                        let gutter = px(60.);
                        let width = (bounds.size.width - gutter) * 0.5;
                        for right in [false, true] {
                            let x = if right { bounds.right() - width } else { bounds.left() };
                            let top = bounds.top();
                            let card = Bounds::from_corners(point(x, top), point(x + width, bounds.bottom()));
                            style::fill_rect(g, card, style::c(p.document_background));
                            style::fill_rect(g, Bounds::from_corners(point(x, top), point(x + width, top + px(26.))), style::c(p.panel_background));
                            style::frame_rect(g, card, style::c(p.control_border));
                            style::label_fit(
                                g,
                                x + px(8.),
                                top + px(13.),
                                style::Align::Left,
                                if right { edge.parent.clone() } else { edge.child.clone() },
                                style::PLAIN_SIZE,
                                style::ui_font(FontWeight::BOLD),
                                style::c(p.panel_text),
                                width - px(16.),
                            );
                            for (i, (a, b)) in edge.columns.iter().take(lines).enumerate() {
                                let y = top + px(38. + i as f32 * 22.);
                                style::label_fit(
                                    g,
                                    x + px(8.),
                                    y,
                                    style::Align::Left,
                                    if right { b.clone() } else { a.clone() },
                                    style::PLAIN_SIZE,
                                    style::ui_font(FontWeight::NORMAL),
                                    style::c(p.document_text),
                                    width - px(16.),
                                );
                                if !right {
                                    let start = x + width;
                                    style::fill_rect(g, Bounds::from_corners(point(start, y), point(start + gutter - px(12.), y + style::hairline(g))), style::c(p.keyboard_navigation));
                                    style::label(g, start + gutter - px(9.), y, style::Align::Center, "▶", style::PLAIN_SIZE, style::ui_font(FontWeight::NORMAL), style::c(p.keyboard_navigation));
                                }
                            }
                        }
                    })
                    .h(px(30. + lines as f32 * 22.))
                    .w_full()
                    .flex_shrink_0(),
                );
            }
        }
        None
    }

    pub(super) fn relationship_actions(&self, diagram: &Diagram, cx: &Cx<Self>) -> Element {
        let mut follow = false;
        if let Some(link) = diagram.selection.selected_row().and_then(|i| diagram.links.get(i)) {
            follow = diagram.record.is_some() && self.browser.as_ref().is_some_and(|b| b.at.name == link.child || b.at.name == link.parent);
        }
        button_row().child(self.button("Done", "back-tools", true, cx)).child(self.button("Follow Key", "follow-key", follow, cx))
    }

    pub(super) fn diagram_panel(&self, diagram: &Diagram, width: f32, height: f32, cx: &Cx<Self>) -> Element {
        let mut body = pane().w_full();
        if let Some(map) = self.relationship_map(diagram, width, height, cx) {
            body = body.child(map);
        }
        body.child(self.relationship_list(diagram, width, cx)).child(self.relationship_actions(diagram, cx))
    }
}
