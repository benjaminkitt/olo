//! DeskCalc's two-line display and the raised keys beneath it.

use super::{Node, Props as _, Window, gestures};
use crate::inputs::Inputs;
use olo_kit::{
    ClickEvent, Corner, Cx, Element, FontWeight, InteractiveElement as _, IntoElement as _, KeyDownEvent, Menu, MouseButton, MouseDownEvent, ParentElement as _, Styled as _, ViewRef, WindowCx, agent,
    canvas, control_canvas, div, menu, metrics as m,
    palette::{self, Palette, Rgba},
    px, style, theme,
    widgets::{Button, TextField},
};
use otalk_lang::library::{MAX_CONTEXT_ITEMS, valid_context_label};
use otalk_runtime::View;

const DISPLAY: f32 = 52.;
const INSET: f32 = 8.;
const PREVIOUS: f32 = 12.;
const ENTRY_TOP: f32 = 21.5;
const ENTRY_HEIGHT: f32 = 28.;

fn visible(n: &Node) -> bool {
    !n.flag("away") && !n.flag("hidden") && !n.flag("secret")
}

// Only a single readout with an optional keypad can size its window
// from the number of rows. A readout in another view is an ordinary field.
fn calculator(view: &View) -> Option<(&Node, Option<&Node>)> {
    let mut roots = view.nodes.iter().filter(|n| visible(n) && !matches!(n.kind.as_str(), "Title" | "WindowStyle" | "Commands"));
    let panel = roots.next().filter(|n| n.kind == "Panel" && !n.flag("disabled"))?;
    if roots.next().is_some() {
        return None;
    }
    let mut children = panel.children.iter().filter(|n| visible(n));
    let display = children.next().filter(|n| n.kind == "Readout" && !n.flag("disabled"))?;
    let [field] = display.children.as_slice() else { return None };
    if !visible(field) || field.kind != "Field" || field.flag("many_lines") || field.flag("disabled") {
        return None;
    }
    let pad = children.next();
    if pad.is_some_and(|n| n.kind != "Keypad") || children.next().is_some() {
        return None;
    }
    Some((display, pad))
}

pub(crate) fn rows(view: &View) -> Option<usize> {
    let (_, pad) = calculator(view)?;
    let Some(pad) = pad else { return Some(0) };
    let columns = pad.usize("columns");
    if !(1..=12).contains(&columns) {
        return None;
    }
    let mut count = 0usize;
    for child in pad.children.iter().filter(|n| visible(n)) {
        if child.kind != "Button" {
            return None;
        }
        count += 1;
    }
    Some(count.div_ceil(columns))
}

fn focused(w: &Window, cx: &WindowCx) -> Option<ViewRef<TextField>> {
    let (display, _) = calculator(w.component_view()?)?;
    let field = w.controls.inputs.readout(display)?;
    (field.is_focused(cx) && field.read(cx).enabled() && !field.read(cx).is_composing()).then(|| field.downgrade())
}

fn edit(command: &str) -> bool {
    matches!(command, "undo" | "redo" | "copy" | "paste")
}

fn enabled_edit(menu: &Menu, command: &str) -> bool {
    edit(command) && menu.items.iter().any(|item| matches!(item, menu::MenuItem::Action(a) if a.enabled && a.command == command))
}

fn event(button: &Node) -> Option<&'static str> {
    ["press", "double_press"].into_iter().find(|action| !button.flag("disabled") && button.callbacks.contains_key(*action))
}

fn items(n: &Node) -> impl Iterator<Item = &Node> {
    n.children.iter().filter(|c| visible(c) && (c.kind == "Line" || c.kind == "Button" && valid_context_label(gestures::caption(c)))).take(MAX_CONTEXT_ITEMS)
}

pub(crate) fn menu(n: &Node, inputs: &Inputs, cx: &WindowCx) -> Menu {
    let mut menu = Menu::new(gestures::caption(n).to_owned());
    // The host supplies editing commands. App buttons always dispatch
    // through their own callback, even one with an ID such as "paste".
    for item in inputs.menu(cx).items {
        if let menu::MenuItem::Action(action) = item
            && edit(&action.command)
        {
            if action.command == "copy" {
                menu = menu.separator();
            }
            menu.items.push(menu::MenuItem::Action(action));
        }
    }
    append_commands(menu, n)
}

