//! Native layout for otalk's semantic containers. The kit measures text
//! with the same font it draws. Pane roles and available space decide the
//! arrangement. Children keep their source keys through every reflow.

mod groups;

use super::*;
use olo_kit::{
    Bounds, FontWeight, Pixels,
    widgets::{button_width, button_width_of, check_box_width},
};

#[derive(Default, Clone, Copy)]
pub(super) enum Density {
    #[default]
    Automatic,
    Compact,
    Regular,
    Relaxed,
}

impl Density {
    fn for_node(self, n: &Node) -> Self {
        match n.string("density") {
            "compact" => Density::Compact,
            "regular" => Density::Regular,
            "relaxed" => Density::Relaxed,
            _ => self,
        }
    }

    fn gap(self) -> f32 {
        match self {
            Self::Compact => m::STACK,
            Self::Automatic | Self::Regular => m::SPACING,
            Self::Relaxed => m::WINDOW_INSET,
        }
    }

    fn inset(self) -> f32 {
        match self {
            Self::Automatic | Self::Compact | Self::Regular => m::WINDOW_INSET,
            Self::Relaxed => m::SECTION,
        }
    }
}

#[derive(Clone, Copy, Default)]
struct Labels {
    width: f32,
    above: bool,
}

#[derive(Default)]
struct Columns {
    subjects: bool,
    marks: bool,
    day_label: f32,
    lead: f32,
    values: Vec<f32>,
}

#[derive(Clone, Copy, PartialEq)]
pub(super) struct Room {
    width: f32,
    pub(super) height: Option<f32>,
}

fn fits_row(row: &Node) -> bool {
    let line = |n: &Node| matches!(n.kind.as_str(), "Text" | "Check" | "Switch" | "Space") && n.usize("lines") <= 1 && n.font_size() <= style::PLAIN_SIZE && automatic(n);
    line(row) || (row.kind == "ListItem" && automatic(row) && children(row).all(line))
}

struct ItemLines {
    font: f32,
    pitch: f32,
    caption: bool,
}

// Keep the existing gutters for forms, controls and explicitly laid out
// rows. A text row can carry an inline value or a caption under its name.
fn item_lines(row: &Node) -> Option<ItemLines> {
    let constrained = |n: &Node| {
        n.props.keys().any(|key| {
            key.ends_with("height")
                || key.ends_with("width")
                || key.starts_with("pad")
                || key.starts_with("margin")
                || matches!(key.as_str(), "shrink" | "border" | "density" | "gap" | "align" | "justify" | "subject")
        })
    };
    let text = |n: &Node| n.kind == "Text" && n.usize("lines") <= 1 && n.number("grow").is_none() && !constrained(n);
    if row.kind != "ListItem" || !(row.callbacks.contains_key("press") || row.callbacks.contains_key("double_press") || row.flag("inactive_row")) || row.number("grow").is_some() || constrained(row) {
        return None;
    }
    let mut cells = children(row);
    let first = cells.next()?;
    let stacked = first.kind == "Column";
    let (title, caption) = if stacked {
        if constrained(first) || first.number("grow").unwrap_or_default() <= 0. || first.flag("scroll") || first.flag("scroll_x") || first.flag("wrap") {
            return None;
        }
        let mut lines = children(first);
        let title = lines.next()?;
        let note = lines.next();
        if lines.next().is_some() || note.is_some_and(|n| !text(n) || n.string("style") != "caption") {
            return None;
        }
        (title, note)
    } else {
        (first, None)
    };
    if !text(title) {
        return None;
    }
    let mut font = font_size(title);
    for cell in cells {
        if !text(cell) || (stacked && !numeric(cell)) {
            return None;
        }
        font = font.max(font_size(cell));
    }
    let largest = caption.map_or(font, |n| font.max(font_size(n)));
    Some(ItemLines { font, pitch: style::line_row(largest.max(style::PLAIN_SIZE)), caption: caption.is_some() })
}

#[derive(Clone, Copy, Default)]
pub(super) struct Flow<'a> {
    pub(super) width: f32,
    viewport: (f32, f32),
    window_panel: bool,
    density: Density,
    labels: Option<Labels>,
    columns: Option<&'a Columns>,
    empty_height: Option<f32>,
    pub(super) limit: Option<f32>,
    pub(super) button_min: Option<f32>,
    pub(super) command_gap: Option<f32>,
    pub(super) shorten: bool,
    pub(super) small_button: bool,
    pub(super) flexible: bool,
    pub(super) right: bool,
    pub(super) center: bool,
    pub(super) heading: bool,
    pub(super) list_row: bool,
    pub(super) action_row: bool,
    pub(super) row_label: bool,
    pub(super) headline: bool,
    pub(super) featured: bool,
    pub(super) beside_plain: bool,
    column_heading: bool,
    grouped: bool,
    pub(super) solo: bool,
    pub(super) document: bool,
    pub(super) problem: bool,
    pub(super) month_space: Option<f32>,
    pub(super) pane_end: bool,
    pub(super) meter: bool,
    meter_row_gap: Option<f32>,
    pub(super) keypad: bool,
    pub(super) math_keypad: bool,
    pub(super) line_height: Option<f32>,
    pub(super) item_font: Option<f32>,
    pub(super) wrap: bool,
    stacked: bool,
    form_slot: bool,
    form_scroll: Option<&'a str>,
}

impl Flow<'_> {
    pub(super) fn shallow(&self) -> bool {
        self.viewport.1 < Controls::SHALLOW_HEIGHT
    }

    pub(super) fn short(&self) -> bool {
        self.viewport.1 < 340.
    }

    pub(super) fn compact_plane(&self) -> bool {
        // A narrow row needs room for the meter beside the channel
        // controls even when the window is tall.
        self.short() || self.meter_row_gap.is_some() && self.viewport.0 < 440.
    }

    pub(super) fn show_illustration(&self) -> bool {
        self.viewport.1 >= 180.
    }

    pub(super) fn root(viewport: (f32, f32), single: bool) -> Self {
        Self { width: viewport.0, viewport, window_panel: single, ..Default::default() }
    }

    pub(super) fn unstyled(self) -> Self {
        // A title and caption in a plain Column still share the row's pitch.
        Self { width: self.width, viewport: self.viewport, line_height: self.line_height, item_font: self.item_font, action_row: self.action_row, ..Default::default() }
    }

    pub(super) fn stack(self, parent: &Node) -> Self {
        let mut flow = self.unstyled();
        if parent.kind == "Row" && !parent.flag("wrap") {
            // A column with two controls sets both row centers for a
            // neighboring meter. Use its actual gap, including zero.
            flow.meter_row_gap = children(parent).find_map(|column| {
                if column.kind != "Column" || column.number("pad").is_some() || column.flag("wrap") {
                    return None;
                }
                let mut rows = children(column);
                let standard = |c: &Node| matches!(c.kind.as_str(), "Field" | "Button" | "Choices" | "Stepper") && control_height(c).is_none();
                (standard(rows.next()?) && standard(rows.next()?) && rows.next().is_none()).then(|| column.number("gap").unwrap_or_default())
            });
        }
        flow
    }

    fn inside(self, width: f32) -> Self {
        Self { width, density: self.density, labels: self.labels, stacked: self.stacked, month_space: self.month_space, ..self.unstyled() }
    }
}

pub(super) fn bold(n: &Node) -> bool {
    n.flag("emphasis") || n.number("weight").is_some_and(|w| w >= 600.) || matches!(n.string("style"), "heading" | "title" | "figure")
}

pub(super) fn numeric(n: &Node) -> bool {
    n.flag("digits") || n.string("style") == "figure"
}

pub(super) fn font_size(n: &Node) -> f32 {
    let size = match n.string("style") {
        "caption" => style::SMALL_SIZE,
        "title" => style::LEAD_SIZE,
        _ => style::PLAIN_SIZE,
    };
    n.number("size").unwrap_or(size).clamp(style::SMALL_SIZE, 96.)
}

fn words(label: &str, size: f32, bold: bool, mono: bool) -> f32 {
    let weight = if bold { FontWeight::BOLD } else { FontWeight::NORMAL };
    let font = if mono { style::mono_font(weight) } else { style::ui_font(weight) };
    f32::from(style::text_width(label.to_owned(), size, font)).ceil()
}

pub(super) fn fits_subject(n: &Node, width: f32, icon: f32, size: f32) -> bool {
    words(n.string("content"), size, bold(n), numeric(n)) + icon + m::SPACING <= width
}

pub(super) fn search_field(n: &Node) -> bool {
    n.kind == "Field" && n.flag("search") && !n.flag("many_lines") && !n.flag("secret")
}

fn search_width(gap: f32) -> f32 {
    m::BUTTON_MIN_WIDTH + gap + button_width("Clear", false)
}

fn natural(n: &Node) -> f32 {
    n.number("width").unwrap_or_else(|| match n.kind.as_str() {
        "CommandMenu" => button_width_of(n.string("label").to_owned(), false) + m::CONTROL_PAD,
        "ThemeTool" => button_width(olo_rex::preferences::ThemeEdit::label(n.string("operation")).unwrap_or("Unavailable"), false),
        "ColorPicker" if n.flag("plane") => colors::side(false),
        "ColorPicker" => colors::natural_width(),
        "TerminalTool" | "RexSessionTool" | "RexHostTool" | "RexSetupTool" => button_width(platform::terminal_title(n), false),
        "ScreenRecording" | "CopyScreenshot" | "TakeScreenshot" | "SaveScreenshot" => olo_screenshot::CaptureParts::button_width(&n.kind, false).unwrap_or(m::BUTTON_MIN_WIDTH),
        "Button" => button_width_of(if n.string("label").is_empty() { n.label() } else { n.string("label") }.to_owned(), false),
        "Check" | "Switch" => check_box_width(n.string("label")),
        // Reserve the widest menu option before fitting neighboring segments.
        "Choices" if n.string("presentation") == "menu" => components::menu_width(n),
        "Stepper" => stepper::width(n),
        "DatePicker" => date_picker::width(),
        "Icon" => n.number("size").unwrap_or(m::LABEL_ROW),
        "Field" if search_field(n) => search_width(m::SPACING),
        "Field" | "Slider" | "Bar" => m::BUTTON_MIN_WIDTH,
        "Space" => 0.,
        _ => words(n.string("content"), font_size(n), bold(n), n.flag("mono") || numeric(n)),
    })
}

