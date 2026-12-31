//! Table navigation, schema and the two native editing forms.

use std::sync::atomic::Ordering;

use olo_kit::{
    Child, Cx, Element, FontWeight, InteractiveElement as _, MouseButton, ParentElement as _, ScrollHandle, Styled as _, View as _, canvas, div, icons, metrics as m, px, style, theme, tr,
    widgets::{
        ArrowButton, Button, Column, ColumnListView, EmptyState, MenuField, ScrollView, StringView, TextControl, TextField, ToolBar, button_row, divider_for, heading, inline_error,
        side_divider_within, turning_of,
    },
    words,
};

use super::{Browser, Change, Kind, Page, Workspace, db};

// Reserve the default ring above and below the whole row. The native
// document clips at its edge, and pickers share the buttons’ baseline.
pub(super) fn action_footer(row: Element) -> Element {
    row.mt(px(olo_kit::widgets::DEFAULT_RING)).mb(px(olo_kit::widgets::DEFAULT_RING))
}

pub(super) fn row() -> Element {
    div().w_full().flex().flex_row().items_center().gap(px(m::TIGHT)).flex_shrink_0()
}

pub(super) fn pane() -> Element {
    div().flex_1().min_w_0().min_h_0().flex().flex_col().gap(px(m::TIGHT))
}

pub(super) fn well() -> Element {
    div().flex_1().min_h_0().min_w_0().overflow_hidden()
}

pub(super) fn multiline(cx: &Cx<Workspace>, field: &Child<TextField>, scroll: &ScrollHandle, height: f32) -> Element {
    let focus = field.downgrade();
    div().h(px(height)).w_full().min_w_0().flex_shrink_0().child(
        ScrollView::new(scroll).auto_hide(true).focused(field.is_focused(cx)).background(theme::palette().document_background).child(
            div().min_h(px(height - 4.)).flex().flex_col().px(px(m::TIGHT)).py(px(m::TIGHT / 2.)).child(field).child(div().flex_1().on_mouse_down(MouseButton::Left, move |_, cx| focus.focus(cx))),
        ),
    )
}

impl Workspace {
    pub(super) fn button(&self, label: &'static str, action: &'static str, enabled: bool, cx: &Cx<Self>) -> Button {
        Button::new(label).enabled(enabled).on_click(cx.listener(move |v, _, cx| {
            v.command(action, cx);
        }))
    }