/// Match the desktop's name first. A separate menu keeps the app's caption.
pub(crate) fn extend_menus(menus: &mut Vec<Menu>, commands: &Node, source: Option<&str>) {
    let caption = gestures::caption(commands);
    let title = source.unwrap_or(caption);
    let native = olo_kit::words::ellipsis(olo_kit::words::of_text(title));
    let extra = Menu::new(caption.to_owned());
    let index = menus.iter().position(|m| m.title == native).or_else(|| menus.iter().position(|m| m.title == extra.title));
    if let Some(index) = index {
        let menu = &mut menus[index];
        *menu = append_commands(std::mem::take(menu), commands);
    } else {
        menus.push(append_commands(extra, commands));
    }
}

/// Add only the declared callbacks to a native menu. The owner keeps
/// its own editing commands, shortcuts and text input.
fn append_commands(mut menu: Menu, n: &Node) -> Menu {
    let mut separate = !menu.items.is_empty();
    for child in items(n) {
        if child.kind == "Line" {
            separate = true;
            continue;
        }
        if separate {
            menu = menu.separator();
            separate = false;
        }
        menu = menu.item(gestures::caption(child).to_owned(), format!("otalk:{}", child.key)).enabled(event(child).is_some()).checked(child.flag("selected"));
    }
    menu
}

pub(crate) fn shortcut(w: &mut Window, event: &KeyDownEvent, cx: &mut Cx<Window>) -> bool {
    let key = &event.keystroke;
    if key.composing || !key.modifiers.modified() || focused(w, cx).is_none() {
        return false;
    }
    let Some(command) = menu::shortcut_command(cx, key) else { return false };
    enabled_edit(&w.controls.inputs.menu(cx), &command) && w.controls.inputs.command(&command, cx)
}