// Keep the app's order when four capture buttons wrap. Size each
// column for its longer translation and leave room for pixel rounding.
fn capture_columns(row: &Node, width: f32, gap: f32) -> Option<[f32; 2]> {
    let mut items = children(row);
    let mut next = || olo_screenshot::CaptureParts::button_width(&items.next()?.kind, true);
    let [a, b, c, d] = [next()?, next()?, next()?, next()?];
    if items.next().is_some() || a + b + c + d + 3. * gap <= width {
        return None;
    }
    let available = (width - gap - 1.).floor();
    let left = a.max(c);
    let right = b.max(d);
    if left + right > available {
        return None;
    }
    let first = (available / 2.).floor().clamp(left, available - right);
    Some([first, available - first])
}

fn toolbar_items(row: &Node, scale: f32) -> impl Iterator<Item = (&Node, Option<f32>)> {
    let mut items = children(row).peekable();
    std::iter::from_fn(move || {
        let n = items.next()?;
        // CheckBox snaps the mark and label separately. Reserve whole
        // pixels at a neighbour or row edge. A flexible spacer absorbs
        // the rounding itself and keeps the gap between groups intact.
        let width = if scale.fract() != 0.
            && matches!(n.kind.as_str(), "Check" | "Switch")
            && !components::explicit_width(n)
            && !items.peek().is_some_and(|c| c.kind == "Space" && c.props.is_empty() && c.callbacks.is_empty())
        {
            let mark = m::MARK_SIZE + m::MARK_GAP;
            Some(((mark * scale).round() + ((natural(n) - mark) * scale).ceil()) / scale)
        } else {
            None
        };
        Some((n, width))
    })
}

// The first flexible label takes the remaining width. Only adjust
// gaps in automatic rows where every child has a known width.
fn automatic_heading(row: &Node) -> bool {
    if components::explicit_width(row) || row.props.contains_key("gap") {
        return false;
    }
    let first = children(row).find(|c| c.kind == "Text" && !numeric(c));
    first.is_some_and(|c| c.string("style") == "heading")
        && children(row).all(|c| {
            !components::explicit_width(c)
                && !c.props.contains_key("size")
                && components::inset(c) == 0.
                && match c.kind.as_str() {
                    "Button" => matches!(c.string("kind"), "" | "plain"),
                    "Text" => c.string("style") != "figure" && c.usize("lines") <= 1,
                    "Choices" => true,
                    _ => false,
                }
        })
}

fn bare_control(n: &Node) -> bool {
    !n.flag("away") && !components::explicit_width(n) && components::inset(n) == 0. && components::margins(n, 0.) == (0., 0.)
}

fn named_choice(n: &Node) -> bool {
    n.kind == "Choices" && !n.string("name").is_empty() && bare_control(n)
}

fn choice_caption(label: &Node, field: &Node) -> bool {
    label.kind == "Text"
        && named_choice(field)
        && (label.string("align") == "end" || label.string("content") == field.string("name"))
        && bare_control(label)
        && line_control(label)
        && !bold(label)
        && label.callbacks.is_empty()
}

// A caption repeated as the menu's accessible name belongs to that
// field. A toolbar title still pushes the controls to the far edge.
fn menu_pairs(row: &Node) -> bool {
    !row.children.is_empty()
        && row.string("subject").is_empty()
        && !row.props.contains_key("gap")
        && row.children.chunks(2).all(|pair| {
            let [label, field] = pair else { return false };
            field.string("presentation") == "menu" && field.string("name") == label.string("content") && choice_caption(label, field)
        })
}

// A plain label that fits its automatic minimum belongs with the
// stepper. Keep the unit after it at its natural width as well.
fn stepper_label(row: &Node) -> bool {
    let mut items = children(row);
    let Some(label) = items.next() else { return false };
    label.kind == "Text"
        && items.next().is_some_and(|n| n.kind == "Stepper" && !components::explicit_width(n))
        && !components::explicit_width(label)
        && !bold(label)
        && !numeric(label)
        && label.string("role").is_empty()
        && label.callbacks.is_empty()
        && label.usize("lines") <= 1
        && natural(label) <= m::BUTTON_MIN_WIDTH
}

// An unstyled line of push buttons in a panel uses the panel gap.
// Leave grouped buttons, custom layouts and explicit zero gaps alone.
fn button_gap(row: &Node, width: f32, gap: f32) -> Option<f32> {
    let label = |key: &str| matches!(key, "id" | "key" | "name" | "role" | "tip" | "disabled");
    if row.kind != "Row" || row.children.len() < 2 || !row.callbacks.is_empty() || !row.props.keys().all(|k| label(k)) {
        return None;
    }
    let mut room = width;
    for button in &row.children {
        if button.kind != "Button" || !matches!(button.string("kind"), "" | "plain" | "main") || !button.props.keys().all(|k| label(k) || matches!(k.as_str(), "label" | "kind" | "short")) {
            return None;
        }
        room -= natural(button);
        if button.string("kind") == "main" {
            room -= 2. * olo_kit::widgets::DEFAULT_RING;
        }
    }
    let space = room / (row.children.len() - 1) as f32;
    (space >= m::TIGHT).then(|| if space >= gap { gap } else { m::TIGHT })
}

fn children(n: &Node) -> impl DoubleEndedIterator<Item = &Node> {
    n.children.iter().filter(|c| !matches!(c.kind.as_str(), "Title" | "WindowStyle" | "Commands") && !c.flag("away"))
}

fn command_button(n: &Node) -> bool {
    matches!(n.kind.as_str(), "Button" | "TerminalTool" | "RexHostTool" | "RexSessionTool" | "RexSetupTool")
}

// Keep a figure and its actions together when a layer adds a button
// inside the bar or on its own line. Respect explicitly arranged groups.
fn figure_panel(n: &Node) -> bool {
    let mut items = children(n);
    if !items.next().is_some_and(|c| c.kind == "Text" && c.string("style") == "figure" && c.string("align").is_empty()) {
        return false;
    }
    let action = |c: &Node| command_button(c) || matches!(c.kind.as_str(), "CommandMenu" | "ThemeTool");
    let mut bar = false;
    for item in items {
        if item.kind == "ActionBar" && item.string("position").is_empty() {
            let count = children(item).count();
            if count == 0 || count > 1 && !children(item).all(action) {
                return false;
            }
            bar = true;
        } else if !action(item) {
            return false;
        }
    }
    bar
}

pub(super) fn preview_form(n: &Node) -> Option<&Node> {
    if n.kind == "Split" && children(n).count() == 2 && children(n).any(|c| matches!(c.kind.as_str(), "Preview" | "CapturePreview")) { children(n).find(|c| c.kind == "Form") } else { None }
}

pub(super) fn selected_item(list: &Node) -> Option<usize> {
    children(list).position(|c| c.kind == "ListItem" && c.flag("selected"))
}

// A bar followed by one line of status describes a single measurement.
// Keep each source key and the readable value in the native tree.
fn meter_parts(n: &Node) -> Option<(&Node, &Node, Option<&Node>)> {
    if !matches!(n.kind.as_str(), "Toolbar" | "Progress") {
        return None;
    }
    let mut parts = children(n);
    let (bar, value, action) = (parts.next()?, parts.next()?, parts.next());
    if !matches!(bar.kind.as_str(), "Bar" | "Slider") || value.kind != "Text" || value.usize("lines") > 1 || value.font_size() > style::PLAIN_SIZE || parts.next().is_some() {
        return None;
    }
    if action.is_some_and(|c| c.kind != "Button") {
        return None;
    }
    for part in [bar, value] {
        if !automatic(part) || part.props.keys().any(|key| key.ends_with("width") || key.starts_with("pad") || key.starts_with("margin")) {
            return None;
        }
    }
    Some((bar, value, action))
}

fn label_width(n: &Node) -> f32 {
    words(n.string("label"), style::PLAIN_SIZE, false, false)
}

fn label_plan(n: &Node, width: f32, tight: bool) -> Labels {
    let mut largest = 0f32;
    let mut scan = |field: &Node| {
        if matches!(field.kind.as_str(), "Labeled" | "Property") {
            largest = largest.max(label_width(field));
        }
    };
    scan(n);
    for child in children(n) {
        if child.kind == "FieldRow" {
            children(child).for_each(&mut scan);
        } else {
            scan(child);
        }
    }
    // Even a requested side label moves above the field instead of
    // squeezing a control to nothing in a narrow pane.
    let properties = n.kind == "Property" || (n.kind == "Form" && children(n).all(|c| c.kind == "Property"));
    let minimum = if tight || properties || n.string("labels") == "beside" { 1.5 } else { 3. } * m::BUTTON_MIN_WIDTH;
    // A quarter-step scale puts every fourth point on a whole device
    // pixel. Text fields and menu fields share that column edge.
    let column = (if tight || properties { largest } else { largest.max(4. * m::CONTROL_HEIGHT) } / 4.).ceil() * 4.;
    let above = n.string("labels") == "above" || column + m::SPACING + minimum > width || column > 2. * m::BUTTON_MIN_WIDTH;
    Labels { width: column, above }
}

fn stepped_list(n: &Node) -> bool {
    children(n).any(|item| item.kind == "ListItem" && children(item).any(|part| part.kind == "Stepper"))
}

pub(super) fn control_form(n: &Node) -> bool {
    // A form beside a preview owns its scroller directly.
    if n.kind == "Form" {
        return children(n).all(|r| matches!(r.kind.as_str(), "Check" | "Switch" | "Line" | "Labeled" | "FieldRow" | "Property" | "Help" | "Problem") || meter_parts(r).is_some());
    }
    // Direct Labeled rows keep the list frame but use the same focus stops.
    n.kind == "ItemList"
        && form_list_with(n, |item| matches!(item.kind.as_str(), "Form" | "Labeled"))
        && children(n).filter(|c| c.kind == "Form").flat_map(children).all(|r| matches!(r.kind.as_str(), "FieldRow" | "Labeled" | "Property") || meter_parts(r).is_some())
}

pub(super) fn form_rows(n: &Node) -> impl Iterator<Item = &Node> {
    children(n)
        .filter(|c| c.kind != "Line")
        .flat_map(|c| if c.kind == "Form" { c.children.as_slice() } else { std::slice::from_ref(c) })
        .filter(|c| !matches!(c.kind.as_str(), "Title" | "WindowStyle" | "Commands") && !c.flag("away"))
}

