//! Each tab owns one model. OTalk supplies the arrangement and the public
//! choices. Cell text, paths, formula results and edits stay in that model.

use std::sync::Arc;

use olo_kit::{
    Bounds, Cx, Element, InteractiveElement as _, IntoElement as _, ParentElement as _, Pixels, Styled as _, div, metrics as m,
    parts::Part,
    px, style, theme,
    widgets::{Button, MenuField, Panes, StringView, TextControl, side_divider_within},
};

use crate::Workspace;

impl Workspace {
    pub fn set_composition(&mut self, tree: Option<Arc<Part>>, cx: &mut Cx<Self>) {
        if self.composition == tree {
            return;
        }
        let color = self.reference_colors();
        let before = self.composition.as_deref().and_then(|part| part.find("SheetInspector")).cloned();
        self.composition = tree;
        let now = self.reference_colors();
        if color != now {
            self.editor.update(cx, |field, cx| {
                if now {
                    field.set_colors(Some(std::rc::Rc::new(crate::completion::highlight)), cx);
                } else {
                    field.set_colors(None, cx);
                }
            });
        }
        if let Some(tree) = self.composition.as_deref() {
            if let Some(show) = tree.find("SheetGrid").and_then(|p| p.props.get("formulas")).and_then(|v| v.as_bool()) {
                self.formulas = show;
            }
            if self.location.is_focused(cx) && tree.find("CellAddress").is_none() {
                self.focus.focus(cx);
            }
            self.inline_edit = tree.find("FormulaBar").is_none() && (self.editor.is_focused(cx) || self.draft(cx));
            if self.inspector.focused(cx).is_some() && tree.find("SheetInspector").is_none() {
                self.focus.focus(cx);
            }
            if tree.find("SheetInspector") != before.as_ref() {
                self.populate(cx);
            }
        }
        self.generation += 1;
        cx.invalidate();
    }

    pub(super) fn has_part(&self, kind: &str) -> bool {
        self.composition.as_ref().is_none_or(|tree| tree.find(kind).is_some())
    }

    pub(super) fn option(&self, kind: &str, key: &str) -> bool {
        self.composition.as_ref().and_then(|p| p.find(kind)).and_then(|p| p.props.get(key)).and_then(|v| v.as_bool()).unwrap_or(true)
    }

    fn reference_colors(&self) -> bool {
        if self.has_part("FormulaBar") { self.option("FormulaBar", "references") } else { self.option("SheetGrid", "references") }
    }

    pub(super) fn focus_editor(&mut self, cx: &mut Cx<Self>) {
        self.inline_edit = !self.has_part("FormulaBar");
        self.editor.focus(cx);
        cx.invalidate();
    }

    pub(super) fn layout(&self, cx: &mut Cx<Self>) -> Element {
        let mut root = div()
            .size_full()
            .min_h_0()
            .min_w_0()
            .flex()
            .flex_col()
            .gap(px(m::TIGHT))
            .on_bounds_changed(cx.listener(|view, b: &Bounds<Pixels>, cx| {
                if b.size != view.room {
                    view.room = b.size;
                    cx.invalidate();
                }
            }))
            .capture_key_down(cx.listener(Self::key));
        if let Some(source) = &self.importing {
            root = root.child(self.import_view(source, cx));
            if let Some(status) = self.progress_line(cx) {
                root = root.child(status);
            }
            return root;
        }
        let fallback;
        let tree = if let Some(composition) = self.composition.as_deref() {
            composition
        } else {
            fallback = crate::legacy::layout(self.inspector.section);
            fallback.as_ref()
        };
        let width = f32::from(self.room.width);
        if let Some(body) = self.render_part(tree, width, cx) {
            root = root.child(body);
        }
        // A long operation always needs its own Stop control, even in a
        // custom layout that has no permanent footer.
        if tree.find("SheetProgress").is_none()
            && let Some(progress) = self.progress_line(cx)
        {
            root = root.child(progress);
        }
        root
    }

