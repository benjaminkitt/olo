//! OTalk owns the arrangement and visibility of the tools. A part borrows
//! this tab’s native model for one layout and never sends its contents back.

use super::{
    controls::{pane, row, well},
    *,
};
use olo_kit::{
    metrics as m,
    parts::Part,
    px,
    widgets::{EmptyState, StringView, inline_error, side_divider_within},
};

fn saved_control(tree: Option<&Part>) -> Option<(&str, &str)> {
    let start = tree?.find("DatabaseStart")?;
    let choice = start.children.iter().find(|part| part.kind == "SavedLogin" && !part.flag("hidden") && !part.flag("away"))?;
    (start.flag("server") && !start.flag("disabled") && !choice.flag("disabled")).then_some((&start.key, &choice.key))
}

impl Workspace {
    pub(crate) fn saved_control(&self) -> Option<(&str, &str)> {
        saved_control(self.composition.as_deref())
    }

    pub fn set_composition(&mut self, tree: Option<Arc<Part>>, cx: &mut Cx<Self>) {
        if self.composition == tree {
            return;
        }
        // View > Query can run before OTalk adds the editor. Give it
        // the keyboard only if focus is still on the workspace itself.
        let waiting = self.mode == "query" && self.focus.is_focused(cx) && !self.has_part("SqlEditor");
        if self.saved_control() != saved_control(tree.as_deref()) {
            self.logins.clear();
        }
        self.composition = tree;
        if waiting && self.has_part("SqlEditor") && self.free() && !self.history.showing && (self.browser.is_some() || self.dirty_sql() || self.book.editors.len() > 1) {
            self.sql.focus(cx);
        }
        // A layout switch can hide the current text field without a
        // mode change. Keep subsequent keystrokes out of hidden fields.
        if self.sql.is_focused(cx) && !self.has_part("SqlEditor")
            || self.grid.search.is_focused(cx) && !self.has_part("TableFilter")
            || self.definitions.is_focused(cx) && !self.has_part("SchemaDefinition")
        {
            self.focus.focus(cx);
        }
        if self.grid.inline.is_some() && !self.has_part("DataGrid") {
            self.grid.inline = None;
            self.show_field(self.field, cx);
        }
        cx.invalidate();
    }

    pub(super) fn has_part(&self, kind: &str) -> bool {
        self.composition.as_ref().is_none_or(|tree| tree.find(kind).is_some())
    }

    pub(super) fn composition_panel(&self, width: f32, height: f32, cx: &Cx<Self>) -> Option<Element> {
        let tree = self.composition.as_deref()?;
        if self.history.showing {
            return tree.find("TransactionReview").and_then(|group| self.stack(group, width, height, cx));
        }
        if self.tools.diagram.is_some() {
            return tree.find("RelationshipInspector").and_then(|group| self.stack(group, width, height, cx));
        }
        if self.browser.is_none() && !(self.mode == "query" && (self.dirty_sql() || self.book.editors.len() > 1)) {
            return Some(match tree.find("DatabaseStart") {
                Some(start) => self.welcome(width, height, option(start, "server"), cx),
                None => self.branch(tree, width, height, cx).unwrap_or_else(pane),
            });
        }
        self.branch(tree, width, height, cx)
    }

    fn stack(&self, group: &Part, width: f32, height: f32, cx: &Cx<Self>) -> Option<Element> {
        let mut content = pane().w_full();
        let mut shown = false;
        for child in &group.children {
            if let Some(part) = self.branch(child, width, height, cx) {
                content = content.child(part);
                shown = true;
            }
        }
        shown.then_some(content)
    }

    fn branch(&self, node: &Part, width: f32, height: f32, cx: &Cx<Self>) -> Option<Element> {
        node.render(&mut |part| self.leaf(part, width, height, cx))
    }

