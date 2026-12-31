//! Every range command starts with the committed edit, builds a private
//! revision, then publishes the selection and workbook in one undo step.

use olo_kit::{Cx, WindowCx};

use crate::{
    Workbook, Workspace,
    agent::parse_range,
    data,
    format::{self, Align, Style},
    formula,
    inspector::{Field::*, Section, range_text},
    sheet::{Cell, MAX_CELLS, Selection, Sheet},
    structure::{Axis, Change, Operation},
    work::{Done, Export, Picker},
    workbook::{Aggregate, Chart, ChartKind, Filter, Pivot, Rule, RuleKind},
};

fn col(text: &str) -> Result<usize, String> {
    formula::address(&format!("{}1", text.trim())).map(|at| at.col).map_err(|_| "Enter a column letter, such as B.".into())
}

fn format_command(style: &mut Style, command: &str, reference: &Style) {
    match command {
        "bold" => style.bold = !reference.bold,
        "italic" => style.italic = !reference.italic,
        "underline" => style.underline = !reference.underline,
        "borders" => style.border = !reference.border,
        "align-left" => style.align = Align::Left,
        "align-center" => style.align = Align::Center,
        "align-right" => style.align = Align::Right,
        "general" => style.number.clear(),
        "currency" => style.number = "$#,##0.00".into(),
        "percent" => style.number = "0.0%".into(),
        "date" => style.number = "yyyy-mm-dd".into(),
        "number" => style.number = "#,##0.00".into(),
        "clear-format" => *style = Style::default(),
        _ => {}
    }
}

fn axis_command(book: &mut Workbook, selection: Selection, axis: Axis, command: &str, tick: &mut impl FnMut(usize) -> Result<(), String>) -> Result<Selection, String> {
    let (a, b) = selection.corners();
    let start = axis.index(a);
    let end = axis.index(b);
    if command.starts_with("hide-") || command.starts_with("show-") {
        let layout = &mut book.sheet_mut().layout;
        let hidden = match axis {
            Axis::Row => &mut layout.hidden_rows,
            Axis::Column => &mut layout.hidden_cols,
        };
        if command.starts_with("show-") {
            hidden.clear();
            return Ok(selection);
        }
        hidden.extend(start..=end);
        let next = (end + 1..axis.limit()).chain((0..start).rev()).find(|i| !hidden.contains(i)).ok_or("Keep at least one row and column visible.")?;
        return Ok(Selection::single(axis.put(a, next)));
    }
    let op = match command {
        "insert-rows" | "insert-columns" => Operation::Insert,
        "delete-rows" | "delete-columns" => Operation::Delete,
        "row-up" | "column-left" => Operation::Move(start.checked_sub(1).ok_or("The selection is already at the edge.")?),
        _ => Operation::Move(start + 1),
    };
    let change = Change::selected(axis, selection, op);
    book.restructure(change, tick)?;
    Ok(match op {
        Operation::Move(to) => Selection { anchor: axis.put(a, to), cursor: axis.put(b, to + end - start) },
        Operation::Delete => Selection::single(a),
        _ => selection,
    })
}

impl Workspace {
    pub(super) fn switch_sheet(&mut self, index: usize, cx: &mut Cx<Self>) {
        if index >= self.document.book.sheets.len() || !self.commit(cx) {
            return;
        }
        self.document.book.active = index;
        self.inspector.chart = 0;
        self.recalculate(cx);
        self.set_selection(Selection::default(), cx);
        self.focus.focus(cx);
    }

    pub(super) fn history_jump(&mut self, index: usize, cx: &mut Cx<Self>) {
        if !self.commit(cx) {
            return;
        }
        let mut selected = self.selection;
        while self.document.cursor != index {
            let Some(next) = self.document.undo(selected, index > self.document.cursor) else { break };
            selected = next;
        }
        self.recalculate(cx);
        self.set_selection(selected, cx);
        self.focus.focus(cx);
    }

    fn apply_style(&self, cx: &WindowCx) -> Result<Style, String> {
        let field = |k| self.inspector.text(k, cx);
        let mut style = self.document.sheet().style(self.selection.cursor);
        if self.has_part("CellTypography") {
            style.family = field(Family).trim().to_owned();
            style.size = field(Size).parse().map_err(|_| "Choose a font size from 5 to 96.")?;
        }
        if self.has_part("NumberFormats") {
            style.number = field(Pattern).to_owned();
        }
        if self.has_part("CellColors") {
            style.ink = format::color(field(Ink))?;
            style.fill = format::color(field(Fill))?;
        }
        if !style.valid() {
            return Err("Check the font, size and number format.".into());
        }
        Ok(style)
    }