    fn progress_line(&self, cx: &Cx<Self>) -> Option<Element> {
        let job = self.job.as_ref().or(self.calculating.as_ref())?;
        let text = if job.progress == 0 { job.label.to_owned() } else { format!("{} {}", job.label, job.progress) };
        let mut row = div().flex().items_center().gap(px(m::TIGHT)).w_full().flex_shrink_0().min_w_0().h(px(m::CONTROL_HEIGHT)).child(div().flex_1().min_w_0().child(StringView::new(text).cut(true)));
        if self.restoring.is_none() {
            row = row.child(Button::new("Stop").small().on_click(cx.listener(|v, _, cx| v.stop(cx))));
        }
        Some(row)
    }

    pub(super) fn render_part(&self, part: &Part, width: f32, cx: &mut Cx<Self>) -> Option<Element> {
        part.render(&mut |node| self.leaf(node, width, cx))
    }

    fn split(&self, part: &Part, width: f32, cx: &mut Cx<Self>) -> Element {
        let inspector = part.children.iter().position(|node| node.kind == "SheetInspector");
        let trailing = inspector.is_some_and(|index| index > 0);
        let side = self.inspector.pane.clone().trailing(trailing);
        let pane = if self.distraction_free || inspector.is_none() { Panes::Rest } else { side.panes(width, 324.) };
        let mut area = div().relative().flex().w_full().flex_1().min_h_0().min_w_0().overflow_hidden();
        for child in &part.children {
            if child.kind == "SheetInspector" {
                if pane != Panes::Rest {
                    let room = if pane == Panes::Pane { width } else { pane.width() };
                    area = area.child(self.inspector_view(child, room, trailing && pane != Panes::Pane, cx));
                }
            } else if pane != Panes::Pane
                && let Some(element) = self.render_part(child, width - pane.width(), cx)
            {
                area = area.child(element);
            }
        }
        if !self.distraction_free && inspector.is_some() && !side.alone() {
            area = area.child(side_divider_within(
                &side,
                pane.width(),
                "Inspector",
                cx.listener(|v, _, cx| {
                    if v.inspector.pane.collapsed() && !v.inspector.pane.dragging() {
                        v.hide_section(cx);
                    } else {
                        cx.invalidate();
                    }
                }),
            ));
            if side.dragging() {
                area = area.on_window_mouse_up(cx.listener(|v, e: &olo_kit::MouseUpEvent, cx| {
                    if e.button == olo_kit::MouseButton::Left && v.inspector.pane.collapsed() {
                        v.hide_section(cx);
                    }
                }));
            }
        }
        area
    }