fn form_list(n: &Node) -> bool {
    form_list_with(n, |item| item.kind == "Form")
}

fn form_list_with(n: &Node, row: impl Fn(&Node) -> bool) -> bool {
    children(n).any(&row) && children(n).all(|item| (row(item) || matches!(item.kind.as_str(), "Help" | "Problem" | "ListItem")) && item.callbacks.is_empty() && !item.flag("inactive_row"))
}

// A text row fills the well, including its selection mark.
fn text_list(n: &Node) -> bool {
    !n.props.contains_key("density")
        && children(n)
            .filter(|item| item.kind == "ListItem")
            .all(|item| !item.flag("lead") && item.string("identity").is_empty() && item.string("state").is_empty() && item.string("subject").is_empty())
}

fn heading_row(list: &Node) -> Option<&Node> {
    let mut rows = children(list).filter(|item| item.kind == "ListItem");
    let first = rows.next()?;
    // A section title can precede the first row with a value.
    std::iter::once(first).chain(rows).find(|row| children(row).next_back().is_some_and(numeric)).or(Some(first))
}

fn columns(n: &Node, room: f32) -> Columns {
    let mut result = Columns::default();
    let mut previous = None;
    for item in children(n).filter(|c| c.kind == "ListItem") {
        if let Some(icon) = art::subject(item.string("subject")) {
            result.subjects |= previous.is_some_and(|last| last != icon);
            previous = Some(icon);
        }
        result.marks |= !item.string("identity").is_empty() || !item.string("state").is_empty();
        if let Some(label) = children(item).next()
            && label.kind == "Text"
            && children(item).nth(1).is_some_and(|track| track.kind == "DayTrack")
        {
            // A rounded right edge can push the longest word a device
            // pixel left at fractional scales. Allow for both snapped edges.
            result.day_label = result.day_label.max(natural(label) + 1.);
        }
        if item.flag("lead")
            && let Some(first) = children(item).next()
        {
            result.lead = result.lead.max(natural(first).min(room * 0.32));
        }
        for (i, field) in children(item).rev().take_while(|c| numeric(c)).enumerate() {
            if i == result.values.len() {
                result.values.push(0.);
            }
            // At fractional scales snapping both edges of a column can
            // leave a four-digit year a fraction of a point too narrow.
            let width = field.number("width").unwrap_or_else(|| natural(field) + 1.);
            result.values[i] = result.values[i].max(width);
        }
    }
    result
}

fn stretch(mut item: Element, portion: f32) -> Element {
    item = item.flex_1().min_h_0().min_w_0();
    item.style().flex_grow = Some(portion);
    item
}

fn fills(n: &Node) -> bool {
    matches!(
        n.kind.as_str(),
        "Playfield"
            | "VolumePicker"
            | "UsageMap"
            | "FolderView"
            | "ActivityBrowser"
            | "FolderModel"
            | "MonitorModel"
            | "DisplayModel"
            | "VaultModel"
            | "UsageModel"
            | "RemoteDisplay"
            | "TerminalLayout"
            | "CapturePreview"
            | "Editor"
            | "ItemList"
            | "Breakdown"
            | "ToggleMatrix"
            | "Preview"
            | "Keypad"
            | "Split"
            | "Rows"
            | "Table"
            | "DataTable"
            | "Workspace"
    ) || platform::document(&n.kind)
        || n.flag("many_lines")
        || (n.kind == "Panel" && children(n).any(|c| c.kind == "Space" || c.number("grow").is_some_and(|g| g > 0.) || automatic(c) && fills(c)))
        || ((matches!(n.kind.as_str(), "Pane" | "Form" | "Section") || (matches!(n.kind.as_str(), "Row" | "Column") && !scrolls(n))) && children(n).any(|c| automatic(c) && fills(c)))
}

// A custom group has no intrinsic height when all its children use the
// remaining space. Pass that request up to the surrounding stack.
pub(super) fn fill_stack(n: &Node, row: bool) -> bool {
    automatic(n) && (!row || (n.number("width").is_none() && n.number("fill_width").is_none())) && fills(n)
}

fn automatic(n: &Node) -> bool {
    n.number("grow").is_none() && control_height(n).is_none() && n.number("fill_height").is_none()
}

// An etched line bisects the gutter. Its two strokes meet on a device
// pixel at fractional scale, like the horizontal kit separator.
fn divider() -> Element {
    canvas(|g, b| {
        let p = theme::palette();
        let x = style::snap_coord(g, b.center().x);
        style::vline_left_of(g, x, b.top(), b.bottom(), style::shade(&p, p.panel_background, 1.2));
        style::vline(g, x, b.top(), b.bottom(), style::c(p.shine));
    })
    .paint_key(1)
    .w(px(m::SECTION))
    .flex_shrink_0()
}

// Reading order comes from the app. The task determines the default
// share of space. A secondary pane with only a prompt uses its natural
// height when stacked, leaving the editor the rest.
fn panes<'a>(n: &Node, outer: f32, flow: Flow<'a>, mut draw: impl FnMut(&Node, bool, Flow<'a>) -> Element) -> Element {
    let visible = n.visible_children(flow.viewport.0, flow.viewport.1);
    let inspector = n.native_inspector();
    let members = || visible.clone().filter(|c| c.kind == "Pane");
    let count = members().count();
    let room = (flow.width - (count.saturating_sub(1) as f32) * m::SECTION).max(1.);
    let across = count > 1 && room >= 3. * m::BUTTON_MIN_WIDTH * count as f32 && outer >= 720.;
    let is_inspector = |pane: &Node| inspector.is_some_and(|side| std::ptr::eq(side, pane));
    let share = |i: usize, pane: &Node| {
        // A short list of presets should leave room for the native layers
        // or family list. The app can still request a different balance.
        if across && count == 2 && inspector.is_some() && n.string("balance").is_empty() {
            let side = 3. * m::BUTTON_MIN_WIDTH;
            return if is_inspector(pane) { side } else { room - side };
        }
        let prefer = match n.string("balance") {
            "leading" => i == 0,
            "trailing" => i + 1 == count,
            "even" => false,
            _ => matches!(pane.string("kind"), "document" | "detail"),
        };
        if prefer && (across || pane.string("kind") == "detail") { 1.5 } else { 1. }
    };
    let total = members().enumerate().map(|(i, c)| share(i, c)).sum::<f32>();
    let mut group = stretch(div().flex(), 1.);
    if !across {
        group = group.flex_col().gap(px(flow.density.inset()));
    }
    for (i, pane) in members().enumerate() {
        if i > 0 && across {
            group = group.child(divider());
        }
        let weight = share(i, pane);
        let width = if across { room * weight / total } else { flow.width };
        let mut inside = flow.inside(width);
        inside.stacked = !across && count > 1;
        // Keep long preset lists inside their own pane in a short tile.
        inside.form_slot = is_inspector(pane);
        // A command at the bottom of a form ends that pane's section.
        // A list across the divider has its own rows and baselines.
        let item = draw(pane, false, inside).relative().child(canvas(olo_kit::review::container).paint_key(0).absolute().inset_0());
        group = group.child(if across || fills(pane) {
            stretch(item, weight)
        } else if count == 1 && automatic(pane) {
            // Measure the lone pane against the workspace. A pane as
            // tall as its form can never report that the form overflowed.
            item.flex_1()
        } else {
            item.flex_shrink_0()
        });
    }
    group
}

// A toolbar in a horizontal split uses its own height. Its siblings can
// still stretch to the bottom of the pane.
fn natural_toolbar(n: &Node) -> bool {
    n.kind == "Toolbar" && automatic(n) && n.number("min_height").is_none() && n.number("max_height").is_none() && meter_parts(n).is_none()
}

fn line_control(n: &Node) -> bool {
    match n.kind.as_str() {
        "Check" | "Switch" | "Button" | "Choices" => true,
        "Text" => n.usize("lines") <= 1 && n.font_size() == style::PLAIN_SIZE && n.string("subject").is_empty(),
        _ => false,
    }
}

fn related(n: &Node) -> bool {
    matches!(n.kind.as_str(), "Help" | "Problem")
}

// A Stepper already fits its limits. Stretching its box puts the extra
// space between the plus button and the unit. Notes sit on another line.
fn stepper_with_unit(group: &Node, first: &Node) -> bool {
    if first.kind != "Stepper" || components::explicit_width(first) {
        return false;
    }
    let mut controls = children(group).filter(|c| !related(c));
    let Some(unit) = controls.nth(1) else { return false };
    if controls.next().is_some() || components::explicit_width(unit) {
        return false;
    }
    match unit.kind.as_str() {
        "Choices" => unit.string("presentation") == "menu",
        "Text" => line_control(unit) && unit.callbacks.is_empty(),
        _ => false,
    }
}

fn distance(previous: &str, next: &Node, gap: f32, short: bool) -> f32 {
    match (previous, next.kind.as_str()) {
        ("", _) => 0.,
        ("Readout", "Keypad") => m::WINDOW_INSET,
        ("TabBar", _) | (_, "Help" | "Problem") => m::TIGHT,
        ("Toolbar", kind) if platform::document(kind) => m::TIGHT,
        ("Toolbar", "TabBar") => gap.min(m::SPACING),
        ("ActionBar", "Form" | "Section") | ("Section", "Section") if !short => m::SECTION,
        ("ItemList", "ActionBar") if next.string("position") == "start" => m::SPACING.min(gap),
        (_, "ActionBar") if !short => m::WINDOW_INSET,
        // The primary button's ring extends beyond its measured box.
        ("Form" | "Labeled" | "FieldRow", "ActionBar") if children(next).any(|c| c.string("kind") == "main") => gap.max(m::STACK),
        _ => gap,
    }
}

impl Controls {
    pub(crate) const SHALLOW_HEIGHT: f32 = 245.;

