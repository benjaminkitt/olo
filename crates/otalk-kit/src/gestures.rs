//! Context choices, keyboard moves and pointer drops use the window's
//! current controls. An item being moved never enters a platform drag,
//! the clipboard, a menu command or the session snapshot.

use super::{Message, Window, button_action};
use crate::controls::Props as _;
use olo_kit::{
    ClickEvent, CursorStyle, Cx, Element, InteractiveElement as _, KeyDownEvent, Menu, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels, Point, SharedString, Styled as _, menu,
    style, theme,
};
use otalk_lang::{
    facts::fingerprint,
    library::{MAX_CONTEXT_ITEMS, valid_context_label, valid_drag_text},
};
use otalk_runtime::{Node, View};
use serde_json::{Value, json};
use std::sync::Arc;

#[derive(Default)]
pub(crate) struct Gestures {
    held: Option<Held>,
    serial: u64,
    sources: bool,
}

struct Held {
    key: String,
    text: String,
    at: Option<Point<Pixels>>,
    moving: bool,
}

fn accepts(node: &Node) -> bool {
    !matches!(node.kind.as_str(), "Title" | "WindowStyle") && !node.flag("away") && !node.flag("secret") && !node.flag("disabled") && !node.flag("hidden")
}

// A disabled container has no live callbacks. Its descendants can
// still have a drag property, which also needs to stay out of menus.
pub(crate) fn prepare(nodes: &mut [Node], active: bool) {
    for node in nodes {
        let active = active && accepts(node);
        if !active || (node.props.contains_key("drag") && !valid_drag_text(node.string("drag"))) {
            node.props.remove("drag");
        }
        if !active || (node.props.contains_key("context") && choices(node).is_none()) {
            node.props.remove("context");
            node.callbacks.remove("choose");
        }
        if !active {
            node.callbacks.remove("drop");
        }
        prepare(&mut node.children, active);
    }
}

fn source(node: &Node) -> Option<&str> {
    let text = node.string("drag");
    (valid_drag_text(text) && accepts(node)).then_some(text)
}

fn choices(node: &Node) -> Option<&[Value]> {
    if !node.callbacks.contains_key("choose") || !accepts(node) {
        return None;
    }
    let labels = node.props.get("context")?.as_array()?;
    (!labels.is_empty() && labels.len() <= MAX_CONTEXT_ITEMS && labels.iter().all(|v| v.as_str().is_some_and(valid_context_label))).then_some(labels)
}

pub(crate) fn enabled(node: &Node) -> bool {
    (node.callbacks.contains_key("drop") && accepts(node)) || choices(node).is_some() || source(node).is_some()
}

fn code(node: &Node) -> u64 {
    fingerprint([node.kind.as_bytes(), node.key.as_bytes()])
}

fn action(node: &Node, verb: &str) -> String {
    format!("otalk-item:{:016x}:{verb}", code(node))
}

fn choice(node: &Node, index: usize, label: &str) -> String {
    action(node, &format!("choose:{index}:{:016x}", fingerprint([label.as_bytes()])))
}

pub(crate) struct Picker {
    pub(crate) caption: String,
    pub(crate) chosen: usize,
    pub(crate) options: Vec<SharedString>,
}

impl Picker {
    fn matches(&self, node: &Node, index: usize) -> bool {
        index < self.options.len()
            && node.kind == "Choices"
            && !node.flag("away")
            && !node.flag("disabled")
            && node.callbacks.contains_key("change")
            && node.label() == self.caption
            && node.usize("chosen") == self.chosen
            && node.props.get("options").and_then(Value::as_array).is_some_and(|options| options.iter().map(Value::as_str).eq(self.options.iter().map(|s| Some(s.as_str()))))
    }
}

pub(crate) fn caption(node: &Node) -> &str {
    node.menu_caption()
}

pub(crate) fn buttons(parent: &Node) -> impl Iterator<Item = &Node> {
    let tabs = parent.kind == "TabBar";
    parent.children.iter().filter(move |n| n.kind == "Button" && !n.flag("away") && (!tabs || n.props.contains_key("selected")))
}

pub(crate) fn current_tab(parent: &Node) -> Option<&str> {
    if parent.kind != "TabBar" {
        return None;
    }
    buttons(parent).find(|n| n.flag("selected")).map(|n| n.key.as_str())
}