    fn leaf(&self, node: &Part, width: f32, cx: &mut Cx<Self>) -> Option<Element> {
        let name = node.kind.as_str();
        let busy = self.job.is_some() || self.calculating.is_some();
        // A formula bar can be placed directly above the grid or in
        // a row with other fields. Let it grow only across the row.
        let line = || div().flex_1().min_w_0().h(px(m::CONTROL_HEIGHT)).max_h(px(m::CONTROL_HEIGHT));
        let hidden = self.distraction_free && !self.editor.is_focused(cx);
        let show_hint = || self.has_part("FormulaHints") && self.hint(cx).is_some();
        Some(match name {
            "ToolStrip" => {
                if self.distraction_free || self.room.height < px(235.) || width < 300. {
                    return None;
                }
                let command = cx.listener(|v, command: &str, cx| {
                    v.perform(command, cx);
                });
                node.toolbar("Spreadsheet Tools", width, &self.menus(cx), command)
            }
            "SheetSplit" => self.split(node, width, cx),
            "SheetInspector" => self.inspector_view(node, width, false, cx),
            "CellAddress" => TextControl::new(cx, &self.location).width(72.).into_element(),
            "FormulaBar" => line().child(TextControl::new(cx, &self.editor)),
            "FormulaAction" => {
                if width < 300. {
                    return None;
                }
                let (label, cmd) = Self::formula_action(node.string("function"))?;
                Button::new(label).min_width(52.).enabled(!self.locked()).on_click(cx.listener(move |v, _, cx| v.insert_function(cmd, cx))).into_element()
            }
            "SheetGrid" => {
                let grid = self.grid(cx);
                if self.inline_edit && !self.has_part("FormulaBar") {
                    div().flex_1().min_h_0().min_w_0().flex().flex_col().gap(px(m::TIGHT)).child(TextControl::new(cx, &self.editor)).child(grid)
                } else {
                    grid
                }
            }
            "SheetProgress" => return self.progress_line(cx),
            "FormulaHints" => {
                if busy {
                    return None;
                }
                line().child(StringView::new(self.hint(cx)?.text).cut(true))
            }
            "SheetTabs" => {
                if hidden || busy || show_hint() {
                    return None;
                }
                let book = &self.document.book;
                let names = book.sheets.iter().map(|s| s.name.clone().into()).collect();
                MenuField::new("tables-sheet", names, book.active)
                    .name("Active Sheet")
                    .width((width * 0.32).clamp(86., 175.))
                    .on_change(cx.listener(|v, &index, cx| v.switch_sheet(index, cx)))
                    .into_element()
            }
            "WorkbookTitle" => {
                if hidden || busy || show_hint() {
                    return None;
                }
                if width <= 420. {
                    if !self.dirty(cx) {
                        return None;
                    }
                    StringView::new("Modified").dim(true).into_element()
                } else {
                    let title = if self.dirty(cx) { olo_kit::tr!("{} · Modified", self.name()) } else { self.name() };
                    line().child(StringView::new(title).cut(true).dim(true))
                }
            }
            "SelectionSummary" => {
                if hidden || busy || show_hint() {
                    return None;
                }
                let (value, error) = self.reading(node.props.get("statistics").and_then(|v| v.as_bool()).unwrap_or(true));
                let mut reading = StringView::new(value).right(true).cut(true);
                if error {
                    reading = reading.color(style::c(theme::palette().failure));
                }
                line().child(reading)
            }
            "SheetCommand" => return self.edit_button(node.string("command"), cx),
            _ => return self.property_part(node, width, cx),
        })
    }

    fn edit_button(&self, command: &str, cx: &Cx<Self>) -> Option<Element> {
        if !self.supports_command(command) {
            return None;
        }
        let sheet = self.document.sheet();
        let (a, b) = self.selection.corners();
        let allowed = match command {
            "delete-sheet" => self.document.book.sheets.len() > 1,
            "remove-name" => self.has_part("RangeNames") && !self.document.book.names.is_empty(),
            "define-name" => self.has_part("RangeNames"),
            "rename-sheet" => self.has_part("SheetSettings"),
            "resize-cells" => self.has_part("CellDimensions"),
            "freeze" => self.selection.cursor != crate::sheet::Cell::default(),
            "unfreeze" => sheet.layout.freeze != crate::sheet::Cell::default(),
            "clear-format" => sheet.has_formats(),
            "row-up" => a.row > 0,
            "row-down" => b.row + 1 < crate::sheet::ROWS,
            "column-left" => a.col > 0,
            "column-right" => b.col + 1 < crate::sheet::COLS,
            "recalculate" => !sheet.formulas.is_empty(),
            "sort-asc" | "sort-desc" => self.has_part("SortRows"),
            "filter" => self.has_part("RowFilter"),
            "use-area" => self.has_part("PrintArea"),
            "apply-page" => self.has_part("PrintArea") || self.has_part("PrintHeaders"),
            "find-previous" | "find-again" => self.has_part("FindCells"),
            "replace" | "replace-all" => self.has_part("FindCells") && self.option("FindCells", "replace"),
            "remove-rule" => !sheet.rules.is_empty(),
            "clear-filter" => sheet.layout.filter.is_some(),
            "change-chart" => self.has_part("ChartSettings") && !sheet.charts.is_empty(),
            "remove-chart" => !sheet.charts.is_empty(),
            "refresh-pivot" => sheet.pivot.is_some(),
            "fill-down" => a.row < b.row,
            "fill-right" => a.col < b.col,
            "show-rows" => !sheet.layout.hidden_rows.is_empty(),
            "show-columns" => !sheet.layout.hidden_cols.is_empty(),
            "apply-rule" => self.has_part("CellValidation"),
            "apply-format" => ["CellTypography", "CellColors", "NumberFormats"].iter().any(|part| self.has_part(part)),
            "create-pivot" => self.has_part("PivotFields"),
            "add-chart" => self.has_part("ChartSettings"),
            _ => true,
        };
        let label = Self::sheet_command_label(command)?;
        let button = Button::new(label).small();
        let button = if command == "apply-format" { button.min_width(olo_kit::widgets::button_width("Number", true)) } else { button };
        let cmd = command.to_owned();
        let item = button
            .enabled(allowed && !self.locked())
            .on_click(cx.listener(move |v, _, cx| {
                v.perform(&cmd, cx);
            }))
            .into_element();
        // Wrap at the translated label width before taking the spare
        // space at the end of each number format row.
        Some(match command {
            "date" | "clear-format" => item.flex_grow(),
            _ => item,
        })
    }