    // These controls centre plain text on the same baseline. Measure the
    // toolbar after wrapping. A second line stays at the top of its column.
    fn row_center(&self, n: &Node) -> Option<f32> {
        if !automatic(n) || n.props.keys().any(|k| k.ends_with("height") || k.starts_with("pad") || matches!(k.as_str(), "margin" | "margin_y" | "margin_top" | "margin_bottom" | "align" | "border")) {
            return None;
        }
        if n.kind != "Toolbar" {
            return (line_control(n) && !n.props.contains_key("subjects")).then_some(m::CONTROL_HEIGHT / 2.);
        }
        let height = self.rooms.get(&n.key)?.height?;
        // A wrapped 16pt icon and a switch can be shorter than a single
        // row with a 48pt icon. Compare with the tallest item in this row.
        let mut tallest = if n.string("subject").is_empty() { m::CONTROL_HEIGHT } else { 32. };
        let mut label = false;
        for item in children(n) {
            match item.kind.as_str() {
                "Space" => {}
                "Icon" => {
                    let size = item.number("size").unwrap_or(m::LABEL_ROW).clamp(m::MARK_SIZE, 128.);
                    tallest = tallest.max(item.number("height").unwrap_or(size));
                }
                _ if line_control(item) => {
                    label = true;
                    if item.kind == "Choices" && item.props.contains_key("subjects") {
                        tallest = tallest.max(28.);
                    }
                }
                _ => return None,
            }
        }
        (label && height >= m::CONTROL_HEIGHT && height <= tallest + 1.).then_some(height / 2.)
    }

    fn form_scroll(&self, n: &Node) -> ScrollView {
        ScrollView::new(&self.scroll[&n.key].handle).auto_hide(true).border(false).vertical_bar_gap(m::TIGHT).background(theme::palette().panel_background)
    }

