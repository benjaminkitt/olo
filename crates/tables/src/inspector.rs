//! Inspector controls edit the current selection. Find and Replace retain
//! the search strings when the grid moves to another matching cell.

use olo_kit::{
    Child, Cx, Element, InteractiveElement as _, ParentElement as _, ScrollHandle, Styled as _, WindowCx, div, metrics as m,
    parts::Part,
    px,
    widgets::{Button, CheckBox, Column, ColumnListView, Front, ListModel, MenuField, ScrollView, SidePane, StringView, TextControl, TextField, TextFieldEvent, heading, text_field},
    words,
};
use serde_json::{Value as Json, json};

use crate::{
    Workspace, import,
    sheet::{Selection, column},
    workbook::RuleKind,
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Section {
    Format,
    Sheet,
    Data,
    Rules,
    Find,
    Pivot,
    Charts,
    Page,
    History,
}
const SECTIONS: [Section; 9] = [Section::Format, Section::Sheet, Section::Data, Section::Rules, Section::Find, Section::Pivot, Section::Charts, Section::Page, Section::History];
const TITLES: [&str; 9] = ["Format Cells", "Sheet", "Sort and Filter", "Validation", "Find and Replace", "Pivot Table", "Charts", "Page Setup", "History"];

impl Section {
    fn parts(self) -> &'static [&'static str] {
        match self {
            Self::Format => &["CellTypography", "CellColors", "NumberFormats"],
            Self::Sheet => &["SheetSettings", "RangeNames", "CellDimensions"],
            Self::Data => &["SortRows", "RowFilter"],
            Self::Rules => &["CellValidation"],
            Self::Find => &["FindCells"],
            Self::Pivot => &["PivotFields"],
            Self::Charts => &["ChartSettings", "ChartPreview"],
            Self::Page => &["PrintArea", "PrintHeaders"],
            Self::History => &["SheetHistory"],
        }
    }
    fn fields(self) -> &'static [Field] {
        match self {
            Section::Format => &[Family, Size, Ink, Fill, Pattern],
            Section::Sheet => &[SheetName, RangeName, Width, Height],
            Section::Data => &[Key, Criteria],
            Section::Rules => &[Options, Minimum, Maximum, Expression, Highlight],
            Section::Find => &[Search, Replacement],
            Section::Pivot => &[Group, Measure, Across],
            Section::Charts => &[Title, ChartRange],
            Section::Page => &[Area, Margin, RepeatRows, RepeatCols],
            Section::History => &[],
        }
    }
    pub fn mode(self) -> &'static str {
        match self {
            Self::Format => "format",
            Self::Sheet => "sheet",
            Self::Page => "page",
            Self::Data => "data",
            Self::Rules => "rules",
            Self::Find => "find",
            Self::Pivot => "pivot",
            Self::Charts => "charts",
            Self::History => "history",
        }
    }
}

#[derive(Clone, Copy)]
pub enum Field {
    Family,
    Size,
    Ink,
    Fill,
    Pattern,
    SheetName,
    RangeName,
    Width,
    Height,
    Key,
    Criteria,
    Options,
    Minimum,
    Maximum,
    Expression,
    Highlight,
    Search,
    Replacement,
    Group,
    Measure,
    Across,
    Title,
    Area,
    Margin,
    RepeatRows,
    RepeatCols,
    ChartRange,
}
use Field::*;

const FIELDS: [(&str, &str, &str); 27] = [
    ("Font", "System font", "apply-format"),
    ("Size", "12", "apply-format"),
    ("Text color", "#172432", "apply-format"),
    ("Cell color", "#FCEDAB", "apply-format"),
    ("Format", "#,##0.00", "apply-format"),
    ("Sheet name", "Sheet1", "rename-sheet"),
    ("Range name", "Sales", "define-name"),
    ("Width", "112", "resize-cells"),
    ("Height", "24", "resize-cells"),
    ("Column", "A", "sort-asc"),
    ("Filter", ">=10", "filter"),
    ("List items", "Yes, No", "apply-rule"),
    ("Minimum", "", "apply-rule"),
    ("Maximum", "", "apply-rule"),
    ("Condition", ">0", "apply-rule"),
    ("Highlight", "#FCEDAB", "apply-rule"),
    ("Find", "", "find-again"),
    ("Replace with", "", "replace"),
    ("Group by", "A", "create-pivot"),
    ("Values", "B", "create-pivot"),
    ("Across", "Optional", "create-pivot"),
    ("Title", "", "add-chart"),
    ("Print area", "A1:D20", "apply-page"),
    ("Margin", "36", "apply-page"),
    ("Repeat rows", "0", "apply-page"),
    ("Repeat columns", "0", "apply-page"),
    ("Range", "A1:B8", "change-chart"),
];