    fn format_range(&mut self, cmd: &str, cx: &mut Cx<Self>) -> Result<(), String> {
        let command = cmd.to_owned();
        let style = if cmd == "apply-format" { Some(self.apply_style(cx)?) } else { None };
        let font = self.has_part("CellTypography");
        let colors = self.has_part("CellColors");
        // The displayed properties describe the cursor. Only the fields
        // someone edits apply to the other cells in a mixed selection.
        let family = font && self.inspector.changed(Family, cx);
        let size = font && self.inspector.changed(Size, cx);
        let ink = colors && self.inspector.changed(Ink, cx);
        let fill = colors && self.inspector.changed(Fill, cx);
        let number = self.has_part("NumberFormats") && self.inspector.changed(Pattern, cx);
        if style.is_some() && !(family || size || ink || fill || number) {
            return Ok(());
        }
        self.edit_book("Format Cells", cx, move |book, selection, progress| {
            if selection.count() > MAX_CELLS {
                return Err("Select fewer cells to format.".into());
            }
            let sheet = book.sheet_mut();
            let reference = sheet.style(selection.cursor);
            let (a, b) = selection.corners();
            for row in a.row..=b.row {
                progress.tick(row - a.row)?;
                let range = Selection { anchor: Cell { row, ..a }, cursor: Cell { row, ..b } };
                if let Some(style) = &style {
                    if size {
                        sheet.fit_text(row, style.size);
                    }
                    let mut first = a.col;
                    let mut previous = None;
                    for at in range.cells() {
                        let mut applied = sheet.style(at);
                        if family {
                            applied.family.clone_from(&style.family);
                        }
                        if size {
                            applied.size = style.size;
                        }
                        if number {
                            applied.number.clone_from(&style.number);
                        }
                        if ink {
                            applied.ink = style.ink;
                        }
                        if fill {
                            applied.fill = style.fill;
                        }
                        if previous.as_ref().is_some_and(|style| *style == applied) {
                            continue;
                        }
                        if let Some(last) = previous.replace(applied) {
                            sheet.set_style(Selection { anchor: Cell { row, col: first }, cursor: Cell { row, col: at.col - 1 } }, last)?;
                            first = at.col;
                        }
                    }
                    if let Some(last) = previous {
                        sheet.set_style(Selection { anchor: Cell { row, col: first }, cursor: Cell { row, ..b } }, last)?;
                    }
                } else {
                    for at in range.cells() {
                        let mut style = sheet.style(at);
                        format_command(&mut style, &command, &reference);
                        sheet.set_style(Selection::single(at), style)?;
                    }
                }
            }
            Ok(selection)
        });
        Ok(())
    }

    fn apply_rule(&mut self, remove: bool, cx: &mut Cx<Self>) -> Result<(), String> {
        let field = |k| self.inspector.text(k, cx).trim().to_owned();
        let rule = if remove {
            None
        } else {
            Some(match self.inspector.rule {
                1 => RuleKind::List(field(Options).split(',').map(|s| s.trim().to_owned()).collect()),
                2 => RuleKind::Number { minimum: field(Minimum), maximum: field(Maximum) },
                3 => RuleKind::Date,
                4 => RuleKind::Condition { expression: field(Expression), color: format::color(&field(Highlight))?.ok_or("Choose a highlight color.")? },
                _ => RuleKind::Checkbox,
            })
        };
        self.edit_book(if remove { "Remove Rules" } else { "Set Rule" }, cx, move |book, range, _| {
            let sheet = book.sheet_mut();
            if let Some(kind) = rule {
                if !kind.valid() {
                    return Err("Check the list entries, limits or condition.".into());
                }
                sheet.rules.retain(|r| r.range.corners() != range.corners() || r.kind.validates() != kind.validates());
                sheet.rules.push(Rule { range, kind });
            } else {
                sheet.remove_rules(range);
            }
            Ok(range)
        });
        Ok(())
    }