    pub(super) fn controls(&self, cx: &Cx<Self>) -> Element {
        let width = f32::from(self.area.width);
        let height = f32::from(self.area.height);
        if let Some(job) = &self.job {
            let stopping = job.stop.load(Ordering::Relaxed);
            return div()
                .size_full()
                .flex()
                .justify_center()
                .items_center()
                .gap(px(m::SPACING))
                .child(turning_of(m::LABEL_ROW))
                .child(StringView::new(if stopping { "Stopping…" } else { job.label }))
                .child(self.button("Stop", "stop", !stopping, cx));
        }
        if let Some(pending) = &self.resume {
            let name = pending.at.file.path.to_string_lossy().into_owned();
            let retry = Button::new("Try Again").default(true).enabled(!self.busy()).on_click(cx.listener(|v, _, cx| {
                if let Some(pending) = &v.resume {
                    v.load(pending.at.clone(), cx);
                }
            }));
            let discard = Button::new("Discard").enabled(!self.busy()).on_click(cx.listener(|v, _, cx| v.confirm_discard(false, cx)));
            return div()
                .size_full()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap(px(m::TIGHT))
                .child(heading("Unsaved changes"))
                .child(StringView::new(name).dim(true).name(true).centred(true))
                .child(button_row().child(discard).child(retry));
        }
        if (self.tools.diagram.is_some() || self.history.showing)
            && let Some(content) = self.composition_panel(width, height, cx)
        {
            return content;
        }
        if self.tools.open() {
            return self.tool_panel(width, height, cx);
        }
        if self.history.showing {
            return self.history_panel(width, height, cx);
        }
        let Some(db) = &self.browser else {
            if let Some(content) = self.composition_panel(width, height, cx) {
                return content;
            }
            if self.mode == "query" && (self.dirty_sql() || self.book.editors.len() > 1) {
                return self.query_panel(width, height, cx);
            }
            return self.welcome(width, height, true, cx);
        };
        match &self.draft {
            Some(Change::Create { .. }) => return self.create_form(height, cx),
            Some(Change::Save { original, cells }) if self.grid.inline.is_none() => return self.row_form(db, cells, original.is_none(), width, height, cx),
            _ => {}
        }
        if let Some(content) = self.composition_panel(width, height, cx) {
            return content;
        }
        let wide = !self.focus_mode && !self.sidebar.collapsed() && width >= 710. && height >= 210. && !db.tables.is_empty();
        let mut body = pane().w_full();
        if !self.focus_mode && (height >= 286. || db.tables.is_empty() && self.mode != "query") {
            let bar = ToolBar::new(
                "db-tools",
                "Database tools",
                cx.listener(|v, command: &str, cx| {
                    v.command(command, cx);
                }),
            )
            .command("open", "folder-open")
            .command("connect", "network")
            .separator();
            let bar = match self.mode {
                "query" => bar.command("new-query", "new-document").command("save-query", "save-document").command("format", "styled-edit").command("plan", "list-bullets"),
                "schema" => bar.command("new-table", "insert-table").command("design", "styled-edit").command("relationships", "network").command("compare-schema", "document"),
                _ => bar.command("find", "query").command("add-row", "new-document").command("edit-row", "styled-edit").command("delete-row", "trash-empty"),
            };
            let bar = bar.separator().command("undo", "undo").command("redo", "redo").command("review", "list-numbers").menus(&self.menus(cx));
            body = body.child(row().child(self.connection_menu((width * 0.31).clamp(100., 248.), cx)).child(div().flex_1().min_w_0().child(bar)));
        }
        if let Some(changes) = self.transaction_bar(width, cx) {
            body = body.child(changes);
        }
        if db.tables.is_empty() && self.mode != "query" {
            if !self.can_write() {
                return body.child(well().child(EmptyState::new("No tables found").icon("database").compact(height < 260.)));
            }
            return body.child(well().child(
                EmptyState::new("No tables yet").icon("database").detail("Create a table to start adding rows.").compact(height < 260.).action("New Table…", cx.listener(|v, _, cx| v.new_table(cx))),
            ));
        }
        let side = self.sidebar.shown(width, 430.);
        let content_width = if wide { width - side - m::SECTION } else { width };
        let mut content = pane();
        if !wide && !self.focus_mode && !db.tables.is_empty() && (self.mode != "query" || height >= 312.) && (height >= 215. || !self.grid.finding && !self.history.active) {
            let mut bar = row().child(self.object_menu(db, (width * 0.54).clamp(100., 320.), cx));
            if self.mode == "schema" && height < 285. {
                bar = bar.child(self.toggle_schema(cx));
            } else if height < 210. {
                bar = bar.child(div().flex_1().min_w_0().child(StringView::new(db.at.file.path.file_name().unwrap_or_default().to_string_lossy().into_owned()).name(true).dim(true)));
            }
            content = content.child(bar);
        }
        if wide && self.mode == "schema" && height < 285. {
            content = content.child(row().child(self.toggle_schema(cx)));
        }
        if self.mode == "browse" && self.grid.finding {
            content = content.child(self.search_bar(content_width, cx));
        }
        content = match self.mode {
            "query" => content.child(self.query_panel(content_width, height, cx)),
            "schema" if db.schema.is_some() => content.child(self.schema_panel(db, content_width, height, cx)),
            "browse" if db.page.is_some() => content.child(self.data(db.page.as_ref().unwrap(), content_width, cx)),
            _ => content.child(inline_error(db.issue.clone().unwrap_or_else(|| "Refresh the database to see the latest rows.".into()))),
        };
        if wide {
            body.child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_row()
                    .gap(px(m::SECTION))
                    .child(div().w(px(side)).flex_shrink_0().child(self.object_list(db, cx)))
                    .child(content)
                    .child(side_divider_within(&self.sidebar, side + m::SECTION / 2., "Tables and views", cx.listener(|_, _, cx| cx.invalidate()))),
            )
        } else {
            body.child(content)
        }
    }

    pub(super) fn transaction_bar(&self, width: f32, cx: &Cx<Self>) -> Option<Element> {
        if !self.history.active {
            return None;
        }
        let count = self.history.groups.len();
        let mut changes = row().child(div().flex_1().min_w_0().child(StringView::new(tr!("Pending changes · {}", count)).bold(true).cut(true)));
        if width > 508. {
            changes = changes.child(self.button("Roll Back…", "rollback", self.free(), cx));
        }
        Some(changes.child(self.button("Review…", "review", self.free(), cx)).child(self.button("Commit…", "commit", self.free() && count > 0 && !self.history.detached, cx)))
    }

    pub(super) fn welcome(&self, width: f32, height: f32, server: bool, cx: &Cx<Self>) -> Element {
        let mut center = div().w_full().max_w(px(448.)).flex().flex_col().items_center().gap(px(m::TIGHT));
        if height >= 195. {
            center = center.child(
                canvas(|g, b| {
                    icons::paint(g, b, "database");
                })
                .paint_key(0)
                .size(px(48.))
                .mb(px(m::TIGHT)),
            );
        }
        if height >= 94. {
            center = center.child(StringView::new("Databases").bold(true).size(style::TITLE_SIZE).cut(true).centred(true));
        }
        if height >= 116. {
            let detail = match self.mode {
                "schema" if width < 410. => "Open a SQLite database to inspect its schema.",
                "schema" => "Open a SQLite database to inspect its tables, views and indexes.",
                "query" => "Open a SQLite database to run queries and review changes.",
                _ => "Open a SQLite database to browse its tables and edit rows.",
            };
            center = center.child(StringView::new(detail).dim(true).centred(true).lines(2));
        }
        let mut new = self.button("New Database…", "new-database", self.free(), cx);
        let mut open = self.button("Open Database…", "open", self.free(), cx);
        if new.natural_width() + open.natural_width() + m::SPACING + 6. > width.min(448.) {
            new = self.button("New…", "new-database", self.free(), cx);
            open = self.button("Open…", "open", self.free(), cx);
        }
        let connect = self.button("Connect to Server…", "connect", self.can_switch(), cx);
        let actions = div().flex().items_center().justify_center().gap(px(m::SPACING)).mt(px(m::TIGHT));
        let required = connect.natural_width() + new.natural_width() + open.natural_width() + 2. * m::SPACING + 6.;
        if server && required <= width.min(448.) {
            center = center.child(actions.child(connect).child(new).child(open.default(true)));
        } else {
            center = center.child(actions.child(new).child(open.default(true)));
            if server && height >= 238. {
                center = center.child(div().mt(px(m::TIGHT)).child(connect));
            }
        }
        div().size_full().flex().flex_col().items_center().justify_center().pb(px((height - 200.).max(0.) / 4.)).child(center)
    }

    pub(super) fn object_menu(&self, db: &Browser, width: f32, cx: &Cx<Self>) -> MenuField {
        let selected = db.tables.iter().position(|t| t.name == db.at.name).unwrap_or(0);
        let labels = db.tables.iter().map(|t| style::one_line(&t.name).into_owned().into()).collect();
        MenuField::new("db-object", labels, selected).opens_below().width(width).name("Table or view").on_change(cx.listener(|v, &index, cx| v.select_table(index, cx)))
    }

    pub(super) fn object_list(&self, db: &Browser, cx: &Cx<Self>) -> ColumnListView<Self> {
        ColumnListView::new(cx, "db-objects", &self.objects, vec![Column::new("Tables and views", 130.).no_sort()], db.tables.len(), |v, cell, g| {
            let Some(t) = v.browser.as_ref().and_then(|b| b.tables.get(cell.row)) else { return };
            let name = style::one_line(&t.name);
            if t.view {
                cell.text_keeping(g, &name, &format!(" · {}", tr!("SQL view")));
            } else {
                cell.text(g, name.into_owned());
            }
        })
        .type_select(|v, row| v.browser.as_ref().and_then(|b| b.tables.get(row)).map(|t| t.name.clone().into()).unwrap_or_default())
        .on_select(cx.listener(|v, _, cx| {
            if let Some(index) = v.objects.selected_row() {
                v.select_table(index, cx);
            } else {
                v.sync_table();
            }
        }))
    }

    pub(super) fn toggle_schema(&self, cx: &Cx<Self>) -> Button {
        Button::new(if self.show_sql { "Columns" } else { "Definition" }).on_click(cx.listener(|v, _, cx| {
            v.show_sql = !v.show_sql;
            cx.invalidate();
        }))
    }

    pub(super) fn schema_panel(&self, db: &Browser, width: f32, height: f32, cx: &Cx<Self>) -> Element {
        if height < 285. && self.show_sql {
            return well().child(&self.definitions);
        }
        let mut body = pane().child(self.schema_columns(db, width, true, cx));
        if height >= 285. {
            body = body.child(self.schema_definition(height));
        }
        body
    }

    pub(super) fn schema_definition(&self, height: f32) -> Element {
        let mut content = pane();
        if height >= 285. {
            content = content.child(heading("SQL definitions").height(m::CONTROL_HEIGHT));
        }
        content.child(well().child(&self.definitions))
    }

    pub(super) fn schema_columns(&self, db: &Browser, width: f32, compact: bool, cx: &Cx<Self>) -> Element {
        let Some(info) = &db.schema else { return pane() };
        let columns = vec![
            Column::new("Column", (width * 0.30).max(105.)).no_sort(),
            Column::new("Type", 88.).no_sort().fits_title(),
            Column::new("Constraints", 124.).no_sort().fits_title(),
            Column::new("Default", 85.).no_sort().fits_title(),
        ];
        let list = ColumnListView::new(cx, "db-schema", &self.schema, columns, info.columns.len(), |v, cell, g| {
            let Some(c) = v.browser.as_ref().and_then(|b| b.schema.as_ref()).and_then(|s| s.columns.get(cell.row)) else { return };
            let text = match cell.column {
                0 => style::one_line(&c.name).into_owned(),
                1 => c.declared.clone(),
                2 if c.generated => tr!("Generated").into(),
                2 if c.key > 0 => tr!("Primary key {}", c.key),
                2 if c.required => "NOT NULL".into(),
                2 => String::new(),
                _ => c.default.clone().unwrap_or_default(),
            };
            cell.text(g, text);
        });
        well().child(if compact { list } else { list.row_height(m::CONTROL_HEIGHT + m::TIGHT) })
    }

    pub(super) fn data(&self, page: &Page, width: f32, cx: &Cx<Self>) -> Element {
        let mut footer = row();
        if let Some(actions) = self.row_actions(width, cx) {
            footer = footer.child(actions);
        }
        pane().child(self.data_grid(page, width, true, cx)).child(footer.child(self.page_navigation(page, cx)))
    }

    pub(super) fn data_grid(&self, page: &Page, width: f32, compact: bool, cx: &Cx<Self>) -> Element {
        let query = self.mode == "query";
        let model = if query { &self.result_rows } else { &self.rows };
        let widths = if query { &self.result_widths } else { &self.row_widths };
        let marked = !query && (self.grid.overlays.iter().any(Option::is_some) || self.grid.deleted.contains(&true));
        let mark = if marked { 2. * m::CELL_INSET + m::TIGHT } else { 0. };
        let mut measured = widths.borrow_mut().columns(page, width - mark, cx.scale_factor());
        if let Some(first) = measured.first_mut() {
            first.width += mark;
        }
        let columns: std::rc::Rc<[Column]> = measured.into();
        let mut area = well();
        if !query && let Some(index) = self.grid.inline {
            let column = self.field;
            let visible = columns.clone();
            // Resizing can put the active cell outside the visible columns.
            // Follow the viewport, leaving manual scrolls alone.
            area = area.on_bounds_changed(cx.listener(move |v, _: &olo_kit::Bounds<olo_kit::Pixels>, cx| {
                if v.grid.inline != Some(index) || v.field != column {
                    return;
                }
                let cell = v.rows.cell_bounds(&visible, index, column);
                let scroll = v.rows.scroll();
                scroll.reveal_across(cx, cell.left(), cell.right());
                scroll.reveal(cx, cell.top(), cell.bottom());
            }));
        }
        let hit = columns.clone();
        let context_hit = hit.clone();
        let mut list = ColumnListView::new(cx, if query { "db-results" } else { "db-rows" }, model, columns, page.rows.len(), |v, cell, g| {
            if v.grid.inline == Some(cell.row) && v.field == cell.column {
                return;
            }
            let Some(c) = v.row_at(cell.row).and_then(|r| r.cells.get(cell.column)) else { return };
            if v.mode != "query" && cell.column == 0 {
                if v.grid.deleted.get(cell.row) == Some(&true) {
                    cell.text(g, format!("− {}", c.display()));
                    return;
                }
                if v.grid.overlays.get(cell.row).is_some_and(Option::is_some) {
                    cell.text(g, format!("• {}", c.display()));
                    return;
                }
            }
            if !cell.selected && matches!(c.kind, Kind::Null | Kind::Preview) {
                cell.text_with(g, c.display(), style::ui_font(FontWeight::NORMAL), style::secondary_on(&theme::palette(), cell.ground));
            } else {
                cell.text(g, c.display());
            }
        })
        .empty_text(if query { "The query returned no rows." } else { "This table has no rows." })
        .on_select(cx.listener(|_, _, cx| cx.invalidate()))
        .on_press(cx.asks(move |v, &(index, at): &(usize, olo_kit::Point<olo_kit::Pixels>), _| {
            if v.grid.inline.is_some() {
                return true;
            }
            v.grid_hit(&hit, index, at);
            false
        }))
        .on_open(cx.listener(|v, _, cx| v.edit_cell(cx)))
        .on_context(cx.listener(move |v, &(index, at), cx| {
            if v.grid.inline.is_some() {
                return;
            }
            v.grid_hit(&context_hit, index, at);
            let mut menu = olo_kit::Menu::new("").item("Copy Row", "copy-row").enabled(v.copy_source(cx).is_some());
            menu = menu.item("Inspect Value…", "inspect-value");
            if v.mode == "browse" {
                menu = menu.item("Filter by Value", "filter-value");
                if v.remote.is_none() {
                    menu = menu.item("Follow Key…", "follow");
                }
            }
            if v.writable() {
                let editable = v.selected().is_some();
                menu = menu
                    .item("Paste", "paste")
                    .enabled(super::grid::can_paste())
                    .separator()
                    .item("Edit Cell", "edit-cell")
                    .enabled(editable)
                    .item("Edit Row…", "edit-row")
                    .enabled(editable)
                    .item("Delete Row…", "delete-row")
                    .enabled(editable);
            }
            let dispatch = cx.listener(|v, command: &str, cx| {
                v.command(command, cx);
            });
            olo_kit::menu::context_menu(cx, menu, at, dispatch);
        }));
        if !query {
            list = list.on_sort(cx.listener(|v, _, cx| {
                if !v.free() {
                    v.rows.state_mut().sort = v.grid.filter.sort;
                    return;
                }
                v.grid.filter.sort = v.rows.state().sort;
                v.refresh_grid(cx);
            }));
            if let Some(index) = self.grid.inline {
                // Match the file panel’s in-place name editor. Its field
                // stays inside a standard list row as the table scrolls.
                let frame = canvas(|g, b| {
                    let p = theme::palette();
                    style::fill_rect(g, b, style::c(p.document_background));
                    style::frame_rect(g, b, style::c(p.keyboard_navigation));
                })
                .absolute()
                .inset_0();
                let field = div().relative().size_full().child(frame).child(div().absolute().top_0().bottom_0().left(px(m::CELL_INSET)).right(px(m::CELL_INSET)).child(&self.grid.cell));
                list = list.over_cell(index, self.field, field);
            }
        }
        area.child(if compact { list } else { list.row_height(m::CONTROL_HEIGHT + m::TIGHT) })
    }

    pub(super) fn row_actions(&self, width: f32, cx: &Cx<Self>) -> Option<Element> {
        let mut footer = div().flex().items_center().gap(px(m::TIGHT)).flex_shrink_0();
        if self.mode != "browse" || self.browser.as_ref()?.schema.as_ref()?.read_only.is_some() {
            return None;
        }
        if self.grid.inline.is_some() {
            footer = footer.child(Button::new("Cancel").on_click(cx.listener(|v, _, cx| v.cancel_draft(cx)))).child(self.button("Stage", "save", self.can_save(), cx));
        } else {
            let writable = self.writable();
            let selected = writable && self.selected().is_some();
            let add = self.button("Add Row…", "add-row", writable, cx);
            let edit = self.button("Edit Row…", "edit-row", selected, cx);
            let delete = self.button("Delete Row…", "delete-row", selected, cx);
            let room = width - 2. * m::CONTROL_HEIGHT - 5. * m::TIGHT - 88.;
            let full = add.natural_width() + edit.natural_width();
            if room >= full {
                footer = footer.child(add).child(edit);
                if room >= full + delete.natural_width() {
                    footer = footer.child(delete);
                }
            } else {
                let add = self.button("Add…", "add-row", writable, cx).min_width(54.);
                let edit = self.button("Edit…", "edit-row", selected, cx).min_width(54.);
                let both = add.natural_width() + edit.natural_width() <= room;
                footer = footer.child(add);
                if both {
                    footer = footer.child(edit);
                }
            }
        }
        Some(footer)
    }

    pub(super) fn page_navigation(&self, page: &Page, cx: &Cx<Self>) -> Element {
        let query = self.mode == "query";
        let read_only = if query { None } else { self.browser.as_ref().and_then(|b| b.schema.as_ref()).and_then(|s| s.read_only) };
        let count = match page.rows.len() {
            0 => tr!("0 rows").into(),
            1 => tr!("Row {}", page.offset + 1),
            n => tr!("Rows {} to {}", page.offset + 1, page.offset + n),
        };
        let text = if let Some(reason) = read_only {
            format!("{}  {count}", words::tr(reason))
        } else if !query && self.rows.selected_row().is_some() && self.selected().is_none() {
            tr!("Large values are read-only.").into()
        } else {
            count
        };
        div()
            .flex()
            .flex_1()
            .min_w_0()
            .items_center()
            .gap(px(m::TIGHT))
            .child(div().flex_1().min_w_0().child(StringView::new(text).dim(true).cut_words(true).right(true)))
            .child(ArrowButton::back("Previous Page").enabled(self.free() && page.offset > 0).on_click(cx.listener(|v, _, cx| v.turn_page(false, cx))))
            .child(ArrowButton::on("Next Page").enabled(self.free() && page.more).on_click(cx.listener(|v, _, cx| v.turn_page(true, cx))))
    }

    fn form_actions(&self, label: &'static str, cx: &Cx<Self>) -> Element {
        button_row().child(Button::new("Cancel").enabled(!self.busy()).on_click(cx.listener(|v, _, cx| v.cancel_draft(cx)))).child(self.button(label, "save", self.can_save(), cx).default(true))
    }

    fn create_form(&self, height: f32, cx: &Cx<Self>) -> Element {
        let mut form = div().w_full().max_w(px(510.)).flex().flex_col().gap(px(if height >= 208. { m::SPACING } else { m::TIGHT }));
        if height >= 176. {
            form = form.child(heading("New table"));
        }
        let divider = divider_for(&["Table name:", "Columns:"]);
        form = form.child(TextControl::new(cx, &self.name).label("Table name:").divider(divider)).child(TextControl::new(cx, &self.columns).label("Columns:").divider(divider));
        if height >= 146. {
            form = form.child(StringView::new("Separate columns with commas. The table gets an integer id automatically.").dim(true).lines(2));
        }
        div().size_full().flex().flex_col().items_center().justify_center().child(form.child(self.form_actions("Create Table", cx)))
    }

    fn row_form(&self, db: &Browser, cells: &[db::Cell], adding: bool, width: f32, height: f32, cx: &Cx<Self>) -> Element {
        let Some(info) = &db.schema else { return self.form_actions("Save Row", cx) };
        let column = &info.columns[self.field];
        let cell = &cells[self.field];
        let mut form = pane().w_full();
        if height >= 196. {
            let title = if adding { tr!("Add a row to “{}”", db.at.name) } else { tr!("Edit a row in “{}”", db.at.name) };
            form = form.child(heading(title).height(m::CONTROL_HEIGHT).cut(true));
        }
        if height >= 235. {
            let cols = vec![Column::new("Column", (width * 0.28).max(92.)).no_sort(), Column::new("Type", 94.).no_sort(), Column::new("Value", 108.).no_sort()];
            let list = ColumnListView::new(cx, "db-edit-row", &self.fields, cols, info.columns.len(), |v, cell, g| {
                let Some(col) = v.browser.as_ref().and_then(|b| b.schema.as_ref()).and_then(|s| s.columns.get(cell.row)) else { return };
                let Some(Change::Save { cells, .. }) = &v.draft else { return };
                let Some(value) = cells.get(cell.row) else { return };
                let text = match cell.column {
                    0 => style::one_line(&col.name).into_owned(),
                    1 if col.generated => tr!("Generated").into(),
                    1 => col.declared.clone(),
                    _ => value.display(),
                };
                cell.text(g, text);
            })
            .on_select(cx.listener(|v, _, cx| {
                if let Some(i) = v.fields.selected_row() {
                    v.show_field(i, cx);
                }
            }));
            form = form.child(well().child(list));
        }
        let mut kinds = vec![(Kind::Text, "Text"), (Kind::Integer, "Integer"), (Kind::Real, "Real"), (Kind::Blob, "BLOB (hex)"), (Kind::Null, "NULL")];
        if adding {
            kinds.push((Kind::Default, "Default"));
        }
        let selected = kinds.iter().position(|(kind, _)| *kind == cell.kind).unwrap_or_default();
        let types =
            MenuField::new("db-kind", kinds.iter().map(|(_, name)| (*name).into()).collect(), selected).name("Value type").enabled(!column.generated).on_change(cx.listener(move |v, &index, cx| {
                if let Some((kind, _)) = kinds.get(index) {
                    v.set_kind(*kind, cx);
                }
            }));
        let room = width - types.natural_width() - m::TIGHT;
        let choices = info.columns.iter().map(|c| style::one_line(&c.name).into_owned().into()).collect();
        let picker = MenuField::new("db-field", choices, self.field).name("Column").width(room.clamp(96., 330.)).on_change(cx.listener(|v, &index, cx| v.show_field(index, cx)));
        let mut bar = row().child(picker).child(types);
        if room >= 485. {
            let note = if column.generated {
                "SQLite computes this value."
            } else if column.required {
                "Required"
            } else {
                ""
            };
            bar = bar.child(div().flex_1().min_w_0().child(StringView::new(note).dim(true).cut_words(true)));
        }
        let lines = if height >= 400. {
            84.
        } else if height >= 156. {
            54.
        } else {
            32.
        };
        let actions = self.form_actions(if adding { "Insert Row" } else { "Save Row" }, cx);
        form.child(bar).child(multiline(cx, &self.value, &self.value_scroll, lines)).child(action_footer(actions))
    }
}