    /// The native caption and command for a quick formula. A preview
    /// can look up the caption without creating a workbook.
    pub fn formula_action(function: &str) -> Option<(&'static str, &'static str)> {
        Some(match function {
            "sum" => ("Sum", "sum"),
            "average" => ("Average", "average"),
            "count" => ("Count", "count"),
            "min" => ("Minimum", "min"),
            "max" => ("Maximum", "max"),
            _ => return None,
        })
    }

    /// The English caption for a SheetCommand button in the editor or preview.
    pub fn sheet_command_label(command: &str) -> Option<&'static str> {
        Some(match command {
            "apply-format" | "filter" | "apply-page" | "apply-rule" => "Apply",
            "define-name" => "Define",
            "remove-name" | "remove-chart" => "Remove",
            "rename-sheet" => "Rename",
            "duplicate-sheet" => "Duplicate",
            "resize-cells" => "Resize",
            "sort-asc" => "Ascending",
            "sort-desc" => "Descending",
            "remove-rule" => "Remove Rule",
            "find-previous" => "Previous",
            "find-again" => "Next",
            "replace" => "Replace",
            "replace-all" => "Replace All",
            "create-pivot" => "Create Pivot Table",
            "refresh-pivot" => "Refresh",
            "add-chart" => "Add Chart",
            "change-chart" => "Update",
            "use-area" => "Use Selection",
            "export-pdf" => "PDF…",
            "freeze" => "Freeze Panes",
            "bold" => "Bold",
            "italic" => "Italic",
            "underline" => "Underline",
            "borders" => "Borders",
            "align-left" => "Align Left",
            "align-center" => "Center",
            "align-right" => "Align Right",
            "general" => "General",
            "number" => "Number",
            "currency" => "Currency",
            "percent" => "Percent",
            "date" => "Date",
            "clear-format" => "Clear Formatting",
            "add-sheet" => "Add Sheet",
            "delete-sheet" => "Delete Sheet",
            "unfreeze" => "Unfreeze Panes",
            "freeze-row" => "Top Row",
            "freeze-column" => "First Column",
            "insert-rows" => "Insert Rows",
            "delete-rows" => "Delete Rows",
            "row-up" => "Move Up",
            "row-down" => "Move Down",
            "hide-rows" => "Hide Rows",
            "show-rows" => "Show All Rows",
            "insert-columns" => "Insert Columns",
            "delete-columns" => "Delete Columns",
            "column-left" => "Move Left",
            "column-right" => "Move Right",
            "hide-columns" => "Hide Columns",
            "show-columns" => "Show All Columns",
            "clear-filter" => "Clear Filter",
            "rules" => "Validation…",
            "pivot" => "Pivot Table…",
            "print" => "Print…",
            "fill-down" => "Fill Down",
            "fill-right" => "Fill Right",
            "recalculate" => "Recalculate",
            _ => return None,
        })
    }
}
