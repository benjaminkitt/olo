//! Inert rows in an app preview. Use captions and glyphs from the live
//! controls. Nothing on this surface owns a focus target or dispatches a command.

use super::*;

/// Moves words back to the edge of a control's frame. `text()` leaves 4 pt
/// before them, and a frame stands 1 pt inside its cell.
pub(super) const EDGE: f32 = -3.;

#[derive(Hash, Clone)]
pub(super) enum Mark {
    Icon(&'static str),
    Tool(&'static str, bool),
    VectorTool(&'static str, &'static str, bool),
    BitmapTool(&'static str, &'static str, bool),
    Text(String),
    /// A label of the app's own. It ends in an ellipsis where the row does.
    Words(String),
    /// A plain caption aligned with the text inside a field beneath it.
    FieldLabel(String),
    Field(String),
    Entry(String),
    Hint(&'static str, &'static str),
    Search(&'static str, &'static str),
    Filter(&'static str, &'static str),
    DisabledAction(&'static str),
    Action(&'static str),
    NavigationAction(olo_kit::SharedString),
    /// A button of the app's own, and whether it can be pressed there.
    Button(String, bool),
    Toggle(&'static str, bool),
    /// A check box of the app's own.
    Check(String, bool),
    Line,
    Space,
    Group(Vec<Self>),
}

impl Mark {
    pub(super) fn append(self, items: &mut Vec<Self>) {
        match self {
            Self::Group(children) => {
                for child in children {
                    child.append(items);
                }
            }
            mark => items.push(mark),
        }
    }

    fn width(&self) -> f32 {
        match self {
            Self::Text(s) | Self::Words(s) | Self::FieldLabel(s) => measure(s) + 2. * m::TIGHT,
            Self::Field(s) | Self::Entry(s) => (measure(s) + 2. * m::SPACING).max(48.),
            Self::Hint(..) => 48.,
            Self::Search(_, short) => measure(short) + m::LIST_ROW + 2. * m::SPACING,
            Self::Filter(_, s) => measure(s) + m::SPACING + olo_kit::widgets::MENU_MARK_ROOM,
            Self::DisabledAction(s) => (measure(s) + 2. * m::SPACING).max(96.),
            Self::Action(s) => action_width(s),
            Self::Button(s, _) => action_width(s),
            Self::NavigationAction(s) => olo_kit::widgets::button_width_of(s.clone(), false),
            Self::Toggle(s, _) => toggle_width(s),
            Self::Check(s, _) => toggle_width(s),
            Self::Space | Self::Line => m::TIGHT,
            _ => m::CONTROL_HEIGHT,
        }
    }

    fn paint(&self, g: &mut Painter, cell: Rect, p: &Palette) {
        let ink = style::c(p.panel_text);
        let center = style::Align::Center;
        match self {
            Self::Space | Self::Group(_) => {}
            Self::Line => style::vline(g, cell.center().x, cell.top() + px(m::TIGHT), cell.bottom() - px(m::TIGHT), style::c(p.control_border)),
            Self::Icon(icon) => {
                icons::paint(g, style::snap_centred(g, cell.center(), 16., 16.), icon);
            }
            Self::VectorTool(key, label, on) | Self::BitmapTool(key, label, on) => {
                let vector = matches!(self, Self::VectorTool(..));
                if *on {
                    let plate = style::inset(g, cell, 1.);
                    style::selection_plate(g, plate.dilate(-px(m::SELECTION_PAD)), p);
                }
                if vector {
                    olo_draw::paint_tool(g, cell, key);
                } else {
                    olo_paint::paint_tool(g, cell, key);
                }
                g.agent(olo_kit::agent::Node { role: "Button", name: Some((*label).into()), checked: Some(*on), enabled: false, clickable: false, bounds: cell, ..Default::default() });
            }
            Self::Tool(glyph, on) => {
                if *on {
                    style::selection_plate(g, cell.dilate(-px(m::SELECTION_PAD)), p);
                }
                text(g, cell, glyph, center, true, ink);
            }
            Self::Text(s) | Self::FieldLabel(s) => {
                let area = if matches!(self, Self::FieldLabel(_)) { style::snap(g, cell.inset(px(1.))) } else { cell };
                text(g, area, s, style::Align::Left, false, ink);
                describe(g, cell, "Label", s, None);
            }
            // It starts where a field's frame does in the row above or
            // below, and its bounds are those of its line.
            Self::Words(s) => {
                text(g, slice(cell, true, EDGE, f32::from(cell.size.width) - EDGE), s, style::Align::Left, false, ink);
                let above = (f32::from(cell.size.height) - m::LABEL_ROW).max(0.) * 0.5;
                describe(g, slice(cell, false, above, m::LABEL_ROW), "Label", s, None);
            }
            Self::Search(full, short) => {
                let frame = style::snap(g, cell.inset(px(1.)));
                style::fill_rect(g, frame, style::c(p.panel_background));
                g.with_element_opacity(Some(olo_kit::widgets::DISABLED_OPACITY), |g| style::sunken(g, frame, p, false));
                let ink = style::disabled_text(p);
                let glass = point(frame.left() + px(m::TEXT_INSET + 5.), frame.center().y - px(1.));
                g.paint_sector(glass, px(3.25), px(4.75), 0., std::f32::consts::TAU, ink);
                g.paint_segment(glass + point(px(3.), px(3.)), glass + point(px(6.5), px(6.5)), px(1.75), true, ink);
                let room = f32::from(frame.size.width) - m::LIST_ROW;
                let hint = if room >= measure(full) + 8. { full } else { short };
                text(g, slice(frame, true, m::LIST_ROW, room), hint, style::Align::Left, false, ink);
                describe(g, frame, "TextInput", full, None);
            }
            Self::Filter(name, s) => {
                let frame = style::snap(g, cell.inset(px(1.)));
                g.with_element_opacity(Some(olo_kit::widgets::DISABLED_OPACITY), |g| style::raised(g, frame, p));
                let ink = style::disabled_text(p);
                let room = f32::from(frame.size.width) - olo_kit::widgets::MENU_MARK_ROOM;
                text(g, slice(frame, true, 0., room), s, style::Align::Left, false, ink);
                olo_kit::widgets::list::sort_arrow(g, frame.left() + px(room), frame.center().y, false, ink);
                describe(g, frame, "ComboBox", name, Some(s));
            }
            // Process actions require a selection. The sample list is read-only.
            Self::DisabledAction(s) => disabled_action(g, cell, p, s),
            Self::Action(s) => action(g, cell, p, s),
            Self::Button(s, true) => action(g, cell, p, s),
            Self::Button(s, false) => disabled_action(g, cell, p, s),
            Self::NavigationAction(s) => {
                use olo_kit::widgets::{ControlState, button_face};
                let frame = style::snap(g, cell.inset(px(1.)));
                button_face(g, frame, ControlState { enabled: true, ..Default::default() });
                text(g, frame, s.as_str(), center, false, style::c(p.control_text));
                describe(g, frame, "Button", s.as_str(), None);
            }
            Self::Toggle(s, on) => toggle(g, cell, p, s, *on),
            Self::Check(s, on) => toggle(g, cell, p, s, *on),
            Self::Field(s) | Self::Entry(s) => field(g, cell, p, s, None),
            Self::Hint(full, short) => field(g, cell, p, full, Some(short)),
        }
    }
}

fn field(g: &mut Painter, cell: Rect, p: &Palette, value: &str, compact: Option<&str>) {
    let frame = style::snap(g, cell.inset(px(1.)));
    style::fill_rect(g, frame, style::c(p.document_background));
    style::sunken(g, frame, p, false);
    let (label, ink) = if let Some(short) = compact {
        let Some(hint) = [value, short].into_iter().find(|s| px(measure(s) + 8.) <= frame.size.width) else { return };
        (hint, style::secondary_on(p, p.document_background))
    } else {
        (value, style::c(p.document_text))
    };
    text(g, frame, label, style::Align::Left, false, ink);
    describe(g, frame, "Label", label, None);
}

pub(super) fn action(g: &mut Painter, cell: Rect, p: &Palette, label: &str) {
    let frame = style::snap(g, cell.inset(px(1.)));
    style::raised(g, frame, p);
    text(g, frame, label, style::Align::Center, false, style::c(p.panel_text));
    describe(g, frame, "Button", label, None);
}

fn disabled_action(g: &mut Painter, cell: Rect, p: &Palette, label: &str) {
    use olo_kit::widgets::{ControlState, DISABLED_OPACITY, button_face};
    let frame = style::snap(g, cell.inset(px(1.)));
    let fade = !p.is_dark();
    g.with_element_opacity(fade.then_some(DISABLED_OPACITY), |g| {
        button_face(g, frame, ControlState { enabled: fade, ..Default::default() });
        text(g, frame, label, style::Align::Center, false, if fade { style::c(p.control_text) } else { style::disabled_text(p) });
    });
    describe(g, frame, "Button", label, None);
}

fn action_width(label: &str) -> f32 {
    (measure(label) + 2. * m::SPACING).max(42.)
}

fn toggle_width(label: &str) -> f32 {
    m::LIST_ROW + measure(label) + 2. * m::TIGHT
}

pub(super) fn toggle(g: &mut Painter, row: Rect, p: &Palette, label: &str, checked: bool) {
    let cell = slice(row, true, 0., m::LIST_ROW);
    let frame = style::snap_centred(g, cell.center(), m::MARK_SIZE, m::MARK_SIZE);
    olo_kit::widgets::check_box_look(g, frame, p, checked);
    text(g, slice(row, true, m::LIST_ROW, f32::from(row.size.width) - m::LIST_ROW), label, style::Align::Left, false, style::c(p.panel_text));
    g.agent(olo_kit::agent::Node { role: "CheckBox", name: Some(label.to_owned().into()), checked: Some(checked), enabled: false, clickable: false, bounds: row, ..Default::default() });
}

const TOOL: f32 = m::CONTROL_HEIGHT + 2.;

pub(super) fn rail_width(items: &[Mark], b: Rect) -> f32 {
    let rows = (f32::from(b.size.height) / TOOL) as usize;
    if rows >= items.len() {
        TOOL
    } else if rows >= items.len().div_ceil(2) {
        2. * TOOL
    } else {
        0.
    }
}

pub(super) fn rail(g: &mut Painter, b: Rect, p: &Palette, items: &[Mark]) {
    // Draw and Paint both fill the first column before starting the second.
    let columns = (f32::from(b.size.width) / TOOL) as usize;
    if columns == 0 || items.is_empty() {
        return;
    }
    let rows = items.len().div_ceil(columns);
    olo_kit::review::own_grid(g, b);
    for (i, mark) in items.iter().enumerate() {
        let cell = slice(slice(b, true, (i / rows) as f32 * TOOL, TOOL), false, (i % rows) as f32 * TOOL, TOOL);
        mark.paint(g, cell, p);
    }
}

// Icons have their own pitch. Leave a kit gap between adjacent fields,
// captions and buttons, including when a formula entry takes the spare room.
fn gap(left: &Mark, right: &Mark) -> f32 {
    match (left, right) {
        (Mark::Space | Mark::Line, _) | (_, Mark::Space | Mark::Line) | (Mark::Icon(_) | Mark::Tool(..), Mark::Icon(_) | Mark::Tool(..)) => 0.,
        _ => m::TIGHT,
    }
}

pub(super) fn width(items: &[Mark]) -> f32 {
    items.iter().map(Mark::width).sum::<f32>() + items.windows(2).map(|pair| gap(&pair[0], &pair[1])).sum::<f32>()
}

// Keep the buttons or checkboxes in an inspector Row together when they
// fit. A translated caption can move the next control to a second line.
pub(super) fn controls(g: &mut Painter, b: Rect, p: &Palette, items: &[Mark]) -> f32 {
    layout_controls(b, items, |item, cell| item.paint(g, cell, p))
}

pub(super) fn control_height(b: Rect, items: &[Mark]) -> f32 {
    layout_controls(b, items, |_, _| {})
}

fn layout_controls(b: Rect, items: &[Mark], mut draw: impl FnMut(&Mark, Rect)) -> f32 {
    let width = f32::from(b.size.width);
    // Wrapped captions use label rows. Buttons and marks need room for
    // their frames and a gap before the next row.
    let captions = items.iter().all(|item| matches!(item, Mark::Text(_) | Mark::Words(_)));
    let (height, gap) = if captions { (m::LABEL_ROW, 0.) } else { (m::CONTROL_HEIGHT, m::TIGHT) };
    let (mut left, mut top) = (0., 0.);
    for item in items {
        let w = item.width().min(width);
        if left + w > width {
            top += height + gap;
            left = 0.;
        }
        if top + height > f32::from(b.size.height) {
            break;
        }
        draw(item, slice(slice(b, false, top, height), true, left, w));
        left += w + if matches!(item, Mark::NavigationAction(_)) { m::SPACING } else { m::TIGHT };
    }
    top + height
}

// Keep a visible prefix in command order. Reserve the native menu button
// before fitting the last visible action, including for menu-only commands.
pub(super) fn toolbar(g: &mut Painter, b: Rect, p: &Palette, labels: &[&'static str], mut menu: bool) {
    use olo_kit::widgets::{MENU_MARK_ROOM, list::sort_arrow};

    let draw = |g: &mut Painter, cell: Rect, label: &'static str, popup: bool| {
        let frame = style::snap(g, cell.inset(px(1.)));
        let mark = if popup && frame.size.width >= px(2. * MENU_MARK_ROOM) { MENU_MARK_ROOM } else { 0. };
        let center = frame.center();
        let ink = style::c(p.panel_text);
        style::raised(g, frame, p);
        style::label_fit(g, center.x - px(mark / 2.), center.y, style::Align::Center, label, style::PLAIN_SIZE, style::ui_font(FontWeight::NORMAL), ink, frame.size.width - px(mark + m::TIGHT));
        if mark > 0. {
            let x = style::snap_coord(g, frame.right() - px(mark));
            sort_arrow(g, x, center.y, false, ink);
        }
        describe(g, frame, "Button", label, None);
    };
    let more = Button::new("More").menu().min_width(0.).natural_width();
    let width = f32::from(b.size.width);
    let mut left = 0.;
    for (i, &label) in labels.iter().enumerate() {
        let w = Button::new(olo_kit::SharedString::new(label)).min_width(0.).natural_width();
        let reserve = if i + 1 < labels.len() || menu { more + m::SPACING } else { 0. };
        if left + w + reserve > width {
            menu = true;
            break;
        }
        draw(g, slice(b, true, left, w), label, false);
        left += w + m::SPACING;
    }
    if menu {
        draw(g, slice(b, true, left, more.min(width - left)), tr("More"), true);
    }
}

// Activity keeps Search and Tree on one line. Move the filter menus
// together to a second row, or fold them first in a short comparison.
fn split_filters(items: &[Mark], room: f32) -> bool {
    items.iter().any(|m| matches!(m, Mark::Filter(..))) && items.iter().find(|m| matches!(m, Mark::Search(..))).is_some_and(|search| width(items) - search.width() + 220. > room)
}

pub(super) fn bar_height(b: Rect, items: &[Mark]) -> f32 {
    let room = f32::from(b.size.width) - 2. * m::SPACING;
    if items.iter().all(|m| matches!(m, Mark::DisabledAction(_))) && width(items) > room {
        return control_height(slice(b, true, m::SPACING, room.max(0.)), items) + 2. * m::TIGHT;
    }
    if b.size.height >= px(6. * m::TOOLBAR_HEIGHT) && split_filters(items, room) { 2. * m::TOOLBAR_HEIGHT } else { m::TOOLBAR_HEIGHT }
}

pub(super) fn bar(g: &mut Painter, row: Rect, p: &Palette, items: &[Mark], height: f32) {
    let room = f32::from(row.size.width);
    if split_filters(items, room) {
        let (filters, first): (Vec<_>, Vec<_>) = items.iter().cloned().partition(|m| matches!(m, Mark::Filter(..)));
        paint(g, row, p, &first);
        if height > m::TOOLBAR_HEIGHT {
            paint(g, slice(row, false, m::TOOLBAR_HEIGHT, m::CONTROL_HEIGHT), p, &filters);
        }
    } else if items.iter().all(|m| matches!(m, Mark::DisabledAction(_))) {
        let start = (room - width(items)).max(0.);
        let buttons = slice(slice(row, true, start, room - start), false, 0., height - 2. * m::TIGHT);
        controls(g, buttons, p, items);
    } else {
        paint(g, row, p, items);
    }
}

pub(super) fn paint(g: &mut Painter, b: Rect, p: &Palette, items: &[Mark]) {
    if b.size.height < px(m::LABEL_ROW) {
        return;
    }
    let b = slice(b, false, 0., m::CONTROL_HEIGHT.min(f32::from(b.size.height)));
    // The toolbar icons follow the strip's grid independently of the
    // inspector and the OTalk controls above the sample.
    if items.iter().any(|m| matches!(m, Mark::Icon(_))) {
        olo_kit::review::own_grid(g, b);
    }
    let extra = (f32::from(b.size.width) - width(items)).max(0.);
    let width = f32::from(b.size.width);
    let gaps = items.iter().filter(|m| matches!(m, Mark::Entry(_) | Mark::Hint(..) | Mark::Search(..) | Mark::Space)).count().max(1);
    let mut next = 0.;
    for (i, mark) in items.iter().enumerate() {
        if i > 0 {
            next += gap(&items[i - 1], mark);
        }
        let mut w = mark.width() + if matches!(mark, Mark::Entry(_) | Mark::Hint(..) | Mark::Search(..) | Mark::Space) { extra / gaps as f32 } else { 0. };
        if matches!(mark, Mark::Words(_)) && width - next >= 2. * m::CONTROL_HEIGHT {
            w = w.min(width - next);
        }
        if next + w > width + 0.01 {
            break;
        }
        mark.paint(g, slice(b, true, next, w), p);
        next += w;
    }
}