pub(crate) struct PopupButton {
    pub(crate) parent: String,
    pub(crate) kind: &'static str,
    pub(crate) caption: String,
    pub(crate) tab: Option<String>,
    pub(crate) label: SharedString,
    pub(crate) selected: bool,
    pub(crate) event: &'static str,
}

impl PopupButton {
    fn matches(&self, parent: &Node, key: &str) -> bool {
        parent.key == self.parent
            && parent.kind == self.kind
            && !parent.flag("away")
            && !parent.flag("disabled")
            && caption(parent) == self.caption
            && current_tab(parent) == self.tab.as_deref()
            && buttons(parent)
                .any(|button| button.key == key && !button.flag("disabled") && self.label == caption(button) && self.selected == button.flag("selected") && button_action(button) == Some(self.event))
    }
}

/// A simulated Activity sidebar may send a page name only while its
/// original model and navigation control are still available.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct SampleSection {
    model: (u32, u32),
    navigation: Option<(u32, u32)>,
}

impl SampleSection {
    pub(crate) fn new(target: &Node) -> Option<Self> {
        if !accepts(target) || !target.callbacks.contains_key("change") {
            return None;
        }
        let navigation = match target.kind.as_str() {
            "ActivityBrowser" => None,
            "MonitorModel" => {
                let nav = target.children.iter().take(256).find(|n| n.kind == "MonitorNavigation" && accepts(n))?;
                Some((nav.start, nav.end))
            }
            _ => return None,
        };
        Some(Self { model: (target.start, target.end), navigation })
    }
}

// A render queued before a gesture may replace a menu item or change
// which record a drag source represents. Check again at delivery.
pub(crate) enum Guard {
    Other,
    Field(Option<(u32, u32)>),
    Choice(String),
    Source(String),
    Table(u64),
    Breakdown(BreakdownPick),
    Item(Box<crate::controls::lists::Target>),
    Matrix((u32, u32), Box<olo_kit::widgets::ToggleChange>),
    Plane((u32, u32)),
    SampleSection(SampleSection),
    Picker(Arc<Picker>),
    Theme(Arc<crate::controls::platform::ThemeTarget>),
    Button(Box<PopupButton>),
    DefaultButton(Box<Node>),
}

impl Guard {
    pub(crate) fn resolve(&self, target: &Node, args: &mut [Value], view: &View) -> bool {
        match self {
            Self::Other => true,
            Self::SampleSection(origin) => SampleSection::new(target) == Some(*origin) && matches!(args, [Value::String(name)] if olo_activity::monitor_section(name)),
            Self::Plane(origin) => target.kind == "ColorPicker" && target.flag("plane") && !target.flag("disabled") && !target.flag("away") && *origin == (target.start, target.end),
            Self::Matrix(origin, edit) => *origin == (target.start, target.end) && crate::controls::toggle_matrix::resolve(target, edit, args),
            Self::Field(origin) => matches!(target.kind.as_str(), "Stepper" | "DatePicker") && crate::worker::input_origin(target) == *origin,
            Self::Choice(label) => option(target, args) == Some(label),
            Self::Source(key) => args.first().and_then(Value::as_str).is_some_and(|text| view.walk().any(|n| n.key == *key && source(n) == Some(text))),
            Self::Breakdown(pick) => args.first().is_some_and(|argument| pick.current(target, argument)),
            Self::Item(item) => args.is_empty() && item.current(target, view),
            Self::Table(order) => target.kind == "DataTable" && target.props.get("order_revision").and_then(Value::as_u64) == Some(*order),
            Self::Picker(picker) => args.first().and_then(Value::as_u64).and_then(|i| usize::try_from(i).ok()).is_some_and(|i| picker.matches(target, i)),
            Self::Theme(theme) => theme.matches(target),
            Self::Button(item) => target.kind == "Button" && view.walk().any(|parent| item.matches(parent, &target.key)),
            Self::DefaultButton(pressed) => view.same_default(pressed).is_some_and(|node| std::ptr::eq(node, target)),
        }
    }
}

#[derive(Clone)]
pub(crate) enum BreakdownPick {
    Key,
    Index { label: String, amount: u64, group: Option<String>, key: Option<String> },
}

impl BreakdownPick {
    pub(crate) fn new(n: &Node, argument: &Value) -> Option<Self> {
        if argument.is_string() {
            return Some(Self::Key);
        }
        let i = usize::try_from(argument.as_u64()?).ok()?;
        let text = |name: &str| n.props.get(name)?.get(i)?.as_str().map(str::to_owned);
        let amount = n.props.get("amounts")?.get(i)?.as_u64()?;
        Some(Self::Index { label: text("labels")?, amount, group: text("groups"), key: text("keys") })
    }