pub struct Inspector {
    pub pane: SidePane,
    pub section: Section,
    pub fields: Vec<Child<TextField>>,
    populated: [u64; FIELDS.len()],
    pub headers: bool,
    pub rule: usize,
    pub aggregate: usize,
    pub kind: usize,
    pub chart: usize,
    pub paper: usize,
    pub landscape: bool,
    pub fit_width: bool,
    pub grid_lines: bool,
    pub mode: String,
    scroll: ScrollHandle,
    chart_room: f32,
    list: ListModel,
    preview: ListModel,
}

pub fn range_text(selection: Selection) -> String {
    let (a, b) = selection.corners();
    if a == b { a.to_string() } else { format!("{a}:{b}") }
}

fn rgb(color: Option<[u8; 3]>) -> String {
    color.map_or_else(String::new, |[r, g, b]| format!("#{r:02X}{g:02X}{b:02X}"))
}

impl Inspector {
    pub fn new(cx: &mut Cx<Workspace>) -> Self {
        let fields = FIELDS
            .iter()
            .map(|&(name, hint, command)| {
                let field = text_field(cx, |f| f.name(name).hint(hint).no_controls().keeps_enter().max_len(1024));
                cx.subscribe(&field, move |v, event: &TextFieldEvent, cx| {
                    if matches!(event, TextFieldEvent::Entered) {
                        v.perform(command, cx);
                    }
                });
                field
            })
            .collect();
        Self {
            fields,
            populated: [0; FIELDS.len()],
            pane: SidePane::new(268., 240.).restored(None, true).first(Front::Rest),
            section: Section::Format,
            headers: true,
            rule: 0,
            aggregate: 0,
            kind: 0,
            chart: 0,
            paper: 0,
            landscape: false,
            fit_width: true,
            grid_lines: true,
            mode: String::new(),
            scroll: ScrollHandle::new(),
            chart_room: 0.,
            list: ListModel::new(false),
            preview: ListModel::new(false),
        }
    }

    pub fn state(&self) -> Json {
        json!([self.pane.width(), self.pane.collapsed(), self.section as usize, self.chart, self.mode])
    }

    pub fn restore(&mut self, state: &Json) {
        let width = state[0].as_f64().map(|f| f.clamp(240., 1600.) as f32);
        self.pane = SidePane::new(268., 240.).first(Front::Rest).restored(width, state[1].as_bool().unwrap_or(true));
        // Keep the selected section in front when a restored window
        // later becomes too narrow for the grid and inspector together.
        if !self.pane.collapsed() {
            self.pane.show_pane();
        }
        self.section = state[2].as_u64().and_then(|n| SECTIONS.get(n as usize)).copied().unwrap_or(Section::Format);
        self.chart = state[3].as_u64().unwrap_or_default().min(127) as usize;
        self.mode = state[4].as_str().unwrap_or_default().to_owned();
    }

    pub fn text<'a>(&'a self, k: Field, cx: &'a WindowCx) -> &'a str {
        self.fields[k as usize].read(cx).text()
    }

    pub fn set(&mut self, k: Field, value: String, cx: &mut Cx<Workspace>) {
        let field = &self.fields[k as usize];
        if field.read(cx).text() != value {
            field.update(cx, |f, cx| {
                f.clear_secret(cx);
                f.set_text(value, cx);
            });
        }
        self.populated[k as usize] = field.read(cx).written();
    }

    pub fn changed(&self, k: Field, cx: &WindowCx) -> bool {
        self.populated[k as usize] != self.fields[k as usize].read(cx).written()
    }

    pub fn focused(&self, cx: &WindowCx) -> Option<&Child<TextField>> {
        self.fields.iter().find(|field| field.is_focused(cx))
    }
}

