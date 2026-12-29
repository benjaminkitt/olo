//! Keep the same otalk control and callback when a row of choices folds.

use super::{Node, Props, Window, art, platform};
use crate::bridge::gestures::{Guard, Picker, PopupButton, buttons, caption as label, current_tab};
use olo_kit::{
    ClickEvent, Corner, Cx, Element, IntoElement as _, Menu, SharedString, Styled as _, menu, metrics as m, px,
    widgets::{Button, MenuField, Segment, SegmentedControl, button_width_of, segmented_width},
};
use serde_json::Value;
use std::sync::Arc;

fn available(n: &Node, room: f32) -> f32 {
    room.min(n.number("max_width").unwrap_or(room)).min(n.number("width").unwrap_or(room)).max(1.)
}

fn options(n: &Node) -> impl Iterator<Item = &str> {
    n.props.get("options").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str)
}

fn choice_labels(n: &Node) -> Vec<SharedString> {
    options(n).map(|s| s.to_owned().into()).collect()
}

pub(super) fn menu_width(n: &Node) -> f32 {
    let width = MenuField::new(n.key.clone(), choice_labels(n), n.usize("chosen")).natural_width();
    available(n, width)
}

fn field_name(n: &Node, fallback: &'static str) -> SharedString {
    if n.label().is_empty() { fallback.into() } else { n.label().to_owned().into() }
}

pub(super) fn choices(n: &Node, flow: super::layout::Flow<'_>, cx: &mut Cx<Window>) -> Element {
    let room = available(n, flow.width);
    let labels = choice_labels(n);
    let chosen = n.usize("chosen");
    let enabled = !labels.is_empty() && n.callbacks.contains_key("change");
    let segments = match n.string("presentation") {
        "menu" => false,
        "segments" => true,
        _ => labels.len() <= 4,
    };
    let key = n.key.clone();
    let selection = Arc::new(Picker { caption: n.label().to_owned(), chosen, options: labels.clone() });
    let change = cx.listener(move |w: &mut Window, i: &usize, cx| {
        cx.stop_propagation();
        if w.component_node(&key).is_some() {
            w.invoke_guarded(&key, "change", vec![(*i).into()], Guard::Picker(selection.clone()), cx);
        }
    });
    if segments && !labels.is_empty() {
        let items: Vec<_> = labels.iter().cloned().map(Segment::new).collect();
        let width = segmented_width(&items);
        if width <= room {
            let control = SegmentedControl::new(n.key.clone(), items, chosen).width(width).enabled(enabled).on_choose(change).into_element();
            let icon = n.props.get("subjects").and_then(|list| list.get(chosen)).and_then(Value::as_str).and_then(art::subject);
            if let Some(icon) = icon.filter(|_| width + m::SPACING + 28. <= room) {
                return art::alongside(control, icon, 28.).w(px(width + m::SPACING + 28.));
            }
            return control;
        }
    }
    let field = MenuField::new(n.key.clone(), labels, chosen).name(field_name(n, "Choices")).enabled(enabled).on_change(change);
    // A wrapping toolbar reserves room for segments on the current line.
    // Its menu can move to the next line with the longest option intact.
    let width = field.natural_width().min(available(n, flow.limit.unwrap_or(flow.width)));
    field.width(width).into_element()
}

fn action(button: &Node) -> Option<&'static str> {
    ["press", "double_press"].into_iter().find(|event| button.callbacks.contains_key(*event))
}

enum Dispatch {
    Button(&'static str),
    Tool((u32, u32), Arc<platform::TerminalTarget>),
    Personal(Arc<platform::rex_tools::Request>),
}

// A fresh render assigns new callback IDs. Keep the source keys and
// check the current control when the user chooses a command.
struct Command {
    key: String,
    label: SharedString,
    event: Option<Dispatch>,
    selected: bool,
}

impl Command {
    fn new(button: &Node) -> Self {
        Self { key: button.key.clone(), label: label(button).to_owned().into(), event: action(button).map(Dispatch::Button), selected: button.flag("selected") }
    }

    fn entries(parent: &Node, kept: usize, w: &Window) -> Vec<Self> {
        let toolbar = parent.kind == "Toolbar";
        parent
            .children
            .iter()
            .filter(|n| !n.flag("away") && (n.kind == "Button" || toolbar && matches!(n.kind.as_str(), "TerminalTool" | "RexHostTool" | "RexSessionTool" | "RexSetupTool")))
            .skip(kept)
            .map(|n| {
                if n.kind == "Button" {
                    return Self::new(n);
                }
                let event = w
                    .controls
                    .platform
                    .terminal_target(n)
                    .map(|target| Dispatch::Tool((parent.start, parent.end), Arc::new(target)))
                    .or_else(|| platform::rex_tools::Request::from_menu(w, parent, n).map(|r| Dispatch::Personal(Arc::new(r))));
                Self { key: n.key.clone(), label: platform::terminal_title(n).into(), selected: false, event }
            })
            .collect()
    }