// Measure one representative value and its header per column on a new page
// or scale. Resizing only distributes spare space between text columns.
#[derive(Default)]
pub(super) struct Widths {
    scale: f32,
    measured: Vec<(f32, bool)>,
}

impl Widths {
    pub(super) fn columns(&mut self, page: &Page, width: f32, scale: f32) -> Vec<Column> {
        if self.scale != scale || self.measured.len() != page.columns.len() {
            self.scale = scale;
            self.measured = page
                .columns
                .iter()
                .enumerate()
                .map(|(i, title)| {
                    let mut numeric = None;
                    let mut longest = None;
                    let mut length = 0;
                    for value in page.rows.iter().filter_map(|row| row.cells.get(i)) {
                        if value.kind != Kind::Null {
                            numeric = Some(numeric.unwrap_or(true) && matches!(value.kind, Kind::Integer | Kind::Real));
                        }
                        let size = if value.kind == Kind::Null { 4 } else { value.text.chars().take(64).count() };
                        if size > length {
                            length = size;
                            longest = Some(value);
                        }
                    }
                    let numeric = numeric.unwrap_or(false);
                    let measure = |s: &str| f32::from(style::text_width(s.chars().take(64).collect::<String>(), style::PLAIN_SIZE, style::ui_font(FontWeight::NORMAL)));
                    let sample = longest.map_or(0., |value| measure(&value.display()));
                    let points = sample.max(measure(&style::one_line(title))).ceil() + 2. * m::CELL_INSET + m::TIGHT;
                    (points.clamp(if numeric { 46. } else { 72. }, 320.), numeric)
                })
                .collect();
        }
        let used = self.measured.iter().map(|(w, _)| *w).sum::<f32>();
        let text = self.measured.iter().filter(|(_, number)| !number).map(|(w, _)| *w).sum::<f32>();
        let spare = (width - olo_kit::widgets::SCROLL_BAR - m::TIGHT - used).max(0.);
        self.measured
            .iter()
            .zip(&page.columns)
            .map(|(&(w, number), title)| {
                let room = if number { w } else { w + (spare * w / text).floor() };
                // Keep neighboring column edges on whole device pixels
                // when a horizontal scroll changes the row origin.
                let room = (room * scale).round() / scale;
                let column = Column::new(style::one_line(title).into_owned(), room);
                if number { column.right() } else { column }
            })
            .collect()
    }
}