    fn current(&self, n: &Node, argument: &Value) -> bool {
        if n.kind != "Breakdown" {
            return false;
        }
        // A pick by key can follow a row that moved while its event
        // waited. An index is safe only while it still names that row.
        match self {
            Self::Key => n.props.get("keys").and_then(Value::as_array).is_some_and(|keys| keys.contains(argument)),
            Self::Index { label, amount, group, key } => {
                let Some(i) = argument.as_u64().and_then(|i| usize::try_from(i).ok()) else { return false };
                let text = |name: &str| n.props.get(name)?.get(i)?.as_str();
                text("labels") == Some(label.as_str())
                    && n.props.get("amounts").and_then(|a| a.get(i)).and_then(Value::as_u64) == Some(*amount)
                    && text("groups") == group.as_deref()
                    && text("keys") == key.as_deref()
            }
        }
    }
}

fn option<'a>(target: &'a Node, args: &[Value]) -> Option<&'a str> {
    let index = usize::try_from(args.first()?.as_u64()?).ok()?;
    choices(target)?.get(index)?.as_str()
}

impl Gestures {
    pub(super) fn guard(&self, target: &Node, name: &str, args: &[Value]) -> Option<Guard> {
        Some(match name {
            "choose" => Guard::Choice(option(target, args)?.to_owned()),
            "drop" => Guard::Source(self.held.as_ref()?.key.clone()),
            "change" | "enter" if matches!(target.kind.as_str(), "Stepper" | "DatePicker") => Guard::Field(crate::worker::input_origin(target)),
            "select" | "select_key" if target.kind == "Breakdown" => Guard::Breakdown(BreakdownPick::new(target, args.first()?)?),
            "pick" if target.kind == "DataTable" => Guard::Table(target.props.get("order_revision")?.as_u64()?),
            _ => Guard::Other,
        })
    }

    pub(super) fn sync(&mut self, view: &View) {
        self.sources = false;
        let mut found = false;
        for n in view.walk().filter(|n| n.props.contains_key("drag")) {
            if let Some(text) = source(n) {
                self.sources = true;
                found |= self.held.as_ref().is_some_and(|s| s.key == n.key && s.text == text);
            }
        }
        if !found {
            self.held = None;
        }
    }

    pub(super) fn pointing(&self) -> bool {
        self.held.as_ref().is_some_and(|s| s.at.is_some())
    }
    pub(super) fn carrying(&self) -> bool {
        self.held.as_ref().is_some_and(|s| s.at.is_none())
    }
    pub(super) fn moved(&self) -> bool {
        self.held.as_ref().is_some_and(|s| s.at.is_some() && s.moving)
    }

    fn begin(&mut self, n: &Node, at: Option<Point<Pixels>>) -> bool {
        let Some(text) = source(n) else { return false };
        self.serial += 1;
        self.held = Some(Held { key: n.key.clone(), text: text.to_owned(), at, moving: at.is_none() });
        true
    }

    fn advance(&mut self, at: Point<Pixels>) -> bool {
        let Some(held) = self.held.as_mut().filter(|s| !s.moving) else { return false };
        let Some(from) = held.at else { return false };
        let distance = at - from;
        if f32::from(distance.x).hypot(f32::from(distance.y)) < 4.0 {
            return false;
        }
        held.moving = true;
        true
    }

    pub(super) fn clear(&mut self, cx: &mut Cx<Window>) -> bool {
        if self.held.take().is_none() {
            return false;
        }
        cx.invalidate();
        true
    }

    pub(super) fn release(&mut self, serial: u64, cx: &mut Cx<Window>) {
        if serial == self.serial && self.pointing() {
            self.clear(cx);
        }
    }

    pub(super) fn watch(&self, root: Element, cx: &mut Cx<Window>) -> Element {
        if !self.sources {
            return root;
        }
        root.on_drag_move(cx.listener(|w: &mut Window, e: &MouseMoveEvent, cx| {
            if e.pressed_button == Some(MouseButton::Left) && w.gestures.advance(e.position) {
                cx.invalidate();
            }
        }))
        .on_window_mouse_up(cx.listener(|w: &mut Window, e: &MouseUpEvent, cx| {
            if e.button == MouseButton::Left && w.gestures.pointing() {
                // Olo delivers this notification before the target sees
                // the release. Clear it after that event has finished.
                w.gestures.advance(e.position);
                cx.send(Message::Released(w.gestures.serial));
            }
        }))
    }