    fn apply_page(&mut self, cx: &mut Cx<Self>) -> Result<(), String> {
        let i = &self.inspector;
        let mut page = self.document.sheet().page.clone();
        if self.has_part("PrintArea") {
            let area = i.text(Area, cx).trim();
            page.area = if area.is_empty() { None } else { Some(parse_range(area)?) };
            page.margin = i.text(Margin, cx).trim().parse().map_err(|_| "Choose a margin from 0 to 144 points.")?;
            page.paper = olo_print::PAPERS[i.paper].pwg.into();
            page.landscape = i.landscape;
        }
        if self.has_part("PrintHeaders") {
            page.repeat_rows = i.text(RepeatRows, cx).trim().parse().map_err(|_| "Choose up to 128 repeating rows.")?;
            page.repeat_cols = i.text(RepeatCols, cx).trim().parse().map_err(|_| "Choose up to 32 repeating columns.")?;
            page.fit_width = i.fit_width;
            page.grid_lines = i.grid_lines;
        }
        if page.margin > 144 || page.repeat_rows > 128 || page.repeat_cols > 32 {
            return Err("Use up to 144 points of margin, 128 rows and 32 columns.".into());
        }
        self.edit_book("Page Setup", cx, move |book, selection, _| {
            book.sheet_mut().page = page;
            Ok(selection)
        });
        Ok(())
    }

    fn pivot_table(&mut self, refresh: bool, cx: &mut Cx<Self>) -> Result<(), String> {
        let sheet = self.document.sheet();
        let spec = if refresh {
            sheet.pivot.clone().ok_or("Choose a pivot table to refresh.")?
        } else {
            let field = |k| self.inspector.text(k, cx).trim();
            Pivot {
                output: None,
                source: sheet.name.clone(),
                range: data::data_range(sheet, self.selection),
                group: col(field(Group))?,
                across: if field(Across).is_empty() { None } else { Some(col(field(Across))?) },
                measure: col(field(Measure))?,
                aggregate: [Aggregate::Sum, Aggregate::Count, Aggregate::Average, Aggregate::Min, Aggregate::Max][self.inspector.aggregate],
            }
        };
        self.edit_book(if refresh { "Refresh Pivot Table" } else { "Create Pivot Table" }, cx, move |book, _, progress| {
            let target = book.active;
            book.active = book.index(&spec.source).ok_or("The source sheet is missing.")?;
            let stop = progress.stop.clone();
            let results = formula::calculate_book(book, &stop, |n| {
                let _ = progress.tick(n);
            });
            let table = data::pivot(book.sheet(), &results, spec, &mut |n| progress.tick(n))?;
            if refresh {
                book.active = target;
                data::refresh_pivot(book.sheet_mut(), table, &mut |n| progress.tick(n))?;
            } else {
                book.add(table, &book.next_name("Pivot"))?;
            }
            Ok(Selection::default())
        });
        Ok(())
    }

    fn sort_filter(&mut self, cmd: &str, cx: &mut Cx<Self>) -> Result<(), String> {
        let mut range = data::data_range(self.document.sheet(), self.selection);
        let (a, b) = range.corners();
        if self.inspector.headers && a.row < b.row {
            range = Selection { anchor: a.offset(1, 0), cursor: b };
        }
        let key = col(self.inspector.text(Key, cx))?;
        if !(a.col..=b.col).contains(&key) {
            return Err("Choose a column inside the selected range.".into());
        }
        if cmd == "filter" {
            let expression = self.inspector.text(Criteria, cx).trim().to_owned();
            if expression.is_empty() {
                return Err("Enter a value or condition to filter by.".into());
            }
            self.edit_book("Filter Rows", cx, move |book, selection, _| {
                book.sheet_mut().layout.filter = Some(Filter { range, col: key, expression });
                Ok(selection)
            });
        } else {
            let reverse = cmd == "sort-desc";
            self.edit_book("Sort Rows", cx, move |book, selection, progress| {
                let stop = progress.stop.clone();
                let results = formula::calculate_book(book, &stop, |n| {
                    let _ = progress.tick(n);
                });
                data::sort(book.sheet_mut(), &results, range, key, reverse, &mut |n| progress.tick(n))?;
                Ok(selection)
            });
        }
        Ok(())
    }