    fn leaf(&self, part: &Part, width: f32, height: f32, cx: &Cx<Self>) -> Option<Element> {
        if self.history.showing {
            return match part.kind.as_str() {
                "OperationList" => Some(self.operation_list(width, height, cx)),
                "ChangePreview" => Some(self.change_preview(width, cx)),
                "TransactionActions" => Some(self.transaction_actions(width, cx)),
                _ => None,
            };
        }
        if let Some(diagram) = &self.tools.diagram {
            return match part.kind.as_str() {
                "RelationshipMap" => self.relationship_map(diagram, width, height, cx),
                "RelationshipList" => Some(self.relationship_list(diagram, width, cx)),
                "RelationshipActions" => Some(self.relationship_actions(diagram, cx)),
                _ => None,
            };
        }
        let browser = self.browser.as_ref();
        match part.kind.as_str() {
            "ConnectionPicker" if !self.focus_mode && browser.is_some() => {
                let span = part.number("span").unwrap_or(215.).clamp(96., 480.).min(width.max(96.));
                Some(div().flex_shrink_0().child(self.connection_menu(span, cx)))
            }
            "ToolStrip" if !self.focus_mode => {
                let dispatch = cx.listener(|v, command: &str, cx| {
                    v.command(command, cx);
                });
                let row = self.composition.as_deref().and_then(|tree| containing_row(tree, part));
                let occupied = row.and_then(|row| row.find("ConnectionPicker")).filter(|_| browser.is_some()).map_or(0., |c| c.number("span").unwrap_or(215.).clamp(96., 480.) + m::TIGHT);
                let strip = part.toolbar("Database tools", (width - occupied).max(0.), &self.menus(cx), dispatch);
                Some(if row.is_some() { div().flex_1().min_w_0().child(strip) } else { strip })
            }
            "TransactionBar" => self.transaction_bar(width, cx),
            "DatabaseSplit" => self.split_content(part, width, height, cx),
            "TableNavigator" if !self.focus_mode => self.table_picker(browser?, width, height, cx),
            "TableFilter" if self.mode == "browse" && self.grid.finding => Some(self.search_bar(width, cx)),
            "DataGrid" => Some(self.surface(part, width, height, cx)),
            "RowActions" if browser?.page.is_some() => self.row_actions(width, cx),
            "PageNavigation" => {
                let page = self.visible_page()?;
                if self.mode == "query" && !page.more && page.offset == 0 && self.book.outputs.get(self.book.selected).is_some_and(|o| o.plan) {
                    return None;
                }
                // The pager can share a row with actions or sit directly
                // above or below a grid in a personal app.
                Some(self.page_navigation(page, cx).min_h(px(m::CONTROL_HEIGHT)).max_h(px(m::CONTROL_HEIGHT)))
            }
            "SchemaDefinition" if self.mode == "schema" && browser?.schema.is_some() => Some(self.schema_definition(height)),
            "SqlTabs" if self.mode == "query" => Some(self.sql_tabs(cx)),
            "SqlEditor" if self.mode == "query" => {
                let lines = part.number("lines").unwrap_or(5.).clamp(1., 16.) as usize;
                Some(self.sql_editor(lines, cx))
            }
            "SqlActions" if self.mode == "query" && self.has_part("SqlEditor") => Some(self.sql_actions(option(part, "plan"), width, cx)),
            "SqlMessages" if self.mode == "query" => self.sql_messages(width, cx),
            "ResultTabs" if self.mode == "query" => self.result_tabs(width, cx),
            _ => None,
        }
    }

    fn surface(&self, part: &Part, width: f32, height: f32, cx: &Cx<Self>) -> Element {
        let compact = part.flag("compact");
        let source = part.string("source");
        if self.mode == "query" && source == "results" {
            return self.query_grid(width, height, compact, cx);
        }
        let Some(db) = &self.browser else { return well() };
        if db.tables.is_empty() {
            let mut empty = EmptyState::new(if self.can_write() { "No tables yet" } else { "No tables found" }).icon("database").compact(height < 260.);
            if self.can_write() {
                empty = empty.detail("Create a table to start adding rows.").action("New Table…", cx.listener(|v, _, cx| v.new_table(cx)));
            }
            return well().child(empty);
        }
        match (source, self.mode) {
            ("records", "browse") if db.page.is_some() => self.data_grid(db.page.as_ref().unwrap(), width, compact, cx),
            ("columns", "schema") if db.schema.is_some() => self.schema_columns(db, width, compact, cx),
            _ => well().child(inline_error(db.issue.clone().unwrap_or_else(|| "Refresh the database to see the latest rows.".into()))),
        }
    }

    fn table_picker(&self, db: &Browser, width: f32, height: f32, cx: &Cx<Self>) -> Option<Element> {
        if db.tables.is_empty() || height < 195. && (self.grid.finding || self.history.active) {
            return None;
        }
        let mut bar = row().child(self.object_menu(db, (width * 0.55).clamp(104., 288.), cx));
        if height < 240. {
            let name = db.at.file.path.file_name().unwrap_or_default().to_string_lossy().into_owned();
            bar = bar.child(div().flex_1().min_w_0().child(StringView::new(name).dim(true).name(true)));
        }
        Some(bar)
    }

    fn split_content(&self, part: &Part, width: f32, height: f32, cx: &Cx<Self>) -> Option<Element> {
        let db = self.browser.as_ref();
        let wide = option(part, "show_tables")
            && !self.focus_mode
            && !self.sidebar.collapsed()
            && width >= 640.
            && height >= 172.
            && part.children.iter().any(|p| p.kind == "TableNavigator")
            && db.is_some_and(|b| !b.tables.is_empty());
        let side = if wide { self.sidebar.shown(width, 412.) } else { 0. };
        let body_width = if wide { width - side - m::SECTION } else { width };
        let mut panel = pane().w_full();
        let mut visible = false;
        for child in &part.children {
            if wide && child.kind == "TableNavigator" {
                continue;
            }
            if let Some(item) = self.branch(child, body_width, height, cx) {
                panel = panel.child(item);
                visible = true;
            }
        }
        if !visible {
            return None;
        }
        if !wide {
            return Some(panel);
        }
        let list = div().w(px(side)).min_h_0().flex_shrink_0().child(self.object_list(db?, cx));
        let bar = div().relative().min_h_0().min_w_0().flex_1().flex().flex_row().gap(px(m::SECTION));
        Some(bar.child(list).child(panel).child(side_divider_within(&self.sidebar, side + m::SECTION / 2., "Tables and views", cx.listener(|_, _, cx| cx.invalidate()))))
    }
}

fn option(part: &Part, key: &str) -> bool {
    !part.props.contains_key(key) || part.flag(key)
}

fn containing_row<'a>(root: &'a Part, child: &Part) -> Option<&'a Part> {
    if root.kind == "Row" && root.children.iter().any(|p| std::ptr::eq(p, child)) {
        return Some(root);
    }
    root.children.iter().find_map(|part| containing_row(part, child))
}