    pub(super) fn menu(&self, node: &Node, private: bool) -> Option<Menu> {
        if !enabled(node) {
            return None;
        }
        let title = node.label();
        let mut menu = Menu::new(if !private && valid_context_label(title) { title } else { &node.kind }.to_owned());
        if let Some(labels) = choices(node) {
            for (i, v) in labels.iter().enumerate() {
                let label = v.as_str()?;
                menu = menu.item(label.to_owned(), choice(node, i, label));
            }
            if source(node).is_some() || node.callbacks.contains_key("drop") {
                menu = menu.separator()
            }
        }
        if source(node).is_some() {
            menu = menu.item("Start Move", action(node, "move")).enabled(!self.carrying());
        }
        if node.callbacks.contains_key("drop") {
            menu = menu.item("Drop Here", action(node, "drop")).enabled(self.carrying() && self.held.as_ref().is_some_and(|s| s.key != node.key));
        }
        Some(menu)
    }
}

impl Window {
    pub(crate) fn popup_actions(&self, key: &str, at: Point<Pixels>, cx: &mut Cx<Self>) {
        let Some(node) = self.picture.as_ref().and_then(|p| p.view.walk().find(|n| n.key == key)) else { return };
        if let Some(menu) = self.gestures.menu(node, self.options.private || self.sensitive) {
            menu::context_menu(cx, menu, at, |command, cx| {
                cx.command(command);
            });
        }
    }

    fn receive_drop(&mut self, key: &str, cx: &mut Cx<Self>) -> bool {
        let Some(held) = self.gestures.held.as_ref().filter(|s| s.moving && s.key != key) else { return false };
        let Some(view) = self.picture.as_ref().map(|p| &p.view) else { return false };
        if !view.walk().any(|n| n.key == key && accepts(n) && n.callbacks.contains_key("drop")) {
            return false;
        }
        let value = held.text.clone();
        self.invoke(key, "drop", vec![Value::String(value)], cx);
        if self.gestures.carrying() {
            self.gestures.clear(cx);
        }
        true
    }

    pub(super) fn item_command(&mut self, command: &str, cx: &mut Cx<Self>) -> bool {
        if command == "otalk-cancel-move" {
            return self.gestures.clear(cx);
        }
        let Some((token, verb)) = command.strip_prefix("otalk-item:").and_then(|s| s.split_once(':')) else { return false };
        let Ok(token) = u64::from_str_radix(token, 16) else { return false };
        let Some(node) = self.picture.as_ref().and_then(|p| p.view.walk().find(|n| enabled(n) && code(n) == token)) else { return false };
        let key = node.key.clone();
        if verb == "move" && !self.gestures.carrying() && self.gestures.begin(node, None) {
            cx.invalidate();
            return true;
        }
        if verb == "drop" && self.gestures.carrying() {
            return self.receive_drop(&key, cx);
        }
        let Some(labels) = choices(node) else { return false };
        let Some(index) = labels.iter().enumerate().find_map(|(i, label)| (choice(node, i, label.as_str()?) == command).then_some(i)) else { return false };
        self.invoke(&key, "choose", vec![json!(index)], cx);
        true
    }
}