fn row() -> Element {
    div().w_full().flex().flex_wrap().items_center().flex_shrink_0().gap(px(m::TIGHT))
}
fn stack() -> Element {
    div().w_full().flex().flex_col().flex_shrink_0().gap(px(m::TIGHT))
}
fn menu(id: &'static str, name: &'static str, options: &[&'static str], index: usize) -> MenuField {
    MenuField::new(id, options.iter().copied().map(Into::into).collect(), index).name(name)
}

impl Workspace {
    fn draft_fields(&self) -> impl Iterator<Item = Field> + '_ {
        let pane = &self.inspector;
        SECTIONS
            .into_iter()
            .filter(
                move |section| {
                    if let Some(tree) = self.composition.as_deref() { section.parts().iter().any(|name| tree.find(name).is_some()) } else { !pane.pane.collapsed() && *section == pane.section }
                },
            )
            .flat_map(|section| section.fields().iter().copied())
            .filter(move |field| match field {
                Family | Size => self.has_part("CellTypography"),
                Ink | Fill => self.has_part("CellColors"),
                Pattern => self.has_part("NumberFormats"),
                SheetName => self.has_part("SheetSettings"),
                RangeName => self.has_part("RangeNames"),
                Width | Height => self.has_part("CellDimensions"),
                Key => self.has_part("SortRows"),
                Criteria => self.has_part("RowFilter"),
                Options => pane.rule == 1,
                Minimum | Maximum => pane.rule == 2,
                Expression | Highlight => pane.rule == 4,
                Replacement => self.option("FindCells", "replace"),
                Title | ChartRange => self.has_part("ChartSettings"),
                Area | Margin => self.has_part("PrintArea"),
                RepeatRows | RepeatCols => self.has_part("PrintHeaders"),
                _ => true,
            })
    }

    // Keep unfinished inputs in the private reload handoff. Ordinary
    // profile preferences and recovery copies contain no inspector text.
    pub(super) fn inspector_draft(&self, cx: &WindowCx) -> Json {
        let i = &self.inspector;
        let mut fields = json!({});
        for field in self.draft_fields().filter(|&field| i.changed(field, cx)) {
            fields[FIELDS[field as usize].0] = Json::String(i.text(field, cx).to_owned());
        }
        json!({"fields":fields,"headers":i.headers,"rule":i.rule,"aggregate":i.aggregate,"kind":i.kind,
            "paper":i.paper,"landscape":i.landscape,"fit":i.fit_width,"lines":i.grid_lines})
    }

    pub(super) fn resume_inspector_draft(&mut self, state: &Json, cx: &mut Cx<Self>) {
        if !state.is_object() {
            return;
        }
        let i = &mut self.inspector;
        let index = |key: &str, prior, limit| state[key].as_u64().and_then(|n| usize::try_from(n).ok()).filter(|&n| n < limit).unwrap_or(prior);
        i.rule = index("rule", i.rule, 5);
        i.aggregate = index("aggregate", i.aggregate, 5);
        i.kind = index("kind", i.kind, 4);
        i.paper = index("paper", i.paper, olo_print::PAPERS.len());
        i.headers = state["headers"].as_bool().unwrap_or(i.headers);
        i.landscape = state["landscape"].as_bool().unwrap_or(i.landscape);
        i.fit_width = state["fit"].as_bool().unwrap_or(i.fit_width);
        i.grid_lines = state["lines"].as_bool().unwrap_or(i.grid_lines);
        for field in self.draft_fields() {
            let slot = field as usize;
            if let Some(text) = state["fields"][FIELDS[slot].0].as_str()
                && text.len() <= 4096
                && text.chars().count() <= 1024
                && !text.chars().any(char::is_control)
            {
                self.inspector.fields[slot].update(cx, |f, cx| {
                    f.clear_secret(cx);
                    f.set_text(text, cx);
                });
            }
        }
    }

    pub(super) fn show_section(&mut self, section: Section, cx: &mut Cx<Self>) {
        if self.inspector.section != section {
            self.inspector.scroll = ScrollHandle::new();
        }
        self.inspector.section = section;
        self.inspector.pane.show_pane();
        self.populate(cx);
        if section == Section::Find {
            let field = &self.inspector.fields[Search as usize];
            field.focus(cx);
            field.update(cx, |f, cx| f.select_all_text(cx));
        }
        cx.invalidate();
    }

    pub(super) fn open_section(&mut self, section: Section, cx: &mut Cx<Self>) {
        if !self.commit(cx) {
            return;
        }
        self.show_section(section, cx);
        self.inspector.mode = section.mode().into();
        cx.emit(self.inspector.mode.clone());
    }

    pub(super) fn hide_section(&mut self, cx: &mut Cx<Self>) {
        self.inspector.pane.set_collapsed(true);
        self.inspector.pane.show_rest();
        self.inspector.mode = if self.formulas { "formulas" } else { "values" }.into();
        cx.emit(self.inspector.mode.clone());
        self.focus.focus(cx);
        cx.invalidate();
    }

    pub(super) fn populate(&mut self, cx: &mut Cx<Self>) {
        let i = &mut self.inspector;
        let composition = self.composition.as_deref();
        if i.pane.collapsed() && composition.is_none() {
            return;
        }
        let sheet = self.document.sheet();
        let at = self.selection.cursor;
        let (a, b) = crate::data::data_range(sheet, self.selection).corners();
        for section in SECTIONS {
            if let Some(tree) = composition {
                if !section.parts().iter().any(|kind| tree.find(kind).is_some()) {
                    continue;
                }
            } else if section != i.section {
                continue;
            }
            match section {
                Section::Format => {
                    let style = sheet.style(at);
                    i.set(Family, style.family, cx);
                    i.set(Size, style.size.to_string(), cx);
                    i.set(Ink, rgb(style.ink), cx);
                    i.set(Fill, rgb(style.fill), cx);
                    i.set(Pattern, style.number, cx);
                }
                Section::Sheet => {
                    i.set(SheetName, sheet.name.clone(), cx);
                    i.set(
                        RangeName,
                        self.document
                            .book
                            .names
                            .iter()
                            .find(|(_, r)| r.sheet == self.document.book.active && r.range.corners() == self.selection.corners())
                            .map(|(n, _)| n.to_owned())
                            .unwrap_or_default(),
                        cx,
                    );
                    i.set(Height, sheet.layout.height(at.row).to_string(), cx);
                    i.set(Width, sheet.layout.width(at.col).to_string(), cx);
                }
                Section::Data => {
                    i.set(Key, column(sheet.layout.filter.as_ref().map_or(a.col, |f| f.col)), cx);
                    if let Some(f) = &sheet.layout.filter {
                        i.set(Criteria, f.expression.clone(), cx);
                    }
                }
                Section::Rules => {
                    if let Some(rule) = sheet.rules.iter().rev().find(|rule| rule.range.contains(at)) {
                        match &rule.kind {
                            RuleKind::Checkbox => i.rule = 0,
                            RuleKind::List(items) => {
                                i.rule = 1;
                                i.set(Options, items.join(", "), cx);
                            }
                            RuleKind::Number { minimum, maximum } => {
                                i.rule = 2;
                                i.set(Minimum, minimum.clone(), cx);
                                i.set(Maximum, maximum.clone(), cx);
                            }
                            RuleKind::Date => i.rule = 3,
                            RuleKind::Condition { expression, color } => {
                                i.rule = 4;
                                i.set(Expression, expression.clone(), cx);
                                i.set(Highlight, rgb(Some(*color)), cx);
                            }
                        }
                    } else if i.text(Highlight, cx).is_empty() {
                        i.set(Highlight, "#FCEDAB".into(), cx);
                    }
                }
                Section::Pivot => {
                    i.set(Group, column(a.col), cx);
                    i.set(Measure, column(b.col), cx);
                }
                Section::Charts => {
                    i.chart = i.chart.min(sheet.charts.len().saturating_sub(1));
                    let current = sheet.charts.get(i.chart);
                    let range = if self.selection.count() == 1 { current.map_or(crate::data::data_range(sheet, self.selection), |c| c.range) } else { self.selection };
                    i.set(ChartRange, range_text(range), cx);
                    if let Some(c) = current {
                        i.kind = c.kind as usize;
                        i.headers = c.headers;
                        i.set(Title, c.title.clone(), cx);
                    } else if i.text(Title, cx).is_empty() {
                        i.set(Title, sheet.name.clone(), cx);
                    }
                }
                Section::Page => {
                    let p = &sheet.page;
                    i.set(Area, p.area.map(range_text).unwrap_or_default(), cx);
                    i.set(Margin, p.margin.to_string(), cx);
                    i.set(RepeatRows, p.repeat_rows.to_string(), cx);
                    i.set(RepeatCols, p.repeat_cols.to_string(), cx);
                    i.paper = olo_print::PAPERS.iter().position(|v| v.pwg == p.paper).unwrap_or_else(|| if olo_print::local_paper() == olo_print::PAPERS[0] { 0 } else { 2 });
                    i.landscape = p.landscape;
                    i.fit_width = p.fit_width;
                    i.grid_lines = p.grid_lines;
                }
                _ => {}
            }
        }
    }

    pub(super) fn inspector_view(&self, part: &Part, width: f32, trailing: bool, cx: &mut Cx<Self>) -> Element {
        let i = &self.inspector;
        let sheet = self.document.sheet();
        let mut title = div().flex_1().min_w_0().h(px(m::CONTROL_HEIGHT));
        if (part.find("ChartPreview").is_some() || part.find("ChartSettings").is_some()) && !sheet.charts.is_empty() {
            let labels = sheet.charts.iter().enumerate().map(|(index, c)| if c.title.is_empty() { olo_kit::tr!("Chart {}", index + 1).into() } else { c.title.clone().into() }).collect();
            title = title.child(MenuField::new("tables-charts", labels, i.chart.min(sheet.charts.len() - 1)).name("Chart").width(width - m::SPACING - m::TIGHT - 64.).on_change(cx.listener(
                |v, &n, cx| {
                    v.inspector.chart = n;
                    v.populate(cx);
                    v.recalculate(cx);
                },
            )));
        } else {
            let name = part.string("name");
            let text = if name.is_empty() { heading(TITLES[i.section as usize]) } else { heading(name.to_owned()) };
            title = title.child(text.height(m::CONTROL_HEIGHT).cut(true));
        }
        let top = row().child(title).child(Button::new(if i.pane.alone() { "Back" } else { "Hide" }).min_width(64.).on_click(cx.listener(|v, _, cx| v.hide_section(cx))));
        let menu_width = width - m::SPACING - m::TIGHT - olo_kit::widgets::SCROLL_BAR;
        let panel = div().h_full().w(px(width)).min_h_0().flex().flex_col().flex_shrink_0().gap(px(m::SPACING)).child(top);
        let panel = if trailing { panel.pl(px(m::SPACING)) } else { panel.pr(px(m::SPACING)) };
        if part.children.len() == 1 && part.children[0].kind == "SheetHistory" {
            return if let Some(item) = self.render_part(&part.children[0], width - m::SPACING, cx) { panel.child(item) } else { panel };
        }
        let mut body = stack().pr(px(m::TIGHT));
        for node in &part.children {
            if let Some(item) = self.render_part(node, menu_width, cx) {
                body = body.child(item);
            }
        }
        let mut viewport = div().min_h_0().flex_1().w_full();
        if part.find("ChartPreview").is_some() {
            viewport = viewport.on_bounds_changed(cx.listener(|v, area: &olo_kit::Bounds<olo_kit::Pixels>, cx| {
                let height = f32::from(area.size.height);
                if height > 0. && v.inspector.chart_room != height {
                    v.inspector.chart_room = height;
                    cx.invalidate();
                }
            }));
        }
        panel.child(viewport.child(ScrollView::new(&i.scroll).border(false).auto_hide(true).child(body)))
    }

    pub(super) fn property_part(&self, node: &Part, width: f32, cx: &Cx<Self>) -> Option<Element> {
        let i = &self.inspector;
        let section = SECTIONS.into_iter().find(|s| s.parts().contains(&node.kind.as_str()))?;
        let fields = section.fields();
        let labels: Vec<_> = fields.iter().map(|&k| FIELDS[k as usize].0).collect();
        let divider = olo_kit::widgets::divider_for(&labels).max(76.);
        let field = |k: Field| TextControl::new(cx, &i.fields[k as usize]).label(FIELDS[k as usize].0).divider(divider);
        let headers = || {
            CheckBox::new("Header row", i.headers).on_toggle(cx.listener(|v, _, cx| {
                v.inspector.headers = !v.inspector.headers;
                cx.invalidate();
            }))
        };
        let menu_width = width.max(40.);
        let mut body = stack();
        Some(match node.kind.as_str() {
            "CellTypography" => body.child(field(Family)).child(field(Size)),
            "CellColors" => body.child(field(Ink)).child(field(Fill)),
            "NumberFormats" => body.child(heading("Number format")).child(field(Pattern)),
            "SheetSettings" => body.child(field(SheetName)),
            "RangeNames" => {
                body = body.child(heading("Named ranges")).child(field(RangeName));
                if !self.document.book.names.is_empty() {
                    let names: Vec<_> = self.document.book.names.keys().cloned().collect();
                    let labels = names.iter().cloned().map(Into::into).collect();
                    let selected = names.iter().position(|n| n == i.text(RangeName, cx)).unwrap_or(0);
                    body = body.child(MenuField::new("tables-names", labels, selected).name("Go to Range").notify_reselect(true).on_change(cx.listener(move |v, &n, cx| {
                        if let Some(r) = v.document.book.names.get(&names[n]).copied() {
                            v.switch_sheet(r.sheet, cx);
                            v.select(r.range, cx);
                        }
                    })));
                }
                body
            }
            "CellDimensions" => body.child(heading("Cell size")).child(field(Width)).child(field(Height)),
            "SortRows" => body.child(field(Key)).child(headers()),
            "RowFilter" => body.child(heading("Filter rows")).child(field(Criteria)),
            "CellValidation" => {
                body = body.child(menu("tables-rule", "Rule", &["Checkbox", "Dropdown List", "Number", "Date", "Conditional Color"], i.rule).width(menu_width).on_change(cx.listener(|v, &n, cx| {
                    v.inspector.rule = n;
                    cx.invalidate();
                })));
                body = match i.rule {
                    1 => body.child(field(Options)),
                    2 => body.child(field(Minimum)).child(field(Maximum)),
                    4 => body.child(field(Expression)).child(field(Highlight)),
                    _ => body,
                };
                body
            }
            "FindCells" => {
                body = body.child(field(Search));
                if node.props.get("replace").and_then(|v| v.as_bool()).unwrap_or(true) {
                    body = body.child(field(Replacement));
                }
                body
            }
            "PivotFields" => body.child(field(Group)).child(field(Across)).child(field(Measure)).child(
                menu("tables-aggregate", "Summarize by", &["Sum", "Count", "Average", "Minimum", "Maximum"], i.aggregate).on_change(cx.listener(|v, &n, cx| {
                    v.inspector.aggregate = n;
                    cx.invalidate();
                })),
            ),
            "ChartPreview" => self.plot.as_ref()?.view(width, i.chart_room),
            "ChartSettings" => body
                .child(field(Title))
                .child(field(ChartRange))
                .child(menu("tables-chart-kind", "Chart Type", &["Line", "Bar", "Pie", "Scatter"], i.kind).on_change(cx.listener(|v, &n, cx| {
                    v.inspector.kind = n;
                    cx.invalidate();
                })))
                .child(headers()),
            "PrintArea" => {
                let labels = olo_print::PAPERS.map(|p| p.label);
                body.child(menu("tables-paper", "Paper", &labels, i.paper).on_change(cx.listener(|v, &n, cx| {
                    v.inspector.paper = n;
                    cx.invalidate();
                })))
                .child(field(Area))
                .child(field(Margin))
                .child(CheckBox::new("Landscape", i.landscape).on_toggle(cx.listener(|v, _, cx| {
                    v.inspector.landscape = !v.inspector.landscape;
                    cx.invalidate();
                })))
            }
            "PrintHeaders" => body
                .child(field(RepeatRows))
                .child(field(RepeatCols))
                .child(CheckBox::new("Fit to width", i.fit_width).on_toggle(cx.listener(|v, _, cx| {
                    v.inspector.fit_width = !v.inspector.fit_width;
                    cx.invalidate();
                })))
                .child(CheckBox::new("Grid lines", i.grid_lines).on_toggle(cx.listener(|v, _, cx| {
                    v.inspector.grid_lines = !v.inspector.grid_lines;
                    cx.invalidate();
                }))),
            "SheetHistory" => {
                i.list.select_row(self.document.cursor);
                let list = ColumnListView::new(cx, "sheet-history", &i.list, vec![Column::new("History", (width - 20.).max(40.)).no_sort()], self.document.steps.len() + 1, |v, c, g| {
                    let label = c.row.checked_sub(1).and_then(|n| v.document.steps.get(n)).map(String::as_str).unwrap_or("Start");
                    c.text(g, words::of_text(label));
                })
                .no_header()
                .row_key(|v, row| olo_kit::style::key((v.document.revision(), row)))
                .on_select(cx.listener(|v, _, cx| {
                    if let Some(index) = v.inspector.list.selected_row() {
                        v.history_jump(index, cx);
                    }
                }));
                div().w_full().min_h_0().flex_1().child(list)
            }
            _ => return None,
        })
    }

    pub(super) fn import_view(&self, source: &import::Source, cx: &Cx<Self>) -> Element {
        let width = f32::from(self.room.width);
        let height = f32::from(self.room.height);
        let mut controls = row()
            .child(menu("tables-delimiter", "Delimiter", &import::DELIMITERS, source.delimiter).enabled(!self.locked()).on_change(cx.listener(|v, &n, cx| {
                if !v.locked()
                    && let Some(mut s) = v.importing.clone()
                {
                    s.delimiter = n;
                    v.preview_text(s, cx);
                }
            })))
            .child(menu("tables-encoding", "Encoding", &import::ENCODINGS, source.encoding).enabled(!self.locked()).on_change(cx.listener(|v, &n, cx| {
                if !v.locked()
                    && let Some(mut s) = v.importing.clone()
                {
                    s.encoding = n;
                    v.preview_text(s, cx);
                }
            })))
            .child(CheckBox::new("Header row", source.headers).enabled(!self.locked()).on_toggle(cx.listener(|v, _, cx| {
                if let Some(s) = &mut v.importing {
                    s.headers = !s.headers;
                    cx.invalidate();
                }
            })));
        if !source.types.is_empty() {
            let labels = (0..source.types.len()).map(|n| column(n).into()).collect();
            let pair = div().flex().items_center().flex_shrink_0().gap(px(m::TIGHT));
            let cols = MenuField::new("tables-import-col", labels, source.column).name("Column");
            let cols = if width >= 700. { cols.label("Column") } else { cols };
            controls = controls.child(
                pair.child(cols.enabled(!self.locked()).on_change(cx.listener(|v, &n, cx| {
                    if let Some(s) = &mut v.importing {
                        s.column = n;
                        cx.invalidate();
                    }
                })))
                .child(menu("tables-type", "Column Type", &import::TYPES, source.types[source.column]).enabled(!self.locked()).on_change(cx.listener(|v, &n, cx| {
                    if let Some(s) = &mut v.importing {
                        s.types[s.column] = n;
                        cx.invalidate();
                    }
                }))),
            );
        }
        let mut content = div().flex_1().min_h_0().flex().flex_col().gap(px(m::TIGHT));
        if height >= 220. {
            content = content.child(heading("Import Text").height(m::CONTROL_HEIGHT));
        }
        content = content.child(controls);
        if let Some(problem) = &source.problem {
            content = content.child(div().min_h_0().flex_1().child(StringView::new(words::of_text(problem)).cut(true)));
        } else if !source.types.is_empty() {
            let usable = (width - olo_kit::widgets::SCROLL_BAR - 4.).max(120.);
            let count = source.types.len().min((usable / 140.).floor().max(1.) as usize);
            let first = source.column.min(source.types.len() - count);
            let mut columns = Vec::with_capacity(count);
            for col in first..first + count {
                let title = if source.headers { source.example.first().and_then(|row| row.get(col)).filter(|s| !s.is_empty()).cloned().unwrap_or_else(|| column(col)) } else { column(col) };
                let kind = source.types[col];
                let label = format!("{} · {}", title, words::tr(import::TYPES[kind]));
                let numeric = kind == 2 || kind == 3;
                let col = Column::new(label, (usable / count as f32).floor()).no_sort();
                columns.push(if numeric { col.right() } else { col });
            }
            let offset = usize::from(source.headers);
            let rows = source.example.len().saturating_sub(offset);
            let list = ColumnListView::new(cx, "tables-preview", &self.inspector.preview, columns, rows, move |v, cell, g| {
                if let Some(value) = v.importing.as_ref().and_then(|s| s.example.get(cell.row + offset)).and_then(|r| r.get(cell.column + first)) {
                    cell.text(g, olo_kit::style::one_line(value).into_owned());
                }
            });
            content = content.child(div().min_h_0().flex_1().child(list));
        } else {
            content = content.child(div().flex_1().min_h_0());
        }
        content.child(
            row()
                .child(div().flex_1().min_w_0())
                .child(Button::new("Cancel").enabled(!self.locked()).on_click(cx.listener(|v, _, cx| {
                    v.importing = None;
                    v.focus.focus(cx);
                    cx.invalidate();
                })))
                .child(Button::new("Add Sheet").default(true).enabled(!self.locked() && source.problem.is_none() && !source.types.is_empty()).on_click(cx.listener(|v, _, cx| v.import_text(cx)))),
        )
    }
}