    pub(super) fn group(&self, n: &Node, mut flow: Flow<'_>, selected: bool, gestures: &gestures::Gestures, cx: &mut Cx<Window>) -> Element {
        let kind = match n.kind.as_str() {
            "Property" => "Labeled",
            "Progress" => "Toolbar",
            "Confirmation" | "Metric" => "Section",
            name => name,
        };
        let measure = matches!(kind, "Dashboard" | "Workspace" | "Pane" | "Form" | "Split" | "TabBar" | "FieldRow" | "ItemList" | "Toolbar" | "ActionBar");
        let exact_width = matches!(n.kind.as_str(), "Toolbar" | "FieldRow" | "Split");
        if measure && let Some(room) = self.rooms.get(&n.key) {
            // A row can assign a fraction of a device pixel to each
            // column. The toolbar must fit before its edges snap to pixels.
            flow.width = if exact_width {
                let (left, right) = components::margins(n, 0.);
                room.width.min(n.number("width").unwrap_or(flow.width - left - right))
            } else {
                room.width
            };
        }
        flow.density = flow.density.for_node(n);
        let scale = cx.scale_factor();
        let height = flow.viewport.1;
        let short = height < 340.;
        let shallow = flow.shallow();
        let mut gap = flow.density.gap();
        let stepped = kind == "ListItem" && children(n).any(|c| c.kind == "Stepper");
        // In a compact toolbar the stepper and its neighbors form one
        // row. Use the same gap inside the stepper and on either side.
        let step_toolbar = kind == "Toolbar" && matches!(flow.density, Density::Compact) && children(n).any(|c| c.kind == "Stepper");
        if n.kind == "Metric" || stepped || step_toolbar {
            gap = m::TIGHT;
        }
        if flow.form_slot {
            gap = m::TIGHT;
        } else if kind == "Form" && matches!(flow.density, Density::Automatic | Density::Regular) {
            gap = m::STACK;
        }
        if short {
            gap = gap.min(if shallow { m::TIGHT } else { m::STACK });
        }
        let inset = if short { m::WINDOW_INSET } else { flow.density.inset() };
        let width = flow.width.max(1.);
        let count = children(n).count();
        let mut root = div().flex().min_w_0().min_h_0().gap(px(gap));
        let edge = matches!(kind, "Panel" | "Pane" | "Form" | "ActionBar");
        // Keep an explicit request through remeasurement of the well
        // or a row. Otherwise follow only a previously visible cursor.
        let list = kind == "ItemList";
        let keep = if list {
            let scroll = &self.scroll[&n.key];
            scroll.pending.get().or_else(|| scroll.item_to_keep(cx).map(ListPosition::Row))
        } else {
            None
        };
        if measure || edge {
            let key = n.key.clone();
            // A stacked toolbar can join a horizontal row without
            // changing its own bounds. Measure it in both positions.
            let measure_height = list || natural_toolbar(n);
            root = root.on_bounds_changed(cx.listener(move |w: &mut Window, b: &Bounds<Pixels>, cx| {
                if edge {
                    w.controls.month.measured(&key, b, false, cx);
                }
                if !measure {
                    return;
                }
                let width = f32::from(b.size.width);
                let next = Room { width: if exact_width { width } else { width.round() }, height: measure_height.then(|| f32::from(b.size.height)) };
                if next.width > 0. && w.controls.rooms.insert(key.clone(), next) != Some(next) {
                    if list
                        && let Some(scroll) = w.controls.scroll.get(&key)
                        && let Some(position) = keep
                    {
                        scroll.pending.set(Some(position));
                    }
                    cx.invalidate();
                }
            }));
        }
        let mut selector = if kind == "TabBar" {
            let fixed = children(n).filter(|c| c.kind == "Button" && !c.props.contains_key("selected")).map(|c| natural(c) + gap).sum::<f32>();
            components::tabs(n, (width - fixed).max(1.), cx)
        } else {
            None
        };
        let mut draw = |child: &Node, row: bool, room: Flow<'_>| {
            let item = self.element(child, row, selected, gestures, room, cx);
            if flow.form_slot {
                self.form_row(item, &n.key, child, cx)
            } else if kind == "Form"
                && let Some(list) = flow.form_scroll
            {
                self.form_row(item, list, child, cx)
            } else {
                item
            }
        };
        let meter = meter_parts(n);
        match kind {
            "Keypad" => {
                let keys: Vec<_> = children(n).collect();
                let columns = n.usize("columns").clamp(1, 12);
                // Divide the actual space under the display. A change of
                // scale or palette need not send a new bounds event.
                let space = m::TIGHT;
                let across = ((width - space * (columns - 1) as f32) / columns as f32).max(1.);
                root = root.flex_col().gap(px(space)).flex_1().min_h_0().overflow_hidden();
                for items in keys.chunks(columns) {
                    let mut line = div().flex().gap(px(space)).min_w_0().flex_1().min_h_0();
                    let mut cell = flow.inside(across);
                    cell.button_min = Some(0.);
                    cell.keypad = true;
                    cell.math_keypad = flow.math_keypad;
                    for item in items {
                        line = line.child(stretch(draw(item, true, cell), 1.));
                    }
                    for _ in items.len()..columns {
                        line = line.child(div().flex_1());
                    }
                    root = root.child(line);
                }
            }
            "Dashboard" => {
                let minimum = if children(n).all(|c| c.kind == "Trend") {
                    m::BUTTON_MIN_WIDTH + m::CONTROL_PAD
                } else if children(n).all(|c| c.kind == "Metric" && c.string("detail").is_empty()) {
                    // A caption and a figure can sit in a narrow column.
                    // Keep all the figures readable, including translations.
                    children(n).flat_map(children).map(natural).fold(m::BUTTON_MIN_WIDTH, f32::max)
                } else {
                    2.5 * m::BUTTON_MIN_WIDTH
                };
                let columns = (((width + gap) / (minimum + gap)).floor() as usize).clamp(1, count.max(1));
                let column = (width - gap * columns.saturating_sub(1) as f32) / columns as f32;
                // Keep the last column on the row when three equal
                // fractional widths would round up past the available room.
                root = root.flex_col().flex_shrink_0();
                let mut items = children(n).peekable();
                while items.peek().is_some() {
                    let mut row = div().flex().gap(px(gap)).items_start().flex_shrink_0();
                    for _ in 0..columns {
                        let item = items.next().map_or_else(div, |item| draw(item, false, flow.inside(column)));
                        row = row.child(stretch(item, 1.));
                    }
                    root = root.child(row);
                }
            }
            "Workspace" | "Pane" | "Panel" | "Section" | "Form" => {
                root = root.flex_col().gap(px(0.));
                let mut inside = flow.inside(width);
                inside.wrap = n.kind == "Confirmation" || (flow.form_slot && kind == "Pane");
                let pane = matches!(kind, "Panel" | "Pane");
                let mut panel_inset = 0.;
                if flow.month_space.is_some() && matches!(kind, "Form" | "Section") && date_picker::contains(n) {
                    root = root.flex_shrink_0();
                }
                if matches!(kind, "Panel" | "Workspace") {
                    // Give the list room for whole rows beneath its toolbar.
                    let commands = shallow && children(n).next().is_some_and(|first| first.kind == "Toolbar") && children(n).any(fills);
                    // Native editors already space their controls and reserve
                    // the edge of a canvas, table or waveform for scrolling.
                    // A Workspace puts the editor inside its document pane.
                    let editor = matches!(flow.density, Density::Compact)
                        && children(n).any(|c| {
                            platform::document(&c.kind) || kind == "Workspace" && c.kind == "Pane" && c.string("kind") == "document" && children(c).any(|part| platform::document(&part.kind))
                        });
                    let inset = if editor || commands { m::SPACING } else { inset };
                    panel_inset = inset;
                    if n.number("pad").is_none() {
                        root = root.p(px(inset));
                    }
                    inside.width = (width - 2. * n.number("pad").unwrap_or(inset)).max(1.);
                    // A panel above a list or editor needs only the height
                    // of its controls. Let the sibling take the spare room.
                    if automatic(n) && (flow.window_panel || fills(n)) {
                        root = stretch(root, 1.);
                    } else if automatic(n) {
                        root = root.flex_shrink_0();
                    }
                } else if kind == "Form" {
                    inside.labels = Some(label_plan(n, width, short || flow.stacked || flow.form_slot));
                } else if !n.string("title").is_empty() {
                    let title = n.string("title").to_owned();
                    root = root.child(div().agent("Heading", title.clone()).child(StringView::new(title).bold(true).unlabelled().lines(2)));
                }
                let mut previous = if kind == "Section" && !n.string("title").is_empty() { "Heading" } else { "" };
                let solo = kind == "Panel" && figure_panel(n);
                if solo {
                    if !flow.show_illustration() && n.number("pad").is_none() {
                        root = root.py(px(m::SPACING));
                    }
                    root = root.child(stretch(div(), 1.));
                }
                if pane && self.month.single {
                    let last = n.visible_children(flow.viewport.0, height).rfind(|c| !matches!(c.kind.as_str(), "Title" | "WindowStyle" | "Commands"));
                    // A flexible sibling consumes the remaining height.
                    // It can shrink to zero before the footer moves.
                    let flexible = children(n).any(|c| c.number("grow").is_some_and(|grow| grow > 0.) || fills(c) && automatic(c));
                    // A stacked form sizes its pane. Keeping a month from
                    // a wider layout would take that height from the list.
                    let natural = kind == "Pane" && flow.stacked && automatic(n);
                    inside.month_space = if flexible || natural { None } else { last.and_then(|child| self.month.available(n, child, panel_inset)) };
                }
                let mut packed = false;
                let mut visible = n.visible_children(flow.viewport.0, height).filter(|c| !matches!(c.kind.as_str(), "Title" | "WindowStyle" | "Commands")).peekable();
                let mut joined = false;
                while let Some(c) = visible.next() {
                    let mut child = if kind == "Workspace" && c.kind == "Pane" {
                        if packed {
                            continue;
                        }
                        packed = true;
                        panes(n, width, inside, &mut draw)
                    } else {
                        let mut cell = inside;
                        if kind == "Form" && c.kind == "Labeled" {
                            cell.form_scroll = if flow.form_slot { Some(&n.key) } else { flow.form_scroll };
                        }
                        cell.solo = solo;
                        cell.pane_end = pane && visible.peek().is_none() && !matches!(c.kind.as_str(), "Panel" | "Pane" | "Form" | "ActionBar" | "DatePicker");
                        cell.math_keypad = previous == "Readout" && c.kind == "Keypad" && keypad::arithmetic(c);
                        cell.document = n.kind == "Pane" && n.string("kind") == "document" && c.kind == "TabBar" && visible.peek().is_some_and(|next| next.kind == "Editor");
                        joined |= cell.document;
                        cell.headline = previous.is_empty() && matches!(kind, "Panel" | "Workspace") && matches!(c.string("style"), "title" | "figure");
                        // A heading immediately above a list shares the
                        // edge of its values, inside the scrollbar.
                        let heading = c.kind == "ListItem"
                            && children(c).count() > 1
                            && children(c).all(|text| text.kind == "Text" && text.string("style") == "heading")
                            && visible.peek().is_some_and(|next| next.kind == "ItemList");
                        cell.column_heading = heading;
                        let single_action = solo && !matches!(c.kind.as_str(), "Text" | "ActionBar");
                        if single_action {
                            let (left, right) = components::margins(c, 0.);
                            cell.limit = Some((inside.width - left - right).max(1.));
                        }
                        let mut child = draw(c, false, cell);
                        if single_action {
                            child.style().align_self = Some(olo_kit::AlignSelf::Center);
                        }
                        if kind == "Panel"
                            && let Some(space) = button_gap(c, inside.width, gap)
                        {
                            child = child.gap(px(space));
                        }
                        let child = if heading && let Some(list) = visible.peek() {
                            let (left, right) = if form_list(list) {
                                (0., self.form_scroll(list).vertical_bar_space())
                            } else {
                                let frame = 2. * style::line_pixels(scale) / scale;
                                let start = if self.scroll[&list.key].navigation().is_some() { frame + lists::ROW_INSET } else { m::TEXT_INSET };
                                let (start, end) = if stepped_list(list) {
                                    (start, frame + m::TIGHT)
                                } else if text_list(list) && heading_row(list).and_then(item_lines).is_some() {
                                    (frame + lists::ROW_INSET, frame + m::CELL_INSET)
                                } else {
                                    (start, m::TEXT_INSET)
                                };
                                (start, olo_kit::widgets::SCROLL_BAR + end)
                            };
                            padding(child.pl(px(left)).pr(px(right)), c)
                        } else {
                            child
                        };
                        if fills(c) && automatic(c) { stretch(child, 1.) } else { child }
                    };
                    let space = if joined && previous == "TabBar" && c.kind == "Editor" { 0. } else { distance(previous, c, gap, short) };
                    let tabbed = c.kind == "Pane" && children(c).next().is_some_and(|item| item.kind == "TabBar");
                    if !short && !tabbed && matches!((previous, c.kind.as_str()), ("Toolbar", "Pane") | ("ActionBar", "Form")) {
                        root = root.child(separator().into_element().mt(px(m::STACK)));
                        child = child.mt(px(m::STACK));
                    } else if space > 0. {
                        let margin = c.number("margin_top").or(c.number("margin_y")).or(c.number("margin")).unwrap_or(0.);
                        child = child.mt(px(space + margin));
                    }
                    if c.kind == "EmptyState" && !short && !children(n).any(fills) {
                        root = root.child(stretch(div(), 1.)).child(child).child(stretch(div(), 2.));
                    } else {
                        root = root.child(child);
                    }
                    previous = &c.kind;
                }
                if solo {
                    root = root.child(stretch(div(), 2.));
                }
                if flow.form_slot {
                    let scroller = &self.scroll[&n.key];
                    let mut scroll = self.form_scroll(n);
                    // The whole column is one scroll child. Keep any end
                    // spacer outside it so the next measurement excludes it.
                    let mut tail = 0.;
                    if let Some(rows) = &scroller.form {
                        (scroll, tail) = rows.draw(scroller, 1, scroll, cx);
                    }
                    scroll = scroll.child(root.flex_shrink_0());
                    if tail > 0. {
                        scroll = scroll.child(div().h(px(tail)).flex_shrink_0());
                    }
                    root = scroll.into_element();
                    if scroller.form.is_some() {
                        // A split can resize the viewport without changing
                        // the size or position of any of its controls.
                        root = root.on_layout_bounds_changed(cx.listener(|_: &mut Window, _: &Bounds<Pixels>, cx| cx.invalidate()));
                    }
                }
            }
            "FieldRow" | "Split" => {
                let split = kind == "Split";
                // Beside a preview, the settings keep their natural line
                // heights. Only that form scrolls if the window is short.
                let preview = preview_form(n).is_some();
                let labels = flow.labels.unwrap_or_else(|| label_plan(n, width, short || flow.stacked));
                let meters = !split && count > 1 && children(n).all(|child| meter_parts(child).is_some());
                let separation = if split || meters { m::SECTION } else { gap };
                let available = (width - separation * count.saturating_sub(1) as f32).max(1.);
                let minimum = if split {
                    3. * m::BUTTON_MIN_WIDTH
                } else if meters {
                    m::BUTTON_MIN_WIDTH
                } else {
                    let field = words("0000-00-00 00:00", style::PLAIN_SIZE, false, false) + 2. * m::TEXT_INSET;
                    if labels.above && !matches!(flow.density, Density::Compact) {
                        field.max(2. * m::BUTTON_MIN_WIDTH + m::TIGHT)
                    } else {
                        field + if labels.above { 0. } else { labels.width + m::SPACING }
                    }
                };
                let across = count > 1 && (if split { preview || width >= 720. - 2. * inset } else { meters || labels.above || short }) && available >= minimum * count as f32;
                if across {
                    root = root.gap(px(separation));
                } else {
                    root = root.flex_col();
                }
                if split && automatic(n) {
                    root = stretch(root, 1.);
                }
                let center = if across && !meters && children(n).any(natural_toolbar) { children(n).filter_map(|c| self.row_center(c)).fold(0., f32::max) } else { 0. };
                let favor = match n.string("balance") {
                    "leading" => Some(0),
                    "trailing" => count.checked_sub(1),
                    _ => None,
                };
                for (i, c) in children(n).enumerate() {
                    let weight = if split && across && Some(i) == favor { 1.5 } else { 1. };
                    let total = count as f32 + if split && favor.is_some() { 0.5 } else { 0. };
                    // Match the order in which flex layout divides the free space.
                    let size = if across { available * (weight / total) } else { width };
                    let mut inside = flow.inside(size);
                    inside.form_slot = preview && c.kind == "Form";
                    if !split {
                        inside.labels = Some(labels);
                    }
                    let mut child = draw(c, false, inside);
                    if across && !meters && natural_toolbar(c) {
                        child.style().align_self = Some(olo_kit::AlignSelf::FlexStart);
                    }
                    if center > m::CONTROL_HEIGHT / 2.
                        && let Some(own) = self.row_center(c)
                        && own < center
                    {
                        child = child.mt(px(center - own));
                    }
                    let expand = across || (split && c.number("grow") != Some(0.) && (count > 1 || fills(c) || c.number("grow").is_some()));
                    root = root.child(if expand { stretch(child, weight) } else { child });
                }
            }
            "Labeled" => {
                let labels = flow.labels.unwrap_or_else(|| label_plan(n, width, short || flow.stacked));
                let top = labels.above || width < labels.width + m::SPACING + m::BUTTON_MIN_WIDTH;
                let caption = StringView::new(n.string("label").to_owned());
                let mut label = div().min_w_0().flex_shrink_0().child(if top { caption.lines(3) } else { caption.cut(true).height(m::CONTROL_HEIGHT) });
                let free = if top {
                    root = root.flex_col().gap(px(m::TIGHT));
                    width
                } else {
                    root = root.items_start().gap(px(m::SPACING));
                    label = label.w(px(labels.width)).h(px(m::CONTROL_HEIGHT)).flex().flex_col().justify_center();
                    width - labels.width - m::SPACING
                };
                let mut field = div().flex().items_center().gap(px(gap)).min_w_0().flex_wrap();
                let mut natural_width = None;
                for (i, c) in children(n).filter(|c| !related(c)).enumerate() {
                    let mut cell = flow.inside(free);
                    let result = n.kind == "Property" && n.flag("result");
                    cell.heading = result;
                    if !short && (result || c.string("style") == "figure") && c.number("size").is_none() {
                        let total = natural_width.get_or_insert_with(|| children(n).filter(|item| !related(item)).map(|item| natural(item) + gap).sum::<f32>());
                        let rest = *total - natural(c) - gap;
                        cell.featured = rest + words(c.string("content"), style::LEAD_SIZE, true, numeric(c)) <= free;
                    }
                    let quantity = i == 0 && stepper_with_unit(n, c);
                    if quantity {
                        // Match the step buttons. Keep the form's row gap
                        // when a long unit wraps below the number.
                        field = field.gap_x(px(m::TIGHT));
                    }
                    cell.flexible = i == 0 && !quantity;
                    cell.problem = i == 0 && children(n).any(|c| c.kind == "Problem");
                    cell.limit = Some(free);
                    let part = draw(c, true, cell);
                    let unit = i == 0 && c.kind == "Field" && count == 2 && children(n).nth(1).is_some_and(|u| u.kind == "Text");
                    field = field.child(if unit && c.number("width").is_none() {
                        let chars = c.string("text").chars().count().clamp(4, 12);
                        let w = words(&"0".repeat(chars), style::PLAIN_SIZE, false, false) + 2. * m::TEXT_INSET;
                        part.w(px(w.min(free))).flex_shrink_0()
                    } else if cell.flexible && c.number("width").is_none() {
                        stretch(part, 1.).min_w(px(m::BUTTON_MIN_WIDTH.min(free)))
                    } else {
                        part
                    });
                }
                if let Some(list) = flow.form_scroll {
                    field = self.form_field(field, list, n, cx);
                }
                let mut contents = div().flex().flex_col().min_w_0().gap(px(m::TIGHT)).child(field);
                if !top {
                    contents = contents.flex_1();
                }
                for note in children(n).filter(|c| related(c)) {
                    contents = contents.child(self.element(note, false, selected, gestures, flow.inside(free), cx));
                }
                root = root.child(label).child(contents);
            }
            "Toolbar" if meter.is_some() => {
                let (bar, value, action) = meter.unwrap();
                // The label and reading share a baseline above the track.
                // Give a long translation a second line before wrapping
                // the text itself. Cancel stays beside the whole meter
                // when there is room and moves below it otherwise.
                let title = bar.string("name");
                let label_width = words(title, style::PLAIN_SIZE, false, false);
                let reading = natural(value);
                let needed = label_width + m::SPACING + reading;
                let reserve = action.map_or(0., |button| natural(button) + gap);
                let icon = art::subject(n.string("subject")).filter(|_| !shallow && needed + reserve + gap + 32. <= width);
                let width = if let Some(icon) = icon {
                    root = root.child(art::picture(icon, 32.));
                    width - 32. - gap
                } else {
                    width
                };
                let alongside = needed + reserve <= width;
                let room = if alongside { width - reserve } else { width };
                let mut cell = flow.inside(room);
                cell.meter = true;
                let label = StringView::new(title.to_owned()).height(m::LABEL_ROW).unlabelled();
                let mut line = div().flex().min_w_0().flex_shrink_0();
                if needed <= room {
                    line = line.gap(px(m::SPACING)).items_center().child(label.cut(true).into_element().flex_1().min_w_0()).child(draw(value, true, cell).flex_shrink_0());
                } else {
                    let mut status = cell;
                    status.wrap = true;
                    status.meter = reading <= room;
                    let heading = if label_width > room { label.lines(3).into_element() } else { label.cut(true).into_element().w_full() };
                    line = line.flex_col().gap(px(olo_kit::widgets::STATUS_GAP)).child(heading).child(draw(value, false, status));
                }
                // Keep the slider focused when its icon appears or disappears.
                let mut track = draw(bar, false, cell);
                let mut gap = olo_kit::widgets::STATUS_GAP;
                if let Some(spacing) = flow.meter_row_gap.filter(|_| needed <= room) {
                    gap = spacing;
                    line = line.min_h(px(m::CONTROL_HEIGHT));
                    track = div().flex().flex_col().justify_center().min_h(px(m::CONTROL_HEIGHT)).child(track);
                }
                let meter = div().id("meter").flex().flex_col().min_w_0().gap(px(gap)).child(line).child(track);
                root = root.flex_shrink_0();
                if alongside {
                    root = root.items_center().child(stretch(meter, 1.));
                } else {
                    root = root.flex_col().items_end().child(meter.w_full());
                }
                if let Some(button) = action {
                    root = root.child(draw(button, true, flow.inside(width)));
                }
            }
            "Toolbar" | "ActionBar" | "TabBar" => {
                use components::Compact;
                let actions = kind == "ActionBar";
                let tabs = kind == "TabBar";
                let gaps = count.saturating_sub(1) as f32;
                let toolbar = n.kind == "Toolbar";
                let width = if toolbar || actions { (width - components::inset(n)).max(1.) } else { width };
                // Let choices expand in source order. Reserve enough room
                // for every later menu, including its longest translation.
                let competing = toolbar && children(n).filter(|c| c.kind == "Choices").nth(1).is_some();
                let mut reserved = Vec::new();
                let natural_width: f32 = toolbar_items(n, scale)
                    .map(|(child, fixed)| {
                        let (left, right) = if toolbar || actions {
                            let ring = if actions && child.kind == "Button" && child.string("kind") == "main" { olo_kit::widgets::DEFAULT_RING } else { 0. };
                            components::margins(child, ring)
                        } else {
                            (0., 0.)
                        };
                        let size = if competing && child.kind == "Choices" {
                            let size = if components::explicit_width(child) { natural(child) } else { components::menu_width(child) };
                            reserved.push(size);
                            size
                        } else {
                            fixed.unwrap_or_else(|| natural(child))
                        };
                        size + left + right
                    })
                    .sum();
                let image = if tabs && flow.document && selector.is_none() {
                    Some(("styled-edit", 20.))
                } else if !actions && !tabs {
                    art::subject(n.string("subject")).map(|icon| (icon, 32.))
                } else {
                    None
                };
                let width = if let Some((icon, size)) = image.filter(|(_, size)| !short && natural_width + (gaps + 1.) * gap + size <= width) {
                    let mark = if tabs { art::beside_text(icon, size, style::PLAIN_SIZE, m::CONTROL_HEIGHT) } else { art::picture(icon, size) };
                    root = root.child(mark);
                    width - size - gap
                } else {
                    width
                };
                let compact = natural_width + gaps * gap > width;
                let space = if compact { m::TIGHT } else { gap };
                // Repeating toolbars use the same button pitch when it fits.
                let pitch = m::BUTTON_MIN_WIDTH + m::TIGHT;
                let reserve: f32 = children(n).filter(|c| c.kind == "Button").map(|c| (pitch - natural(c)).max(0.)).sum();
                let short_labels = compact && natural_width + gaps * space > width;
                let capture = if actions && short_labels && count == 4 { capture_columns(n, width, space) } else { None };
                // The stored width rounds to points. A tie can still be a
                // fraction of a point short at the current scale.
                let share_gap = actions && space == m::TIGHT && natural_width + gaps * space >= width;
                let fitted = if short_labels { components::compact_toolbar(n, width, space, short) } else { None };
                let mut commands = 0;
                let minimum = if short_labels && !tabs {
                    Some(2. * m::CONTROL_HEIGHT)
                } else if !actions && !tabs && natural_width + gaps * space + reserve <= width {
                    Some(pitch)
                } else {
                    None
                };
                // A flexible spacer shares the gap between button groups
                // in a compact row. Leave any spare width in the spacer.
                let compact_row = matches!(fitted, Some(Compact::Small));
                root = root.gap(px(if compact_row { 0. } else { space })).items_center().flex_wrap().flex_shrink_0();
                if flow.solo {
                    root = root.justify_center();
                } else if actions {
                    root = match n.string("position") {
                        "start" => root,
                        "spread" => root.justify_between(),
                        _ => root.justify_end(),
                    };
                }
                let tab = |c: &Node| tabs && c.kind == "Button" && c.props.contains_key("selected");
                let buttons = children(n).filter(|c| tab(c)).count();
                let cap = if buttons == 0 {
                    width
                } else {
                    let fixed: f32 = children(n).filter(|c| !tab(c)).map(natural).sum();
                    ((width - fixed - space * count.saturating_sub(1) as f32) / buttons as f32).max(m::BUTTON_MIN_WIDTH)
                };
                let mut gap_room = if toolbar && gaps > 0. && space > m::TIGHT && matches!(flow.density, Density::Automatic) && automatic_heading(n) {
                    Some(width - natural_width - if minimum.is_some() { reserve } else { 0. })
                } else {
                    None
                };
                let mut remaining = !(toolbar && stepper_label(n));
                let paired = toolbar && menu_pairs(n);
                let can_pair = toolbar && n.string("subject").is_empty() && !n.props.contains_key("gap");
                let mut caption = None;
                let mut align_end = false;
                if paired {
                    root = root.gap_x(px(2. * gap));
                }
                let folded = selector.is_some();
                let mut apart = false;
                let separate = actions && n.string("position").is_empty() && !children(n).any(|c| c.kind == "Space");
                let mut widths = reserved.into_iter();
                let mut occupied = natural_width;
                let mut items = toolbar_items(n, scale).enumerate().peekable();
                while let Some((index, (c, fixed))) = items.next() {
                    if can_pair && items.peek().is_some_and(|(_, (next, _))| choice_caption(c, next)) {
                        // Leave a device pixel for snapping the caption edges.
                        let name_width = (natural(c) + 1. / scale).min(width);
                        caption = Some(self.element(c, false, selected, gestures, flow.inside(width), cx).w(px(name_width)).flex_shrink_0());
                        align_end = remaining && c.string("align") == "end";
                        remaining &= !align_end;
                        continue;
                    }
                    if matches!(fitted, Some(Compact::More(kept)) if kept == commands) {
                        root = root.child(components::remaining(n, commands, width, cx));
                        break;
                    }
                    if command_button(c) {
                        commands += 1;
                    }
                    if folded && tab(c) {
                        if let Some(selector) = selector.take() {
                            root = root.child(stretch(selector, 1.));
                        }
                        continue;
                    }
                    if folded && c.kind == "Space" {
                        continue;
                    }
                    if apart && c.string("kind") != "destructive" {
                        root = root.child(div().flex_1());
                        apart = false;
                    }
                    apart |= separate && c.string("kind") == "destructive";
                    let choice = c.kind == "Choices";
                    let reserved = if choice { widths.next().unwrap_or_else(|| natural(c)) } else { 0. };
                    let room = if choice { (width - (occupied - reserved) - gaps * space).max(m::BUTTON_MIN_WIDTH).min(width) } else { width };
                    let mut cell = flow.inside(room);
                    cell.limit = Some(if tab(c) { cap.min(width) } else { width });
                    cell.document = flow.document && tab(c);
                    cell.button_min = minimum;
                    // Clear and the next action belong to the same row.
                    cell.command_gap = Some(space);
                    cell.shorten = short_labels;
                    if fitted.is_some() && c.kind == "Button" {
                        cell.small_button = compact_row;
                        cell.button_min = Some(components::compact_minimum(components::short_label(c)));
                    }
                    cell.beside_plain = c.string("style") == "caption" && c.number("size").is_none();
                    if !short && !actions && !tabs && c.string("style") == "figure" && c.number("size").is_none() {
                        let enlarged = words(c.string("content"), style::LEAD_SIZE, true, true);
                        cell.featured = natural_width - natural(c) + enlarged + reserve + gaps * space <= width;
                    }
                    cell.flexible = remaining && (matches!(c.kind.as_str(), "Field" | "Slider" | "Bar") || (c.kind == "Text" && !numeric(c))) && c.number("width").is_none();
                    cell.center = cell.flexible && count == 3 && children(n).next().is_some_and(|c| c.kind == "Button") && children(n).last().is_some_and(|c| c.kind == "Button");
                    remaining &= !cell.flexible;
                    let mut item = self.element(c, true, selected, gestures, cell, cx);
                    if choice && (competing || gap_room.is_some()) {
                        // Replace this control's reservation with the width
                        // of its actual segments or its folded menu.
                        use olo_kit::{AbsoluteLength, DefiniteLength, Length};
                        if let Some(Length::Definite(DefiniteLength::Absolute(AbsoluteLength::Pixels(w)))) = item.style().size.width {
                            let extra = f32::from(w) - reserved;
                            occupied += extra;
                            gap_room = gap_room.map(|room| room - extra);
                        } else {
                            gap_room = None;
                        }
                    }
                    if let Some(size) = fixed.or_else(|| capture.map(|cols| cols[index % 2])) {
                        item = item.w(px(size));
                    } else if compact_row && c.kind == "Button" && commands > 1 {
                        item = item.ml(px(space + components::margins(c, 0.).0));
                    } else if share_gap && c.kind == "Space" && index > 0 && index + 1 < count && c.props.is_empty() && c.callbacks.is_empty() {
                        // Flex counts a gap on each side even when the spacer
                        // shrinks to zero. Leave one gap between the groups.
                        item = item.ml(px(m::STACK - 2. * space));
                    }
                    if cell.flexible && c.number("grow").is_none() {
                        let min = if search_field(c) {
                            search_width(space)
                        } else if c.kind == "Text" {
                            natural(c).min(m::BUTTON_MIN_WIDTH)
                        } else {
                            m::BUTTON_MIN_WIDTH
                        };
                        item = stretch(item, 1.).min_w(px(min.min(width)));
                    }
                    if tabs && flow.document && !folded && !cell.document && c.kind == "Button" {
                        item = item.mb(px(m::TIGHT));
                    }
                    if toolbar && named_choice(c) {
                        // Wrap caption and control together. A stable parent
                        // keeps focus when the window hides the caption.
                        let mut field = div().id(c.key.clone()).flex().flex_wrap().items_center().max_w(px(width)).flex_shrink_0().gap(px(m::TIGHT));
                        if align_end {
                            field = field.flex_grow().justify_end();
                            align_end = false;
                        }
                        item = field.children(caption.take()).child(item);
                    }
                    root = root.child(item);
                }
                if let Some(room) = gap_room {
                    // Leave one device pixel for snapping the heading's edges.
                    let fitted = ((room - 1. / scale) / gaps).floor();
                    if (m::TIGHT..space).contains(&fitted) {
                        root = root.gap(px(fitted));
                    }
                }
                if tabs && flow.document {
                    root = if folded { root.pb(px(m::TIGHT)) } else { root.items_end() };
                }
            }
            "ItemList" => {
                let scroller = &self.scroll[&n.key];
                let navigation = scroller.navigation();
                let focused = navigation.is_some_and(|nav| nav.focused(cx));
                let width = (width - components::inset(n)).max(1.);
                let available = (width - 2. * m::CELL_INSET - m::CONTROL_HEIGHT).max(1.);
                let aligned = columns(n, available);
                let inside = Flow { columns: Some(&aligned), list_row: navigation.is_some(), ..flow.inside(available) };
                // A 22-point well leaves 18 points inside its frame.
                // A line of plain text and a checkbox still fit there.
                let frame = 2. * style::line_pixels(scale) / scale;
                let plain = style::line_row(style::PLAIN_SIZE);
                let height = self.rooms.get(&n.key).and_then(|r| r.height).map(|h| (h - components::vertical_inset(n) - 2. * frame).max(0.));
                let grouped = height.and_then(|h| self.grouped_list(n, h, Flow { width, ..inside }, selected, gestures, cx));
                // The selected row can shrink and its heading can move
                // beside it. Reveal it only after measuring the well.
                let mut pending = if height.is_some() && scroller.form.is_none() { scroller.pending.take() } else { None };
                if let Some(scroll) = grouped {
                    scroller.compact_pitch.set(0.);
                    if let Some(at) = pending {
                        scroller.position_list(at, cx);
                    }
                    root = root.relative().flex_col().child(canvas(olo_kit::review::own_grid).paint_key(0).absolute().inset_0()).child(scroll);
                    return if automatic(n) { stretch(root, 1.) } else { root };
                }
                let line = height.filter(|h| (plain..=m::CONTROL_HEIGHT + m::TIGHT).contains(h));
                let row_gap = if matches!(flow.density, Density::Compact) { m::TIGHT } else { gap.min(m::SPACING) };
                // A form scrolls on the panel. Keep its labels flush with
                // the controls above and below it. Only a well has an inset.
                let form = form_list(n);
                let scroll = if form { self.form_scroll(n) } else { ScrollView::new(&scroller.handle).focused(focused).background(theme::palette().list_background) };
                let (scroll, tail) = if let Some(rows) = &scroller.form { rows.draw(scroller, count, scroll, cx) } else { (scroll, 0.) };
                let gutter = if form { 0. } else { (m::TEXT_INSET - frame).max(0.) };
                // Keep a button as far from the scrollbar as it is
                // from its field, including on a partly visible row.
                let steps = stepped_list(n);
                let right = if steps && !form { m::TIGHT } else { gutter };
                // A row that fills the well supplies its own vertical space.
                // A later stepper must not shift the first line off screen.
                let edge = if shallow && !steps { 0. } else { height.map_or(m::CELL_INSET, |h| ((h - m::CONTROL_HEIGHT) * 0.5).clamp(0., m::CELL_INSET)) };
                // Each row is a direct scroll child. The handle can reveal
                // the selected row after reflow without estimating heights.
                let plain_list = !form && !steps && text_list(n);
                let compact_list = !form && matches!(flow.density, Density::Compact) && automatic(n);
                let page = height.filter(|_| compact_list).and_then(|h| groups::Page::fit(n, self, plain_list, count, h, edge, scale));
                // A new scale can change the pitch in points without
                // moving the well. A custom row can also end compact
                // packing. Follow only a row that was still in view.
                let pitch = page.map_or(0., |p| p.pitch as f32 / scale);
                let previous = scroller.compact_pitch.replace(pitch);
                if previous != pitch && !form {
                    if previous > 0.
                        && let Some(page) = page
                        && !matches!(pending, Some(ListPosition::Saved(_)))
                    {
                        page.keep_edge(&scroller.handle, previous, scale, cx);
                    }
                    pending = pending.or(keep);
                }
                if let Some(at) = pending {
                    // A compact page always fits two rows. Reveal the
                    // heading with its first item even when moving up.
                    if let (Some(page), ListPosition::Row(index)) = (page, at)
                        && index > 0
                        && children(n).nth(index - 1).is_some_and(lists::heading)
                    {
                        let edge = |i: usize| px((i * page.pitch as usize) as f32 / scale);
                        scroller.handle.reveal(cx, edge(index - 1), edge(index + 1));
                    } else {
                        scroller.position_list(at, cx);
                    }
                }
                if scroller.form.is_none() {
                    scroller.handle.wheel_row_pitch(page.map_or(0, |p| p.pitch));
                }
                let scroll = if let Some(p) = page { scroll.margin(p.margin.0, p.margin.1) } else { scroll };
                let mut next_text_gap = row_gap;
                let items = children(n).enumerate().map(|(index, c)| {
                    let mut row = inside;
                    if scroller.form.is_some() && matches!(c.kind.as_str(), "Form" | "Labeled") {
                        row.form_scroll = Some(&n.key);
                    }
                    let lines = if plain_list { item_lines(c) } else { None };
                    let left = if lines.is_some() || (navigation.is_some() && (c.kind == "ListItem" || lists::heading(c))) {
                        let end = if lines.is_some() { m::CELL_INSET } else { right };
                        row.width = (width - olo_kit::widgets::SCROLL_BAR - 2. * frame - lists::ROW_INSET - end).max(1.);
                        lists::ROW_INSET
                    } else {
                        gutter
                    };
                    let space = if lines.is_some() { next_text_gap } else { row_gap };
                    next_text_gap = if lines.is_some() {
                        0.
                    } else if compact_list && plain_list && lists::heading(c) && groups::text(c) && font_size(c) == style::PLAIN_SIZE && c.string("subject").is_empty() {
                        // A heading centres the same text in a control. The
                        // first clickable row already pads its own line.
                        (row_gap - (m::CONTROL_HEIGHT - plain) * 0.5).max(0.)
                    } else {
                        row_gap
                    };
                    let compact = match &lines {
                        Some(text) => line.filter(|h| !text.caption && text.pitch <= *h),
                        None => line.filter(|_| fits_row(c)),
                    };
                    row.line_height = compact.or_else(|| lines.as_ref().map(|r| r.pitch));
                    row.item_font = lines.as_ref().map(|r| r.font);
                    if count == 1 && c.kind == "EmptyState" {
                        row.empty_height = height.map(|h| (h - 2. * edge).max(0.));
                    }
                    let edge = if row.line_height.is_some() { 0. } else { edge };
                    let mut item = self.element(c, false, selected, gestures, row, cx);
                    if compact_list {
                        item = groups::measure_wrapping(item, c, &n.key, keep, cx);
                    }
                    if scroller.form.is_some() && c.kind != "Form" {
                        item = self.form_row(item, &n.key, c, cx);
                    }
                    if navigation.is_none()
                        && let Some(list) = scroller.list.as_deref()
                    {
                        item = list.track_item(item, n, c, cx);
                    }
                    // The highlight and hit area extend to the well. Only the
                    // row's contents sit in from its edges.
                    let (item, left, right) = if lines.is_some() {
                        let pad = if compact.is_some() { 0. } else { m::TIGHT };
                        (item.items_start().pl(px(left)).pr(px(m::CELL_INSET)).py(px(pad)), 0., 0.)
                    } else {
                        // A ListItem already uses the line height as its
                        // minimum. Let its padding add to the scroll range
                        // so the whole control stays reachable.
                        (if let Some(h) = compact.filter(|_| c.kind != "ListItem") { item.h(px(h)) } else { item }, left, right)
                    };
                    let line = div().flex().flex_col().min_w_0().flex_shrink_0().pl(px(left)).pr(px(right)).child(item);
                    let above = if index == 0 { edge } else { space };
                    let below = if index + 1 == count { edge } else { 0. };
                    let line = if let Some(nav) = navigation {
                        let line = nav.row(line.id(c.key.clone()).relative(), &n.key, index, c, gestures, cx);
                        if lines.is_none() && c.kind == "ListItem" && (plain_list || n.props.contains_key("density")) {
                            // Keep the app's gaps outside a custom row. Report its
                            // visible content even when the sides also take clicks.
                            let line = line.agent_inset(left, right);
                            if let Some(page) = page {
                                return page.slot(line);
                            }
                            // ScrollView measures from the first child's top to
                            // the last child's bottom. Outer margins would leave
                            // the last row clipped even at the end of the track.
                            if edge > 0. && (index == 0 || index + 1 == count) {
                                let padded = div().flex().flex_col().min_w_0().flex_shrink_0().pb(px(below)).child(line);
                                return if index == 0 { padded.pt(px(above)) } else { padded.mt(px(above)) };
                            }
                            return line.mt(px(above));
                        }
                        line
                    } else {
                        line
                    };
                    if let Some(page) = page {
                        return page.slot(line);
                    }
                    // A compact row already fills the well. Including the
                    // gap in its bounds would hide the bottom of the row
                    // when the list scrolls back up to it.
                    if compact.is_some() {
                        return line.mt(px(above)).mb(px(below));
                    }
                    let half = if navigation.is_some() && !plain_list { (space / 2.).floor() } else { 0. };
                    line.pt(px(if index == 0 { edge } else { space - half })).pb(px(if index + 1 == count { edge } else { half }))
                });
                let mut scroll = scroll.children(items);
                if tail > 0. {
                    scroll = scroll.child(div().h(px(tail)).flex_shrink_0());
                }
                root = root.relative().flex_col().child(canvas(olo_kit::review::own_grid).paint_key(0).absolute().inset_0()).child(scroll);
                if automatic(n) {
                    root = stretch(root, 1.);
                }
            }
            "ListItem" => {
                let first = usize::from(n.flag("lead"));
                let mut fills = false;
                let mut values = children(n).rev().take_while(|c| numeric(c)).count();
                // A short status can replace a date in the last column.
                // Keep its caption aligned and the status in its own font.
                if values == 0
                    && count >= 3
                    && let Some(&width) = flow.columns.and_then(|cols| cols.values.first())
                    && children(n).nth(count - 2).is_some_and(|c| c.string("style") == "caption")
                    && children(n).next_back().is_some_and(|c| groups::text(c) && c.string("align").is_empty() && natural(c) + 1. <= width)
                {
                    values = 1;
                }
                if flow.grouped {
                    // A timestamp can label a reading. Keep the first
                    // column flexible even when both use tabular digits.
                    values = values.min(count.saturating_sub(1));
                }
                let value_start = count - values;
                root = root.items_center().min_h(px(flow.line_height.unwrap_or(m::LIST_ROW))).flex_shrink_0();
                let timed = children(n).any(|c| c.kind == "DayTrack");
                let title = children(n).next().is_some_and(|c| c.string("style") == "heading");
                let fixed = flow.columns.map_or(0., |cols| cols.values.iter().sum::<f32>() + if first > 0 { cols.lead } else { 0. });
                let spare = width - fixed - gap * count as f32;
                if !title && spare >= m::BUTTON_MIN_WIDTH {
                    if flow.columns.is_some_and(|cols| cols.marks) {
                        root = root.child(art::mark(n, selected).unwrap_or_else(|| div().size(px(14.)).flex_shrink_0()));
                    }
                    if flow.columns.is_some_and(|cols| cols.subjects) {
                        let font = children(n).next().map_or(style::PLAIN_SIZE, font_size);
                        let height = flow.line_height.unwrap_or_else(|| m::CONTROL_HEIGHT.max(style::line_row(font)));
                        root = root.child(art::subject(n.string("subject")).map_or_else(|| div().w(px(16.)).flex_shrink_0(), |name| art::beside_text(name, 16., font, height)));
                    }
                }
                // Use one time scale down the list. Reserve the aligned
                // columns before deciding whether a track still fits.
                let day_label = flow.columns.map_or(0., |cols| cols.day_label);
                let aligned_day = timed && day_label > 0. && children(n).nth(1).is_some_and(|c| c.kind == "DayTrack");
                let track_fits = timed && {
                    let occupied = children(n)
                        .enumerate()
                        .map(|(index, c)| {
                            if c.kind == "DayTrack" {
                                m::BUTTON_MIN_WIDTH
                            } else if index == 0 && aligned_day {
                                day_label
                            } else if index >= value_start
                                && let Some(w) = flow.columns.and_then(|cols| cols.values.get(count - 1 - index))
                            {
                                *w
                            } else {
                                natural(c)
                            }
                        })
                        .sum::<f32>();
                    width >= occupied + gap * count.saturating_sub(1) as f32
                };
                let beside_plain = children(n).any(|c| c.kind == "Text" && c.number("size").is_none() && matches!(c.string("style"), "" | "body"));
                let mut below = Vec::new();
                for (i, c) in children(n).enumerate() {
                    if c.kind == "DayTrack" {
                        if track_fits {
                            root = root.child(stretch(draw(c, true, flow.inside(width)), 1.));
                            fills = true;
                        } else if !c.callbacks.is_empty() || gestures::enabled(c) {
                            below.push(draw(c, true, flow.inside(width)).w_full());
                        }
                        continue;
                    }
                    if i == value_start && !fills {
                        root = root.child(div().flex_1());
                    }
                    let mut cell = flow.inside(width);
                    cell.row_label = flow.list_row && (n.flag("hidden") || n.flag("secret") || (i == 0 && (n.label().is_empty() || n.label() == c.label())));
                    cell.beside_plain = beside_plain && c.string("style") == "caption" && c.number("size").is_none();
                    let heading = flow.column_heading && i + 1 == count && c.kind == "Text";
                    let detail = flow.grouped && i == 1;
                    cell.right = heading || detail || (i >= value_start && flow.columns.is_some());
                    let label = c.kind == "Text" || (stepped && matches!(c.kind.as_str(), "Check" | "Switch"));
                    cell.flexible = !track_fits && !fills && i >= first && i < value_start && label && c.number("width").is_none();
                    let mut item = draw(c, true, cell);
                    if detail {
                        let mark = if flow.columns.is_some_and(|cols| cols.marks) && spare >= m::BUTTON_MIN_WIDTH { 14. + gap } else { 0. };
                        let available = (width - mark - gap).max(0.);
                        // Give a reading up to half the row, plus any spare
                        // room after a short label. Text needs at least the
                        // ellipsis that offers its full wording in a tip.
                        let least = if numeric(c) { available / 2. } else { (words("…", font_size(c), bold(c), c.flag("mono")) + 1.).min(available / 2.) };
                        let room = (available - children(n).next().map_or(0., natural)).max(least);
                        let needed = natural(c) + if numeric(c) && scale.fract() != 0. { 1. } else { 0. };
                        item = item.w(px(needed.min(room))).flex_shrink_0();
                    } else if i == 0 && aligned_day && track_fits {
                        item = item.w(px(day_label)).flex_shrink_0();
                    } else if i < first
                        && let Some(cols) = flow.columns
                    {
                        item = item.w(px(cols.lead)).flex_shrink_0();
                    } else if cell.flexible {
                        fills = true;
                        item = stretch(item, 1.);
                    } else if heading {
                        item = item.w(px(natural(c) + 1.)).flex_shrink_0();
                    } else if cell.right {
                        values -= 1;
                        if let Some(&w) = flow.columns.and_then(|cols| cols.values.get(values)) {
                            item = item.w(px(w)).flex_shrink_0();
                        }
                    }
                    fills |= c.kind == "Space" || c.number("grow").is_some_and(|g| g > 0.);
                    root = root.child(item);
                }
                if !below.is_empty() {
                    root = div().flex().flex_col().min_w_0().flex_shrink_0().gap(px(m::TIGHT)).child(root).children(below);
                }
            }
            "EmptyState" => {
                // An empty list often shares a window with an editor.
                // Use the space in the well when fitting its illustration.
                let room = flow.empty_height.unwrap_or(height);
                let illustrated = height >= 440. && room >= 8. * m::CONTROL_HEIGHT && width >= 190.;
                root = root.flex_col().items_center().py(px(if shallow || room < 3. * m::CONTROL_HEIGHT {
                    0.
                } else if short {
                    m::TIGHT
                } else {
                    inset
                }));
                if illustrated && !children(n).any(|c| c.kind == "Icon") {
                    let fallback = if self.app_icon.is_empty() { "application" } else { &self.app_icon };
                    root = root.child(art::picture(art::subject(n.string("subject")).unwrap_or(fallback), 48.));
                }
                let mut heading = true;
                for c in children(n) {
                    let mut cell = flow.inside(width);
                    cell.center = true;
                    cell.heading = c.kind == "Text" && heading;
                    cell.headline = cell.heading && c.string("style") == "title" && width >= 240. && height >= 440.;
                    heading &= !cell.heading;
                    let item = draw(c, false, cell);
                    root = root.child(if c.kind == "Text" { item.w_full() } else { item });
                }
                if flow.empty_height.is_some() {
                    root = div().flex().flex_col().min_h(px(room)).flex_shrink_0().child(stretch(div(), 1.)).child(root.flex_shrink_0()).child(stretch(div(), if illustrated { 2. } else { 1. }));
                }
            }
            _ => unreachable!(),
        }
        root
    }
}

#[cfg(test)]
mod language_tests {
    use super::*;

    #[test]
    fn native_tool_width_uses_the_caption_on_the_button() {
        crate::catalog::test_language::in_language("de", || {
            let _lint = olo_kit::lint::Lint::new();
            for (kind, prop, action, caption) in [("TerminalTool", "sheet", "host-agent", "SSH-Agent …"), ("ThemeTool", "operation", "load", "Thema laden")] {
                let mut node = Node { kind: kind.into(), ..Node::default() };
                node.props.insert(prop.into(), action.into());
                assert_eq!(natural(&node), button_width_of(caption.to_owned(), false));
            }
        });
    }
}
