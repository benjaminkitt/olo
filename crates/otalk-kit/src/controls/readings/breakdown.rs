//! The app owns the selection. Moving through a list with the keyboard
//! only moves the focus ring until the user presses Enter or Space.

use super::*;
use olo_kit::{FocusHandle, FontWeight, widgets::SCROLL_BAR};

#[derive(Default)]
pub(in crate::controls) struct Cursor(Option<Box<Position>>);

#[derive(Default)]
struct Position {
    focus: FocusHandle,
    item: String,
    index: usize,
    selected: Option<String>,
}

impl Cursor {
    pub(in crate::controls) fn sync(&mut self, list: &Node, reveal: Option<usize>, cx: &Cx<Window>) -> Option<usize> {
        if list.children.is_empty() {
            self.0 = None;
            return reveal;
        }
        let cursor = self.0.get_or_insert_with(Default::default);
        let selected = list.props.get("bring_row").and_then(Value::as_u64).map(|i| i as usize);
        let key = selected.and_then(|i| list.children.get(i)).map(|row| &row.key);
        let retained = if cursor.selected.as_ref() == key { list.children.iter().position(|n| n.key == cursor.item) } else { None };
        let Some(index) = retained.or(selected).or_else(|| list.children.iter().position(|n| n.kind == "ListItem")) else { return reveal };
        // An arrow key can move the cursor away from the selection.
        // Sorting the selected item must leave that cursor in view.
        let reveal = if cursor.focus.is_focused(cx) && (list.callbacks.contains_key("select") || list.callbacks.contains_key("select_key")) {
            (cursor.index != index || retained.is_none()).then_some(index)
        } else {
            reveal
        };
        cursor.index = index;
        cursor.item.clone_from(&list.children[index].key);
        cursor.selected = key.cloned();
        reveal
    }
}

fn destination(list: &Node, scroll: &ScrollHandle, current: usize, key: &str) -> Option<usize> {
    let items = || list.children.iter().enumerate().filter(|(_, row)| row.kind == "ListItem").map(|(i, _)| i);
    match key {
        "home" => items().next(),
        "end" => items().next_back(),
        "up" => items().rfind(|&i| i < current),
        "down" => items().find(|&i| i > current),
        "pageup" | "pagedown" => {
            // Group headings occupy space, even though the cursor skips them.
            let down = key == "pagedown";
            let row = scroll.bounds_for_item(current)?;
            let page = (scroll.bounds().size.height - row.size.height).max(px(0.));
            let mut target = None;
            for i in items() {
                if down && i > current {
                    if target.is_some() && scroll.bounds_for_item(i)?.top() > row.top() + page {
                        break;
                    }
                    target = Some(i);
                } else if !down && i < current {
                    target = Some(i);
                    if scroll.bounds_for_item(i)?.top() >= row.top() - page {
                        break;
                    }
                }
            }
            target
        }
        _ => None,
    }
}

fn keyboard(w: &mut Window, key: &str, event: &KeyDownEvent, cx: &mut Cx<Window>) {
    let Some(scroll) = w.controls.scroll.get(key) else { return };
    let Some(cursor) = &scroll.cursor.0 else { return };
    let k = &event.keystroke;
    if !cursor.focus.is_focused(cx) || k.composing || k.modifiers.platform || k.modifiers.alt || k.modifiers.control {
        return;
    }
    let Some(list) = w.component_node(key) else { return };
    let Some(item) = list.children.get(cursor.index) else { return };
    let command = k.key.as_str();
    let enabled = list.callbacks.contains_key("select") || list.callbacks.contains_key("select_key");
    if matches!(command, "enter" | "space") && enabled {
        cx.stop_propagation();
        if !event.is_held
            && let Some((event, arg)) = list.breakdown_pick(item)
        {
            w.invoke(key, event, vec![arg], cx);
        }
        return;
    }
    if !matches!(command, "home" | "end" | "up" | "down" | "pageup" | "pagedown") {
        return;
    }
    cx.stop_propagation();
    let handle = &scroll.handle;
    if !enabled {
        let page = handle.bounds().size.height;
        let step = handle.bounds_for_item(cursor.index).map_or(px(m::LIST_ROW), |b| b.size.height);
        let delta = match command {
            "home" => handle.max_offset().height,
            "end" => -handle.max_offset().height,
            "up" => step,
            "down" => -step,
            "pageup" => page,
            _ => -page,
        };
        handle.scroll_by(cx, point(px(0.), delta));
    } else if let Some(index) = destination(list, handle, cursor.index, command) {
        let item = list.children[index].key.clone();
        handle.scroll_to_item(cx, index);
        if let Some(cursor) = w.controls.scroll.get_mut(key).and_then(|s| s.cursor.0.as_mut()) {
            cursor.index = index;
            cursor.item = item;
        }
        cx.invalidate();
    }
}

fn reading(list: &Node, row: &Node) -> String {
    let amount: u128 = row.string("amount").parse().unwrap_or_default();
    match list.props.get("unit").and_then(Value::as_str) {
        None => u64::try_from(amount).map(olo_kit::files::format_size).unwrap_or_else(|_| format!("{} B", style::integer(amount))),
        Some("") => style::integer(amount),
        Some(unit) => format!("{} {unit}", style::integer(amount)),
    }
}