pub(crate) fn bind(mut element: Element, n: &Node, gestures: &Gestures, cx: &mut Cx<Window>) -> Element {
    if !enabled(n) {
        return element;
    }
    let menu_key = n.key.clone();
    let keys = menu_key.clone();
    let extra = !["press", "double_press", "change", "pick", "enter"].iter().any(|name| n.callbacks.contains_key(*name));
    element = element
        .on_mouse_down(
            MouseButton::Right,
            cx.listener(move |w: &mut Window, e: &MouseDownEvent, cx| {
                cx.stop_propagation();
                w.popup_actions(&menu_key, e.position, cx);
            }),
        )
        .on_key_down(cx.listener(move |w: &mut Window, e: &KeyDownEvent, cx| {
            let key = &e.keystroke;
            if !key.composing && ((key.key == "f10" && key.modifiers.shift) || key.key == "menu" || (extra && key.key == "enter")) {
                cx.stop_propagation();
                w.popup_actions(&keys, cx.listener_bounds().center(), cx);
            }
        }));
    if extra {
        let open = n.key.clone();
        let p = theme::palette();
        element = element.tab_stop().focus(|s| s.bg(style::c(p.shade(p.list_background, 1.08)))).on_click(cx.listener(move |w: &mut Window, e: &ClickEvent, cx| {
            if e.standard_click() && !w.gestures.moved() {
                cx.stop_propagation();
                if !w.gestures.carrying() || !w.receive_drop(&open, cx) {
                    w.popup_actions(&open, cx.listener_bounds().center(), cx);
                }
            }
        }));
    }
    if source(n).is_some() {
        element = element.cursor(if gestures.moved() { CursorStyle::ClosedHand } else { CursorStyle::OpenHand });
        let key = n.key.clone();
        element = element.on_mouse_down(
            MouseButton::Left,
            cx.listener(move |w: &mut Window, e: &MouseDownEvent, cx| {
                if !w.gestures.carrying()
                    && let Some(node) = w.picture.as_ref().and_then(|p| p.view.walk().find(|n| n.key == key))
                    && w.gestures.begin(node, Some(e.position))
                {
                    cx.stop_propagation();
                }
            }),
        );
    }
    if n.callbacks.contains_key("drop") {
        if gestures.held.as_ref().is_some_and(|s| s.moving && s.key != n.key) {
            let p = theme::palette();
            element = element.cursor(CursorStyle::ClosedHand).hover(|s| s.bg(style::c(p.control_highlight)));
        }
        let key = n.key.clone();
        element = element.on_mouse_up(
            MouseButton::Left,
            cx.listener(move |w: &mut Window, _: &MouseUpEvent, cx| {
                if w.gestures.moved() && w.receive_drop(&key, cx) {
                    cx.stop_propagation();
                }
            }),
        );
    }
    element
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source_control() -> Node {
        let mut node = Node { key: "note".into(), kind: "Text".into(), ..Node::default() };
        node.props.insert("drag".into(), json!("one"));
        node.props.insert("context".into(), json!(["Edit", "Archive"]));
        node.callbacks.insert("choose".into(), 7);
        node
    }

    #[test]
    fn reject_queued_choices_and_drags_when_the_current_item_changed() {
        let mut view = View { nodes: vec![source_control()], ..View::default() };
        let held = Guard::Source("note".into());
        let chosen = Guard::Choice("Archive".into());
        let mut drag = [json!("one")];
        let mut choice = [json!(1)];
        assert!(held.resolve(&Node::default(), &mut drag, &view));
        assert!(chosen.resolve(&view.nodes[0], &mut choice, &view));
        view.nodes[0].props.insert("drag".into(), json!("two"));
        view.nodes[0].props.insert("context".into(), json!(["Archive", "Delete"]));
        assert!(!held.resolve(&Node::default(), &mut drag, &view));
        assert!(!chosen.resolve(&view.nodes[0], &mut choice, &view));
    }

    #[test]
    fn data_table_picks_require_the_same_order_at_delivery() {
        let mut table = Node { kind: "DataTable".into(), ..Default::default() };
        let gestures = Gestures::default();
        let view = View::default();
        assert!(gestures.guard(&table, "pick", &[]).is_none());
        table.props.insert("order_revision".into(), json!(u64::MAX));
        let pick = gestures.guard(&table, "pick", &[]).unwrap();
        assert!(pick.resolve(&table, &mut [], &view));
        table.props.insert("order_revision".into(), json!(u64::MAX - 1));
        assert!(!pick.resolve(&table, &mut [], &view));
        table.props.remove("order_revision");
        assert!(!pick.resolve(&table, &mut [], &view));
        table.kind = "Table".into();
        assert!(matches!(gestures.guard(&table, "pick", &[]), Some(Guard::Other)));
    }

    #[test]
    fn only_valid_bounded_values_on_active_controls_create_menus() {
        let mut container = Node { children: vec![source_control()], ..Node::default() };
        container.props.insert("disabled".into(), json!(true));
        prepare(std::slice::from_mut(&mut container), true);
        assert!(!enabled(&container.children[0]));
        for labels in [json!([""]), json!(["bad\nitem"]), json!(["é".repeat(81)]), json!(vec!["Edit"; MAX_CONTEXT_ITEMS + 1])] {
            let mut node = source_control();
            node.props.insert("context".into(), labels);
            node.props.insert("drag".into(), json!("☂".repeat(342)));
            prepare(std::slice::from_mut(&mut node), true);
            assert!(!enabled(&node));
        }
    }
}