    fn find_text(&mut self, cmd: &str, cx: &mut Cx<Self>) {
        let query = self.inspector.text(Search, cx).to_owned();
        if query.is_empty() {
            self.open_section(Section::Find, cx);
            return;
        }
        if !self.commit(cx) {
            return;
        }
        let sheet = self.document.sheet().clone();
        let at = self.selection.cursor;
        if cmd.starts_with("replace") {
            let replacement = self.inspector.text(Replacement, cx).to_owned();
            let only = (cmd == "replace").then_some(at);
            self.edit_book(if only.is_some() { "Replace" } else { "Replace All" }, cx, move |book, _, progress| {
                data::replace(book.sheet_mut(), &query, &replacement, only, &mut |n| progress.tick(n)).map(Selection::single)
            });
        } else {
            let previous = cmd == "find-previous";
            self.work("Finding…", cx, move |progress| data::find(&sheet, at, &query, previous, &mut |n| progress.tick(n)).map(Done::Found));
        }
    }

    fn chart_command(&mut self, cmd: &str, cx: &mut Cx<Self>) -> Result<(), String> {
        let chart = Chart {
            title: self.inspector.text(Title, cx).trim().to_owned(),
            range: parse_range(self.inspector.text(ChartRange, cx))?,
            kind: [ChartKind::Line, ChartKind::Bar, ChartKind::Pie, ChartKind::Scatter][self.inspector.kind],
            headers: self.inspector.headers,
        };
        let index = self.inspector.chart;
        let create = cmd == "add-chart";
        let remove = cmd == "remove-chart";
        let n = self.document.sheet().charts.len();
        if create {
            self.inspector.chart = n;
        }
        self.edit_book(
            if create {
                "Add Chart"
            } else if remove {
                "Remove Chart"
            } else {
                "Change Chart"
            },
            cx,
            move |book, selection, _| {
                let charts = &mut book.sheet_mut().charts;
                if create {
                    charts.push(chart);
                } else if index >= charts.len() {
                    return Err("Choose a chart.".into());
                } else if remove {
                    charts.remove(index);
                } else {
                    charts[index] = chart;
                }
                Ok(selection)
            },
        );
        Ok(())
    }