fn line(label: &str, reading: String, group: bool, chosen: bool, width: f32) -> Element {
    let p = theme::palette();
    let ink = style::c(if chosen { p.list_selected_item_text } else { p.list_item_text });
    let title = StringView::new(label.to_owned()).unlabelled().color(ink).height(m::LABEL_ROW).name(true).bold(group);
    let amount = StringView::new(reading.clone()).unlabelled().color(ink).height(m::LABEL_ROW).bold(true);
    let room = (width - SCROLL_BAR - 2. * m::CELL_INSET - m::SPACING - m::CONTROL_HEIGHT).max(0.);
    let natural = f32::from(style::text_width(reading, style::PLAIN_SIZE, style::ui_font(FontWeight::BOLD)));
    let amount = if natural <= room { amount.into_element() } else { amount.small(true).beside(style::PLAIN_SIZE).cut_words(true).right(true).into_element().w(px(room)).flex_shrink_0() };
    div().flex().items_center().min_w_0().gap(px(m::SPACING)).child(title.into_element().flex_1().min_w_0()).child(amount)
}

pub(in crate::controls) fn breakdown(n: &Node, scroll: &Scroller, width: f32, shallow: bool, cx: &mut Cx<Window>) -> Element {
    let handle = &scroll.handle;
    if !n.props.contains_key("sum") {
        return storage(n, handle, cx);
    }
    let p = theme::palette();
    let accessible = !n.flag("hidden") && !n.flag("secret");
    let well = ScrollView::new(handle).background(p.list_background);
    let Some(cursor) = &scroll.cursor.0 else {
        let empty = if n.string("empty").trim().is_empty() { "No items" } else { n.string("empty") };
        let label = StringView::new(empty.to_owned()).bold(true).centred(true).lines(2);
        let label = if accessible && n.text() != empty { label } else { label.unlabelled() };
        return well.child(div().absolute().top(relative(0.3)).left(px(m::SPACING)).right(px(m::SPACING)).child(label)).into_element();
    };
    let focused = cursor.focus.is_focused(cx);
    let enabled = n.callbacks.contains_key("select") || n.callbacks.contains_key("select_key");
    let width = n.number("width").unwrap_or(width).min(width);
    let bars = !shallow && width >= 2. * m::BUTTON_MIN_WIDTH;
    let mut group = None;
    let rows = n.children.iter().enumerate().map(|(i, item)| {
        let heading = item.kind != "ListItem";
        let chosen = item.flag("selected");
        let label = item.label();
        let amount = reading(n, item);
        let mut row = div().id(item.key.clone()).relative().flex().flex_col().min_w_0().p(px(m::CELL_INSET)).gap(px(STATUS_GAP)).flex_shrink_0();
        if heading {
            group = Some(label);
            if i != 0 {
                row = row.pt(px(m::SPACING));
            }
            if accessible {
                row = row.agent("Heading", label.to_owned()).agent_value(amount.clone());
            }
            return row.child(line(label, amount, true, false, width));
        }
        if accessible {
            let value = match group {
                Some(group) => format!("{amount} · {group}"),
                None => amount.clone(),
            };
            row = row.agent("ListItem", label.to_owned()).agent_selected(Some(chosen)).agent_clickable(enabled).agent_value(value);
        }
        row = row.child(line(label, amount, false, chosen, width));
        if chosen {
            row = row.bg(style::c(p.list_selected_background));
        }
        if bars {
            row = row.child(track(item.number("share").unwrap_or_default()));
        }
        if enabled && focused && cursor.index == i {
            let ink = if chosen { p.list_selected_item_text } else { p.keyboard_navigation };
            row = row.child(canvas(move |g, b| style::frame_rect(g, b, style::c(ink))).paint_key(style::key(ink)).absolute().inset_0());
        }
        if let Some((event, arg)) = n.breakdown_pick(item)
            && let Some(pick) = gestures::BreakdownPick::new(n, &arg)
        {
            let key = n.key.clone();
            let id = item.key.clone();
            row = row.on_click(cx.listener(move |w: &mut Window, e: &ClickEvent, cx| {
                if !e.standard_click() {
                    return;
                }
                cx.stop_propagation();
                if let Some(cursor) = w.controls.scroll.get_mut(&key).and_then(|s| s.cursor.0.as_mut()) {
                    cursor.item.clone_from(&id);
                    cursor.index = i;
                    cursor.focus.focus(cx);
                }
                w.invoke_guarded(&key, event, vec![arg.clone()], gestures::Guard::Breakdown(pick.clone()), cx);
            }));
        }
        row
    });
    let mut well = well.focused(focused).children(rows).into_element();
    // A tile can lose both height and the bars below each label. Keep a
    // visible selection in sight, unless the user already scrolled past it.
    let before = handle.bounds().size;
    let y = -handle.offset().y;
    let keep = if focused && enabled { Some(cursor.index) } else { scroll.bring };
    if let Some(index) = keep
        && let Some(row) = handle.bounds_for_item(index)
        && row.top() >= y - px(1.)
        && row.bottom() <= y + before.height + px(1.)
    {
        let handle = handle.clone();
        well = well.on_bounds_changed(move |_, cx| {
            if handle.bounds().size != before {
                handle.scroll_to_item(cx, index);
            }
        });
    }
    if n.flag("disabled") {
        return well;
    }
    let key = n.key.clone();
    well.tab_stop().track_focus(&cursor.focus).on_focus_changed(|_, cx| cx.invalidate_owner()).on_key_down(cx.listener(move |w: &mut Window, e: &KeyDownEvent, cx| keyboard(w, &key, e, cx)))
}