// Both popups dispatch app commands to the view that opened them. Only
// the window's context menu has an additional set of host commands.
fn command_listener(w: &Window, node: &Node, cx: &Cx<Window>, host: impl Fn(&mut Window, &str, &mut Cx<Window>) + 'static) -> impl Fn(&str, &mut WindowCx) + 'static {
    let parent = node.key.clone();
    let caption = gestures::caption(node).to_owned();
    let revision = w.revision_id();
    let available = items(node).filter_map(|n| Some((n.key.clone(), gestures::caption(n).to_owned(), n.flag("selected"), event(n)?))).collect::<Vec<_>>();
    cx.listener(move |w: &mut Window, command: &str, cx| {
        let Some(current) = w.component_view().and_then(View::command_menu) else { return };
        if w.revision_id() != revision || current.key != parent || gestures::caption(current) != caption {
            return;
        }
        if let Some(key) = command.strip_prefix("otalk:") {
            let Some((_, label, selected, event)) = available.iter().find(|(id, ..)| id == key) else { return };
            if !items(current).any(|n| n.kind == "Button" && n.key == key) {
                return;
            }
            let item = gestures::PopupButton { parent: parent.clone(), kind: "Commands", caption: caption.clone(), tab: None, label: label.clone().into(), selected: *selected, event };
            w.invoke_guarded(key, event, vec![], gestures::Guard::Button(Box::new(item)), cx);
        } else {
            host(w, command, cx);
        }
    })
}

/// The parent only needs to redraw the button when this changes.
pub(crate) fn sample_heading(view: &View) -> Option<(&str, &str, bool)> {
    let node = view.command_menu()?;
    let mut buttons = items(node).filter(|item| item.kind == "Button").peekable();
    buttons.peek()?;
    Some((node.key.as_str(), gestures::caption(node), buttons.any(|button| event(button).is_some())))
}

/// A comparison pane can expose only its simulated app's Commands.
/// The parent supplies a distinct button ID for each side.
pub(crate) fn sample_button(w: &Window, id: &'static str, room: f32, cx: &mut Cx<Window>) -> Option<Element> {
    // Button::max_width reserves the two insets and 12 pt of text.
    if !room.is_finite() || room < 2. * m::CONTROL_PAD + 12. {
        return None;
    }
    let (parent, caption, enabled) = sample_heading(w.component_view()?)?;
    let parent = parent.to_owned();
    let caption = caption.to_owned();
    let revision = w.revision_id();
    let mut button = Button::new(caption.clone()).menu();
    // Only a plain button can fit a long caption and keep the full tip.
    if button.natural_width() > room {
        button = Button::new(caption.clone()).max_width(room);
    }
    let open = cx.listener(move |w: &mut Window, click: &ClickEvent, cx| {
        if !click.standard_click() {
            return;
        }
        cx.stop_propagation();
        let Some(current) = w.component_view().and_then(View::command_menu) else { return };
        if w.revision_id() != revision || current.key != parent || gestures::caption(current) != caption {
            return;
        }
        let popup = append_commands(Menu::new(caption.clone()), current);
        if !popup.items.iter().any(|item| matches!(item, menu::MenuItem::Action(action) if action.enabled)) {
            return;
        }
        let choose = command_listener(w, current, cx, |_, _, _| {});
        let bounds = cx.listener_bounds();
        menu::popup(cx, popup, bounds, Corner::BottomLeft, choose);
    });
    Some(button.id(id).enabled(enabled).on_click(open).into_element())
}

pub(crate) fn context(w: &mut Window, commands_key: &str, at: olo_kit::Point<olo_kit::Pixels>, cx: &mut Cx<Window>) {
    let Some(view) = w.component_view() else { return };
    let Some(node) = view.command_menu().filter(|n| n.key == commands_key) else { return };
    // Right-clicking the inset blurs the field before the menu opens.
    // Restore the calculator's entry before asking which edits are available.
    if let Some((display, _)) = calculator(view)
        && display.children[0].flag("focus")
        && let Some(entry) = w.controls.inputs.readout(display)
        && !entry.is_focused(cx)
        && entry.read(cx).enabled()
        && !entry.read(cx).is_composing()
    {
        entry.focus(cx);
    }
    let original = menu(node, &w.controls.inputs, cx);
    // In DeskCalc and Screenshot this popup is the app's only menu.
    // Keep host commands separate from the app's own button IDs.
    let changes = w.popup_changes(cx);
    let mut popup = original.clone();
    if let Some(shown) = &changes {
        popup = shown.append(popup, None);
    }
    let field = focused(w, cx);
    let choose = command_listener(w, node, cx, move |w, command, cx| {
        if let Some(shown) = &changes
            && command.starts_with("authoring:")
            && let Some(now) = w.popup_changes(cx)
            && let Some(command) = shown.current_command(command, &now)
        {
            olo_kit::View::command(w, command, cx);
        } else if field.is_some() && focused(w, cx) == field && enabled_edit(&original, command) && enabled_edit(&w.controls.inputs.menu(cx), command) {
            w.controls.inputs.command(command, cx);
        }
    });
    cx.stop_propagation();
    menu::context_menu(cx, popup, at, choose);
}

// Keep the end of the expression in view, including its last operand.
fn end_fit(text: &str, font: &olo_kit::Font, room: f32) -> String {
    let fits = |s: &str| f32::from(style::text_width(s.to_owned(), PREVIOUS, font.clone())) <= room;
    if fits(text) {
        return text.to_owned();
    }
    if !fits("…") {
        return String::new();
    }
    let (mut left, mut right) = (0, text.len());
    while left < right {
        let mid = text.floor_char_boundary(left + (right - left) / 2);
        if fits(&format!("…{}", &text[mid..])) {
            right = mid;
        } else {
            left = text.ceil_char_boundary(mid + 1);
        }
    }
    format!("…{}", &text[left..])
}

fn dismiss(w: &mut Window, key: &str, cx: &mut Cx<Window>) {
    if w.component_node(key).is_some_and(|n| n.kind == "Readout" && !n.string("problem").is_empty()) {
        w.invoke(key, "press", vec![], cx);
    }
}

pub(super) fn readout(n: &Node, inputs: &Inputs, cx: &mut Cx<Window>) -> Element {
    let Some(field) = inputs.readout(n) else { return div().hidden() };
    let previous = style::one_line(n.string("previous")).into_owned();
    let problem = style::one_line(n.string("problem")).into_owned();
    let failed = !problem.is_empty();
    let paint = style::key((&previous, &problem));
    let well = canvas(move |g, b| {
        let p = theme::palette();
        style::fill_rect(g, b, style::c(p.document_background));
        style::sunken(g, b, &p, false);
        let font = style::ui_font(FontWeight::NORMAL);
        let right = b.right() - px(INSET);
        let room = b.size.width - px(2. * INSET);
        if !previous.is_empty() {
            let shown = end_fit(&previous, &font, f32::from(room));
            let mid = style::snap_coord(g, b.top() + px(12.5));
            let bounds = style::label(g, right, mid, style::Align::Right, shown, PREVIOUS, font.clone(), style::secondary_text(&p));
            g.agent(agent::Node::label(previous.clone(), bounds));
        }
        if failed {
            let mid = style::snap_coord(g, b.top() + px(ENTRY_TOP + ENTRY_HEIGHT / 2.));
            let bounds = style::label_fit(g, right, mid, style::Align::Right, problem.clone(), 15., font, style::c(p.failure), room);
            g.agent(agent::Node::label(problem.clone(), bounds));
        }
    })
    .paint_key(paint)
    .absolute()
    .inset_0();
    let line = div().absolute().left(px(INSET)).right(px(INSET)).top(px(ENTRY_TOP)).h(px(ENTRY_HEIGHT)).child(field);
    let display = div().relative().min_w_0().h(px(DISPLAY)).flex_shrink_0().child(well);
    if !failed {
        return display.child(line);
    }
    // The field keeps the keyboard and its undo history under the error.
    // An arrow can still move the caret as the message goes away.
    let key = n.key.clone();
    let click = key.clone();
    let cover = div().absolute().inset_0().on_mouse_down(
        MouseButton::Left,
        cx.listener(move |w: &mut Window, _: &MouseDownEvent, cx| {
            cx.stop_propagation();
            w.controls.inputs.focus_entry(cx);
            dismiss(w, &click, cx);
        }),
    );
    display.child(line.opacity(0.)).child(cover).capture_key_down(cx.listener(move |w: &mut Window, e: &KeyDownEvent, cx| {
        if !e.keystroke.composing && matches!(e.keystroke.key.as_str(), "left" | "right" | "home" | "end") {
            dismiss(w, &key, cx);
        }
    }))
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
enum Key {
    Plain,
    Operator,
    Parenthesis,
    Result,
    Clear,
}

// Saved calculators use the mathematical symbol itself as the key.
// A declared button kind takes precedence over that convention.
fn role(n: &Node, math: bool) -> Key {
    if !math {
        return Key::Plain;
    }
    match (n.string("kind"), n.string("label")) {
        ("main", _) | ("", "=") => Key::Result,
        ("destructive", _) | ("", "C") => Key::Clear,
        ("", "+" | "−" | "×" | "÷" | "-" | "*" | "/") => Key::Operator,
        ("", "(" | ")") => Key::Parenthesis,
        _ => Key::Plain,
    }
}

// Only a keypad following a Readout reaches this check.
pub(super) fn arithmetic(pad: &Node) -> bool {
    let mut operator = false;
    let mut result = false;
    for button in pad.children.iter().filter(|n| n.kind == "Button" && visible(n)) {
        match role(button, true) {
            Key::Operator => operator = true,
            Key::Result => result = true,
            _ => {}
        }
        if operator && result {
            return true;
        }
    }
    false
}

fn face(key: Key, p: &Palette, down: bool, hovered: bool) -> (Rgba, Rgba, Rgba) {
    if key == Key::Result {
        let accent = palette::readable(p.control_highlight, palette::WHITE, 4.5);
        let shade = match (down, hovered) {
            (true, _) => 1.2,
            (_, true) => 1.,
            _ => 1.05,
        };
        let fill = palette::tint(accent, shade);
        return (fill, fill, palette::WHITE);
    }
    let (base, ink) = match key {
        Key::Operator => (palette::mix(p.control_background, p.control_highlight, 0.14), p.navigation_base),
        Key::Parenthesis => (palette::mix(p.control_background, p.control_highlight, 0.07), p.control_text),
        Key::Clear => (p.control_background, p.failure),
        _ => (p.control_background, p.control_text),
    };
    let shine = if matches!(key, Key::Operator | Key::Parenthesis) { p.shine } else { palette::WHITE };
    let (top, bottom) = if down {
        (p.shade(base, 1.2), p.shade(base, 1.12))
    } else if hovered {
        (palette::mix(base, shine, 0.3), p.shade(base, 1.02))
    } else {
        (palette::mix(base, shine, 0.15), p.shade(base, 1.06))
    };
    if key == Key::Plain {
        return (top, bottom, ink);
    }
    // Pressing a key reverses the gradient. Choose ink for the end
    // nearest the text color, then check the other end for custom looks.
    let (near, far) = if p.is_dark() == down { (bottom, top) } else { (top, bottom) };
    // Night light dims blue more than the other channels. Leave enough
    // contrast for thin operator strokes after the display warms up.
    let ratio = if key == Key::Operator && p.is_dark() { 8. } else { 4.5 };
    let ink = palette::readable(ink, near, ratio);
    if palette::contrast(ink, far) < 4.5 { (near, near, ink) } else { (top, bottom, ink) }
}

pub(super) fn key(n: &Node, cx: &mut Cx<Window>, inputs: &Inputs, math: bool) -> Element {
    let full = if n.string("label").is_empty() { n.label() } else { n.string("label") };
    let label = style::one_line(full).into_owned();
    let pushed = n.flag("selected") || inputs.flashed(&label);
    let role = role(n, math);
    let paint = style::key((&label, pushed, role));
    let single = n.callbacks.contains_key("press");
    let double = n.callbacks.contains_key("double_press");
    let enabled = !n.flag("disabled") && (single || double || gestures::enabled(n));
    let target = n.key.clone();
    let button = control_canvas(move |g, b, state| {
        let p = theme::palette();
        let down = state.pressed || pushed;
        let (top, bottom, ink) = face(role, &p, down, state.hovered);
        let base = if role == Key::Result { top } else { p.control_background };
        let inner = style::inset(g, b, 1.);
        style::vgradient(g, inner, style::c(top), style::c(bottom));
        style::frame_rect(g, b, style::shade(&p, p.panel_background, 1.6));
        if down {
            style::bevel(g, inner, style::shade(&p, base, 1.35), style::shade(&p, base, 1.1));
        } else {
            style::bevel(g, inner, style::c(p.shine), style::shade(&p, base, 1.2));
        }
        // As on a kit button, only the pointer moves the label.
        // A typed or selected key keeps the sunken face and the row's baseline.
        let offset = if state.pressed && !pushed { style::hairline(g) } else { px(0.) };
        let size = (f32::from(b.size.height) * 0.42).clamp(10., 28.).round();
        let c = b.center();
        let room = (b.size.width - px(4.)).max(px(0.));
        let weight = if matches!(role, Key::Operator | Key::Result) { FontWeight::SEMIBOLD } else { FontWeight::NORMAL };
        style::label_fit(g, c.x + offset, c.y + offset, style::Align::Center, label.clone(), size, style::ui_font(weight), style::c(ink), room);
    })
    .paint_key(paint)
    .h_full()
    .min_w_0()
    .disabled(!enabled);
    // Controls::describe gives the key its full accessible name even
    // when its face shows a symbol or a shorter caption.
    if !single && !double {
        return button;
    }
    button.on_click(cx.listener(move |w: &mut Window, e: &ClickEvent, cx| {
        if !e.standard_click() {
            return;
        }
        cx.stop_propagation();
        if !e.is_keyboard() {
            w.controls.inputs.focus_entry(cx);
        }
        if double && (e.click_count() == 2 || !single && e.is_keyboard()) {
            w.invoke(&target, "double_press", vec![], cx);
        } else if single {
            w.invoke(&target, "press", vec![], cx);
        }
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Desktop, Hub};
    use olo_kit::{Proxy, TextInputEvent, WindowHandle, lint, point, review};
    use std::{sync::Arc, time::Duration};

    #[test]
    fn arithmetic_keys_respect_declared_kinds_and_saved_symbols() {
        let button = |label: &str, kind: &str| {
            let mut b = Node { kind: "Button".into(), ..Node::default() };
            b.props.insert("label".into(), label.into());
            if !kind.is_empty() {
                b.props.insert("kind".into(), kind.into());
            }
            b
        };
        let mut pad = Node { kind: "Keypad".into(), children: vec![button("+", ""), button("C", "")], ..Node::default() };
        assert!(!arithmetic(&pad));
        pad.children.push(button("=", ""));
        assert!(arithmetic(&pad));
        pad.children[2].props.insert("away".into(), true.into());
        assert!(!arithmetic(&pad));
        pad.children.push(button("Evaluate", "main"));
        assert!(arithmetic(&pad));
        for (keys, want) in [("+−×÷", Key::Operator), ("()", Key::Parenthesis), ("=", Key::Result), ("C", Key::Clear), ("0.⌫π", Key::Plain)] {
            for symbol in keys.chars() {
                let key = button(&symbol.to_string(), "");
                assert_eq!(role(&key, true), want);
                assert_eq!(role(&key, false), Key::Plain);
            }
        }
        assert_eq!(role(&button("=", "plain"), true), Key::Plain);
        assert_eq!(role(&button("C", "main"), true), Key::Result);
        assert_eq!(role(&button("Reset", "destructive"), true), Key::Clear);
        assert_eq!(role(&button("Clear", ""), true), Key::Plain);
    }

    #[test]
    fn mathematical_symbols_read_at_both_ends_of_the_key_face() {
        use palette::{ThemeMode, contrast, looks};
        for look in looks::THEMES {
            for mode in [ThemeMode::Light, ThemeMode::Dark] {
                let p = looks::palette(look.id, mode);
                if look.id == looks::CLASSIC {
                    let idle = |key| face(key, &p, false, false);
                    assert_ne!(idle(Key::Operator).0, idle(Key::Parenthesis).0);
                    assert_ne!(idle(Key::Parenthesis).0, idle(Key::Plain).0);
                    assert_ne!(idle(Key::Clear).2, idle(Key::Plain).2);
                }
                for key in [Key::Operator, Key::Parenthesis, Key::Result, Key::Clear] {
                    for (down, hover) in [(false, false), (false, true), (true, false)] {
                        let (top, bottom, ink) = face(key, &p, down, hover);
                        assert!(contrast(ink, top).min(contrast(ink, bottom)) >= 4.5, "{} {mode:?} {key:?} down={down} hover={hover}", look.id);
                        if key == Key::Result {
                            assert_eq!((top, ink), (bottom, palette::WHITE));
                        }
                    }
                }
            }
        }
    }

    const DISPLAY_APP: &str = r#"app Numbers {
        state line = "2+3"
        state result = false
        state trouble = ""
        state changes = 0
        action show() { line = "5"; result = true; trouble = "" }
        action edit(t: Text) { changes += 1; line = t; result = false; trouble = "" }
        view {
            Panel {
                Readout(previous: if result { "2+3 =" } else { "" }, problem: trouble, selected: result,
                        id: "display", name: "Display", press: () => trouble = "") {
                    Field(line, name: "Expression", id: "entry", change: t => edit(t), focus: true, at_end: true)
                }
                Keypad(columns: 3, name: "Keys") {
                    Button("=", name: "Equals", press: () => show())
                    Button("C", name: "Clear", press: () => { line = ""; result = false })
                    Button("!", name: "Report error", press: () => trouble = "Check the expression")
                }
                Text("{changes}", name: "Changes", id: "changes")
            }
        }
    }"#;

    fn open_source(app: &str) -> Hub {
        let program = Arc::new(otalk_lang::compile(otalk_lang::Inputs { app, ..Default::default() }).unwrap_or_else(|e| panic!("{}", e.show())));
        let mut desktop = Desktop::new("olo.otalk-readout", "Numbers", move || Ok(otalk_runtime::Runtime::new(program.clone())?)).size(360., 300.);
        desktop.options.foundation = crate::Foundation::Calculator;
        let mut hub = Hub::new(Arc::new(desktop.options), Proxy::new(|_| {}));
        hub.open(None);
        lint::until_drawn(&hub.windows[&1], "the calculator", |w, _| w.component_node("entry").is_some());
        hub
    }

    fn open() -> Hub {
        let hub = open_source(DISPLAY_APP);
        expect(&hub.windows[&1], "2+3", "0");
        hub
    }

    fn expect(window: &WindowHandle<Window>, text: &'static str, changes: &'static str) {
        lint::until_drawn(window, "the expression and its edit count", move |w, _| {
            w.component_node("entry").is_some_and(|n| n.string("text") == text) && w.component_node("changes").is_some_and(|n| n.string("content") == changes)
        });
        let nodes = lint::nodes(window);
        let field = nodes.iter().find(|n| n.role == "TextInput" && n.name.as_deref() == Some("Expression")).unwrap();
        assert!(field.focused, "{field:?}");
        assert_eq!(field.value.as_deref().unwrap_or(""), text);
    }

    fn click(window: &WindowHandle<Window>, name: &str) {
        let nodes = lint::nodes(window);
        let button = nodes.iter().find(|n| !n.offscreen && n.name.as_deref() == Some(name)).unwrap_or_else(|| panic!("Missing {name} in {nodes:?}"));
        let at = point(px(button.x + button.width / 2.), px(button.y + button.height / 2.));
        lint::drawn(window, move |cx| cx.headless_click(at));
    }

    fn command(window: &WindowHandle<Window>, command: &'static str) {
        assert!(lint::drawn(window, move |cx| cx.update_main_view(|w: &mut Window, cx| w.controls.inputs.command(command, cx)).unwrap()));
    }

    #[test]
    fn keypad_labels_stay_level_until_a_pointer_press_and_return_on_release() {
        let _lint = lint::Lint::new();
        let hub = open_source(
            r#"app Numbers {
                state line = "2+3"
                view {
                    Panel {
                        Readout(id: "display") {
                            Field(line, id: "entry", name: "Expression", focus: true, change: t => line = t)
                        }
                        Keypad(columns: 3) {
                            Button("3", press: () => line += "3")
                            Button("+", selected: true, press: () => line += "+")
                            Button("=", name: "Equals", press: () => line = "5")
                        }
                    }
                }
            }"#,
        );
        let window = &hub.windows[&1];
        for scale in [1., 1.25, 1.5, 1.75, 2.] {
            // A single row as tall as the compact keys below an update notice.
            lint::drawn(window, move |cx| {
                cx.set_headless_scale(scale);
                cx.resize_window(olo_kit::size(px(266.), px(123.)));
            });
            lint::until_drawn(window, "the compact keypad", move |_, cx| cx.scale_factor() == scale && !cx.resize_pending() && (f32::from(cx.viewport_size().height) - 123.).abs() < 1.);
            let nodes = lint::nodes(window);
            let key = nodes.iter().find(|n| n.name.as_deref() == Some("Equals")).unwrap();
            let at = point(px(key.x + key.width / 2.), px(key.y + key.height / 2.));
            let press = |down| lint::drawn(window, move |cx| cx.headless_button(at, MouseButton::Left, down)).recv_timeout(lint::DRAWN_GUARD).unwrap();
            let position = || {
                let ink = lint::drawn(window, review::drawn_text);
                let label = |key: &str| ink.iter().find(|text| text.label == key).unwrap();
                let baseline = label("3").baseline;
                assert_eq!(baseline, label("+").baseline, "{scale}× {ink:?}");
                let equals = label("=");
                ((equals.left * scale).round(), ((equals.baseline - baseline) * scale).round())
            };
            let (x, y) = position();
            assert_eq!(y, 0.);
            press(true);
            let shift = style::line_pixels(scale);
            assert_eq!(position(), (x + shift, shift), "{scale}×");
            press(false);
            assert_eq!(position(), (x, y), "{scale}×");
        }
        window.close();
    }

    #[test]
    fn keypad_changes_and_typing_share_undo_without_echoing_into_the_app() {
        let _lint = lint::Lint::new();
        let hub = open();
        let window = &hub.windows[&1];
        click(window, "Equals");
        expect(window, "5", "0");
        let ink = lint::drawn(window, review::drawn_text);
        assert!(ink.iter().any(|t| t.label == "="), "{ink:?}");
        assert!(ink.iter().any(|t| t.label == "2+3 ="), "{ink:?}");
        lint::drawn(window, |cx| cx.headless_text_input(TextInputEvent::Insert("9".into())));
        expect(window, "9", "1");
        lint::drawn(window, |cx| cx.headless_text_input(TextInputEvent::Insert(".5".into())));
        expect(window, "9.5", "2");
        command(window, "undo");
        expect(window, "9", "3");
        command(window, "undo");
        expect(window, "5", "4");
        command(window, "undo");
        expect(window, "2+3", "5");
        command(window, "redo");
        expect(window, "5", "6");
        click(window, "Clear");
        expect(window, "", "6");
        command(window, "undo");
        expect(window, "5", "7");
        window.close();
    }

    #[test]
    fn undo_after_a_typed_equals_does_not_evaluate_again() {
        let _lint = lint::Lint::new();
        let source = DISPLAY_APP.replace("line = t; result = false", "if t.ends_with(\"=\") { show() } else { line = t; result = false }");
        let hub = open_source(&source);
        let window = &hub.windows[&1];
        lint::drawn(window, |cx| cx.headless_text_input(TextInputEvent::Insert("=".into())));
        expect(window, "5", "1");
        command(window, "undo");
        expect(window, "2+3", "2");
        command(window, "redo");
        expect(window, "5", "3");
        window.close();
    }

    #[test]
    fn a_caret_key_or_a_click_dismisses_an_error_and_operators_extend_a_result() {
        let _lint = lint::Lint::new();
        let hub = open();
        let window = &hub.windows[&1];
        for keyboard in [true, false] {
            click(window, "Report error");
            lint::until_drawn(window, "a visible error", |w, _| w.component_node("display").is_some_and(|n| !n.string("problem").is_empty()));
            if keyboard {
                lint::drawn(window, |cx| cx.headless_key("left")).recv_timeout(Duration::from_secs(5)).unwrap();
            } else {
                click(window, "Check the expression");
            }
            lint::until_drawn(window, "the editable expression", |w, _| w.component_node("display").is_some_and(|n| n.string("problem").is_empty()));
            expect(window, "2+3", "0");
        }
        click(window, "Equals");
        expect(window, "5", "0");
        lint::drawn(window, |cx| cx.headless_text_input(TextInputEvent::Insert("+".into())));
        expect(window, "5+", "1");
        window.close();
    }

    const OPTIONS: &str = r#"app Numbers {
        state line = "12"
        state compact = false
        state version = 1
        view {
            Commands("DeskCalc", id: "options") {
                Button("No Keypad", id: "compact", selected: compact, press: () => compact = !compact)
                Line()
                Button("Use {version}", id: "paste", press: () => line = "{version}")
                Button("Unavailable", id: "disabled", disabled: true, press: () => line = "Disabled")
            }
            Panel {
                Readout(id: "display") {
                    Field(line, name: "Expression", id: "entry", focus: true, at_end: true, change: t => line = t)
                }
                if !compact {
                    Keypad(columns: 2) {
                        Button("Next", id: "next", press: () => version += 1)
                        Button("C", press: () => line = "")
                    }
                }
            }
        }
    }"#;

    fn popup(window: &WindowHandle<Window>) {
        for down in [true, false] {
            lint::drawn(window, move |cx| cx.headless_button(point(px(6.), px(6.)), MouseButton::Right, down)).recv_timeout(Duration::from_secs(5)).unwrap();
        }
    }

    #[test]
    fn context_actions_cannot_replace_edit_commands_or_use_a_stale_caption() {
        let _lint = lint::Lint::new();
        let hub = open_source(OPTIONS);
        let window = &hub.windows[&1];
        lint::until_drawn(window, "one keypad row", |w, cx| !cx.resize_pending() && w.component_view().and_then(rows) == Some(1));
        popup(window);
        let entries = lint::drawn(window, |cx| menu::shown(cx).unwrap().entries("").entries);
        let ids = entries.iter().map(|e| e.command.as_str()).collect::<Vec<_>>();
        assert_eq!(ids, ["undo", "redo", "copy", "paste", "otalk:compact", "otalk:paste", "otalk:disabled"]);
        assert!(!entries[0].enabled && !entries[1].enabled && entries[2].enabled && !entries[6].enabled);
        lint::drawn(window, |cx| cx.update_main_view(|w: &mut Window, cx| w.invoke("next", "press", vec![], cx)).unwrap());
        lint::until_drawn(window, "the changed caption", |w, _| w.component_node("paste").is_some_and(|n| n.label() == "Use 2"));
        assert!(lint::drawn(window, |cx| menu::choose_shown(cx, "otalk:paste")));
        lint::drawn(window, |cx| cx.headless_key("shift-f10")).recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(lint::drawn(window, |cx| menu::shown(cx).unwrap().find_action("otalk:compact").is_some()));
        assert!(lint::drawn(window, |cx| menu::choose_shown(cx, "otalk:compact")));
        lint::until_drawn(window, "the display alone", |w, cx| !cx.resize_pending() && w.component_view().and_then(rows) == Some(0));
        assert!(lint::nodes(window).iter().any(|n| n.role == "TextInput" && n.focused && n.name.as_deref() == Some("Expression")));
        assert!(lint::drawn(window, |cx| cx.update_main_view(|w: &mut Window, _| w.component_node("entry").unwrap().string("text") == "12").unwrap()));
        popup(window);
        assert!(lint::drawn(window, |cx| menu::choose_shown(cx, "otalk:paste")));
        lint::until_drawn(window, "the current menu action", |w, _| w.component_node("entry").is_some_and(|n| n.string("text") == "2"));
        lint::drawn(window, |cx| cx.headless_key("ctrl-z")).recv_timeout(Duration::from_secs(5)).unwrap();
        lint::until_drawn(window, "the previous expression", |w, _| w.component_node("entry").is_some_and(|n| n.string("text") == "12"));
        window.close();
    }
}