    fn invoke(&self, w: &mut Window, parent: &str, kind: &'static str, caption: &str, tab: Option<&str>, cx: &mut Cx<Window>) {
        let event = match &self.event {
            Some(Dispatch::Button(event)) => *event,
            Some(Dispatch::Personal(request)) => {
                if !olo_kit::agent::invoking() {
                    w.controls.platform.choose_tool(platform::MenuTool::Personal(request.clone()), cx);
                }
                return;
            }
            Some(Dispatch::Tool(origin, target)) => {
                let choice = platform::ToolChoice { parent: parent.to_owned(), caption: caption.to_owned(), origin: *origin, key: self.key.clone(), target: target.clone(), revision: w.revision_id() };
                // The provider must see the agent flag on a scripted call.
                if olo_kit::agent::invoking() {
                    choice.invoke(w, cx);
                } else {
                    w.controls.platform.choose_tool(platform::MenuTool::Terminal(choice), cx);
                }
                return;
            }
            None => return,
        };
        let item = PopupButton { parent: parent.into(), kind, caption: caption.into(), tab: tab.map(str::to_owned), label: self.label.clone(), selected: self.selected, event };
        if w.component_node(parent).is_some() {
            w.invoke_guarded(&self.key, event, Vec::new(), Guard::Button(Box::new(item)), cx);
        }
    }
}

/// A toolbar of ordinary commands can use the kit's smaller labels
/// without shrinking the hit targets. Keep fields and custom gestures
/// in the row where their own layout rules apply.
#[derive(Clone, Copy)]
pub(super) enum Compact {
    Labels,
    Small,
    More(usize),
}

// Use the same precedence as dimensions() and padding(). A Space still
// reserves its margins when its flexible width reaches zero.
fn sides(n: &Node, all: &str, both: &str, left: &str, right: &str, default: f32) -> (f32, f32) {
    let x = n.number(both).or_else(|| n.number(all)).unwrap_or(default);
    (n.number(left).unwrap_or(x), n.number(right).unwrap_or(x))
}

pub(super) fn explicit_width(child: &Node) -> bool {
    ["width", "min_width", "max_width", "fill_width", "grow", "shrink"].iter().any(|key| child.props.contains_key(*key))
}

pub(super) fn margins(n: &Node, default: f32) -> (f32, f32) {
    sides(n, "margin", "margin_x", "margin_left", "margin_right", default)
}

fn inset_pair(n: &Node, (first, last): (f32, f32)) -> f32 {
    let border = if n.color("border").is_some() { n.number("border_width").unwrap_or(1.) } else { 0. };
    first + last + 2. * border
}

pub(super) fn inset(n: &Node) -> f32 {
    inset_pair(n, sides(n, "pad", "pad_x", "pad_left", "pad_right", 0.))
}

pub(super) fn vertical_inset(n: &Node) -> f32 {
    inset_pair(n, sides(n, "pad", "pad_y", "pad_top", "pad_bottom", 0.))
}

pub(super) fn compact_toolbar(n: &Node, width: f32, gap: f32, short: bool) -> Option<Compact> {
    if n.kind != "Toolbar" || n.flag("hidden") || n.flag("secret") {
        return None;
    }
    let mut full = 0.;
    let mut small = 0.;
    let mut count = 0;
    let mut kept = 0;
    let mut overflow = short;
    let mut tools = false;
    let more = Button::new("More").menu().natural_width();
    for child in n.children.iter().filter(|child| !child.flag("away") && !matches!(child.kind.as_str(), "Title" | "WindowStyle" | "Commands")) {
        if explicit_width(child) || inset(child) > 0. {
            return None;
        }
        let (left, right) = margins(child, 0.);
        full += left + right;
        small += left + right;
        if child.kind == "Space" {
            full += gap;
            continue;
        }
        let before = if count == 0 { 0. } else { gap };
        count += 1;
        match child.kind.as_str() {
            "Button" => {
                let text = short_label(child);
                let button = Button::new(text.to_owned()).min_width(compact_minimum(text));
                full += before + button.natural_width();
                small += before + button.small().natural_width();
            }
            "TerminalTool" | "RexHostTool" | "RexSessionTool" | "RexSetupTool" => {
                // Native buttons keep the provider's full title and pitch.
                full += before + Button::new(platform::terminal_title(child)).natural_width();
                tools = true;
            }
            _ => return None,
        }
        if full + gap + more <= width {
            kept = count;
        }
        overflow &= !matches!(child.string("kind"), "main" | "destructive")
            && !child.flag("hidden")
            && !child.flag("secret")
            && !child.flag("focus")
            && !child.callbacks.contains_key("double_press")
            && !super::gestures::enabled(child);
    }
    if count < 2 {
        return None;
    }
    if full <= width {
        return Some(Compact::Labels);
    }
    if !tools && small <= width {
        return Some(Compact::Small);
    }
    (overflow && more <= width).then_some(Compact::More(kept))
}

pub(super) fn short_label(n: &Node) -> &str {
    let short = n.string("short");
    if short.trim().is_empty() { label(n) } else { short }
}

pub(super) fn compact_minimum(label: &str) -> f32 {
    if label.chars().take(2).count() == 1 { m::CONTROL_HEIGHT } else { 2. * m::CONTROL_HEIGHT }
}

pub(super) fn menu(n: &Node, room: f32, cx: &mut Cx<Window>) -> Element {
    popup(n, "CommandMenu", 0, available(n, room), cx)
}

pub(super) fn remaining(n: &Node, kept: usize, room: f32, cx: &mut Cx<Window>) -> Element {
    popup(n, "Toolbar", kept, room, cx)
}

fn popup(n: &Node, kind: &'static str, kept: usize, room: f32, cx: &mut Cx<Window>) -> Element {
    let key = n.key.clone();
    let caption = label(n).to_owned();
    let title = if kind == "Toolbar" { olo_kit::words::tr("More").to_owned() } else { caption.clone() };
    // The kit fits a plain button's caption. A disclosure button needs
    // room for the entire caption and its triangle.
    let mut button = Button::new(title.clone()).menu();
    if button.natural_width() > room {
        button = Button::new(title.clone()).max_width(room);
    }
    button
        .id(n.key.clone())
        // A folded toolbar still shows which disabled choice is checked.
        .enabled(if kind == "Toolbar" { !n.flag("disabled") } else { buttons(n).any(|item| action(item).is_some()) })
        .on_click(cx.listener(move |w: &mut Window, e: &ClickEvent, cx| {
            if !e.standard_click() {
                return;
            }
            cx.stop_propagation();
            let Some(node) = w.component_node(&key).filter(|node| node.kind == kind && label(node) == caption) else { return };
            let entries = Command::entries(node, kept, w);
            let mut popup = Menu::new(title.clone());
            for item in &entries {
                popup = popup.item(item.label.clone(), format!("otalk:{}", item.key)).checked(item.selected).enabled(item.event.is_some());
            }
            let parent = key.clone();
            let caption = caption.clone();
            let revision = w.revision_id();
            let choose = cx.listener(move |w: &mut Window, command: &str, cx| {
                if w.revision_id() == revision
                    && let Some(key) = command.strip_prefix("otalk:")
                    && let Some(item) = entries.iter().find(|item| item.key == key)
                {
                    item.invoke(w, &parent, kind, &caption, None, cx);
                }
            });
            let bounds = cx.listener_bounds();
            menu::popup(cx, popup, bounds, Corner::BottomLeft, choose);
        }))
        .into_element()
}

pub(super) fn tabs(n: &Node, room: f32, cx: &mut Cx<Window>) -> Option<Element> {
    let count = buttons(n).count();
    if count == 0 {
        return None;
    }
    // The bar gives each tab the same cap. A short title cannot lend
    // its spare space to the longest one.
    if count <= 5 {
        let cap = (room - m::SPACING * (count - 1) as f32) / count as f32;
        if buttons(n).all(|tab| button_width_of(label(tab).to_owned(), false) <= cap) {
            return None;
        }
    }
    let mut tabs = Vec::new();
    let mut selected = usize::MAX;
    let mut current = String::new();
    for button in buttons(n) {
        let item = Command::new(button);
        if item.selected {
            current = item.label.to_string();
            if item.event.is_some() {
                selected = tabs.len();
            }
        }
        if item.event.is_some() {
            tabs.push(item);
        }
    }
    let parent = n.key.clone();
    let caption = n.label().to_owned();
    let active = current_tab(n).map(str::to_owned);
    let field = MenuField::new(parent.clone(), tabs.iter().map(|item| item.label.clone()).collect(), selected)
        .name(field_name(n, "Tabs"))
        .empty(current)
        .enabled(!tabs.is_empty())
        .opens_below()
        .notify_reselect(true)
        .on_change(cx.listener(move |w: &mut Window, index: &usize, cx| {
            cx.stop_propagation();
            if let Some(tab) = tabs.get(*index) {
                tab.invoke(w, &parent, "TabBar", &caption, active.as_deref(), cx);
            }
        }));
    Some(field.width(room).into_element())
}