    pub(super) fn extra_command(&mut self, cmd: &str, cx: &mut Cx<Self>) -> Result<bool, String> {
        match cmd {
            "import-text" => self.panel(Picker::Import, cx),
            "export-xlsx" => self.panel(Picker::Export(Export::Xlsx), cx),
            "export-ods" => self.panel(Picker::Export(Export::Ods), cx),
            "export-csv" => self.panel(Picker::Export(Export::Csv), cx),
            "export-pdf" => self.panel(Picker::Export(Export::Pdf(None)), cx),
            "print" => self.print(cx),
            "sidebar" => {
                if self.inspector.pane.showing() {
                    self.hide_section(cx);
                } else {
                    self.open_section(self.inspector.section, cx);
                }
            }
            "format" => self.open_section(Section::Format, cx),
            "sheet-options" => self.open_section(Section::Sheet, cx),
            "rules" => self.open_section(Section::Rules, cx),
            "find" => self.open_section(Section::Find, cx),
            "data" => self.open_section(Section::Data, cx),
            "pivot" => self.open_section(Section::Pivot, cx),
            "history" => self.open_section(Section::History, cx),
            "page-setup" => self.open_section(Section::Page, cx),
            "charts" => self.open_section(Section::Charts, cx),
            "add-sheet" | "duplicate-sheet" => {
                let duplicate = cmd == "duplicate-sheet";
                self.edit_book(if duplicate { "Duplicate Sheet" } else { "Add Sheet" }, cx, move |book, _, _| {
                    let sheet = if duplicate { book.sheet().clone() } else { Sheet::default() };
                    book.add(sheet, &book.next_name("Sheet"))?;
                    Ok(Selection::default())
                });
            }
            "rename-sheet" => {
                let name = self.inspector.text(SheetName, cx).to_owned();
                self.edit_book("Rename Sheet", cx, move |book, selection, progress| {
                    book.rename(&name, &mut |n| progress.tick(n))?;
                    Ok(selection)
                });
            }
            "delete-sheet" => self.edit_book("Delete Sheet", cx, |book, _, progress| {
                book.remove_sheet(&mut |n| progress.tick(n))?;
                Ok(Selection::default())
            }),
            "define-name" | "remove-name" => {
                let name = self.inspector.text(RangeName, cx).trim().to_ascii_uppercase();
                let remove = cmd == "remove-name";
                self.edit_book(if remove { "Remove Name" } else { "Define Name" }, cx, move |book, selection, _| {
                    if remove {
                        book.names.remove(&name).ok_or("Choose a named range.")?;
                    } else {
                        book.name_range(&name, selection)?;
                    }
                    Ok(selection)
                });
            }
            "insert-rows" | "delete-rows" | "hide-rows" | "show-rows" | "row-up" | "row-down" | "insert-columns" | "delete-columns" | "hide-columns" | "show-columns" | "column-left"
            | "column-right" => {
                let axis = if cmd.contains("row") { Axis::Row } else { Axis::Column };
                let label = match cmd {
                    "insert-rows" => "Insert Rows",
                    "delete-rows" => "Delete Rows",
                    "hide-rows" => "Hide Rows",
                    "show-rows" => "Show All Rows",
                    "insert-columns" => "Insert Columns",
                    "delete-columns" => "Delete Columns",
                    "hide-columns" => "Hide Columns",
                    "show-columns" => "Show All Columns",
                    "row-up" | "row-down" => "Move Rows",
                    _ => "Move Columns",
                };
                let cmd = cmd.to_owned();
                self.edit_book(label, cx, move |book, selection, progress| axis_command(book, selection, axis, &cmd, &mut |n| progress.tick(n)));
            }
            "resize-cells" => {
                let dimension = |field, limits: std::ops::RangeInclusive<u16>, error| {
                    self.inspector.changed(field, cx).then(|| self.inspector.text(field, cx).trim().parse::<u16>().ok().filter(|n| limits.contains(n)).ok_or(error)).transpose()
                };
                let width = dimension(Width, 16..=2048, "Choose a column width from 16 to 2,048 points.")?;
                let height = dimension(Height, 12..=1024, "Choose a row height from 12 to 1,024 points.")?;
                if width.is_none() && height.is_none() {
                    return Ok(true);
                }
                self.edit_book("Resize Cells", cx, move |book, selection, progress| {
                    let (a, b) = selection.corners();
                    let layout = &mut book.sheet_mut().layout;
                    if let Some(height) = height {
                        for row in a.row..=b.row {
                            progress.tick(row - a.row)?;
                            layout.heights.insert(row, height);
                        }
                    }
                    if let Some(width) = width {
                        for col in a.col..=b.col {
                            layout.widths.insert(col, width);
                        }
                    }
                    Ok(selection)
                });
            }
            "freeze" | "unfreeze" | "freeze-row" | "freeze-column" => {
                let at = match cmd {
                    "unfreeze" => Cell::default(),
                    "freeze-row" => Cell { row: 1, col: 0 },
                    "freeze-column" => Cell { row: 0, col: 1 },
                    _ => self.selection.cursor,
                };
                self.edit_book("Freeze Panes", cx, move |book, selection, _| {
                    book.sheet_mut().layout.freeze = at;
                    Ok(selection)
                });
            }
            "apply-format" | "bold" | "italic" | "underline" | "borders" | "align-left" | "align-center" | "align-right" | "currency" | "date" | "percent" | "general" | "number" | "clear-format" => {
                self.format_range(cmd, cx)?
            }
            "apply-rule" | "remove-rule" => self.apply_rule(cmd == "remove-rule", cx)?,
            "sort-asc" | "sort-desc" | "filter" => self.sort_filter(cmd, cx)?,
            "clear-filter" => self.edit_book("Clear Filter", cx, |book, selection, _| {
                book.sheet_mut().layout.filter = None;
                Ok(selection)
            }),
            "find-again" | "find-previous" | "replace" | "replace-all" => self.find_text(cmd, cx),
            "create-pivot" | "refresh-pivot" => self.pivot_table(cmd == "refresh-pivot", cx)?,
            "add-chart" | "change-chart" | "remove-chart" => self.chart_command(cmd, cx)?,
            "apply-page" => self.apply_page(cx)?,
            "use-area" => {
                self.inspector.set(Area, range_text(self.selection), cx);
            }
            _ => return Ok(false),
        }
        Ok(true)
    }
}
