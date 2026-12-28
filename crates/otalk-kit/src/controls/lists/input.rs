use super::*;

impl Window {
    // The user can reach a missing row without moving the scroll bar.
    // Ask for the visible slice in that case, using the grid's margins.
    pub(super) fn request_list_row(&mut self, key: &str, index: usize, cx: &mut Cx<Self>) {
        let Some(scroll) = self.controls.scroll.get(key) else { return };
        let Some(list) = scroll.navigation() else { return };
        let Some(pitch) = list.pitch else { return };
        if list.model.slice.loaded(index) || !list.in_view(&scroll.handle, index, cx) {
            return;
        }
        let area = scroll.handle.bounds().size;
        let span = table::row_range(pitch, -f32::from(scroll.handle.offset().y), f32::from(area.height));
        self.visible(key, span, 0..1, cx);
    }
}

fn page(list: &Navigation, handle: &ScrollHandle, at: usize, down: bool) -> usize {
    let room = handle.bounds().size.height;
    if let Some(pitch) = list.pitch {
        let by = ((f32::from(room) / pitch).floor() as usize).saturating_sub(1).max(1);
        return if down { at.saturating_add(by) } else { at.saturating_sub(by) };
    }
    // Headings and wrapped rows take up space even when they can't be chosen.
    let Some(start) = handle.bounds_for_item(at) else { return at };
    let distance = (room - start.size.height).max(px(0.));
    let mut to = at;
    if down {
        for index in at + 1..list.model.slice.total {
            let Some(row) = handle.bounds_for_item(index) else { break };
            if to != at && row.top() > start.top() + distance {
                break;
            }
            to = index;
        }
    } else {
        for index in (0..at).rev() {
            let Some(row) = handle.bounds_for_item(index) else { break };
            if to != at && row.top() < start.top() - distance {
                break;
            }
            to = index;
        }
    }
    to
}

pub(super) fn keyboard(w: &mut Window, key: &str, event: &KeyDownEvent, cx: &mut Cx<Window>) {
    let Some(scroll) = w.controls.scroll.get_mut(key) else { return };
    let Some(list) = scroll.list.as_deref_mut() else { return };
    let k = &event.keystroke;
    if !list.focused(cx) || k.composing {
        return;
    }
    let command = k.key.as_str();
    if (command == "menu" || (command == "f10" && k.modifiers.shift))
        && let Some(row) = list.model.active()
    {
        let id = row.key.id.clone();
        let handle = &scroll.handle;
        let mut center = handle.bounds().center();
        if let Some((top, bottom)) = list.bounds(handle, row.index) {
            center.y = handle.bounds().top() + handle.visual_offset().y + (top + bottom) * 0.5;
        }
        if w.component_node(&id).is_some_and(gestures::enabled) {
            cx.stop_propagation();
            w.popup_actions(&id, center, cx);
        }
        return;
    }
    if k.modifiers.modified() {
        return;
    }
    let activate = matches!(command, "enter" | "space");
    if !activate && !matches!(command, "up" | "down" | "home" | "end" | "pageup" | "pagedown") {
        return;
    }
    // Keep Return away from the default button even if a worker just
    // removed every item or discovered a nested editor in this slice.
    cx.stop_propagation();
    if !list.enabled || (activate && event.is_held) || list.model.slice.total == 0 {
        return;
    }
    list.model.keyboard = true;
    let Some(at) = list.model.at() else { return };
    let handle = &scroll.handle;
    if activate {
        if let Some(row) = list.model.active()
            && list.in_view(handle, at, cx)
        {
            let row = row.key.clone();
            submit(w, key, &row, if command == "enter" { Action::Return } else { Action::Space }, cx);
        } else {
            list.reveal(handle, at, false, cx);
            w.request_list_row(key, at, cx);
        }
    } else {
        let forward = matches!(command, "down" | "home" | "pagedown");
        let to = match command {
            "up" => at.saturating_sub(1),
            "down" => at.saturating_add(1),
            "home" => 0,
            "end" => list.model.slice.total - 1,
            _ => page(list, handle, at, forward),
        };
        if let Some(index) = list.model.browse(to, forward) {
            list.reveal(handle, index, false, cx);
            w.request_list_row(key, index, cx);
        }
    }
    cx.invalidate();
}

pub(super) fn click(w: &mut Window, list: &str, index: usize, item: &Key, e: &ClickEvent, cx: &mut Cx<Window>) {
    let Some(nav) = w.controls.list_mut(list) else { return };
    if !nav.enabled || nav.model.slice.key(index) != Some(item) || (!e.is_keyboard() && nav.pressed.take().as_ref() != Some(item)) {
        return;
    }
    nav.model.click(index);
    nav.focus.focus(cx);
    cx.invalidate();
    submit(w, list, item, Action::click(e), cx);
}

// Rows with nested controls stay in the ordinary Tab order. Their own
// keyboard action still needs the same checks as a full-width list row.
pub(in crate::controls) fn mixed_action(w: &mut Window, key: &str, enter: bool, cx: &mut Cx<Window>) -> bool {
    mixed(w, key, if enter { Action::Return } else { Action::Space }, cx)
}

pub(in crate::controls) fn mixed_click(w: &mut Window, key: &str, e: &ClickEvent, cx: &mut Cx<Window>) -> bool {
    mixed(w, key, Action::click(e), cx)
}

fn mixed(w: &mut Window, key: &str, action: Action, cx: &mut Cx<Window>) -> bool {
    let Some(view) = w.component_view() else { return false };
    let Some(item) = view.walk().find(|n| n.key == key && model::item(n)) else { return false };
    let Some(parent) = view.walk().find(|n| model::contains(n, item)) else { return false };
    let list = parent.key.clone();
    let row = Key::of(item);
    submit(w, &list, &row, action, cx);
    true
}

enum Action {
    Click { twice: bool },
    Space,
    Return,
}

impl Action {
    fn click(e: &ClickEvent) -> Self {
        if e.is_keyboard() { Self::Space } else { Self::Click { twice: e.click_count() == 2 } }
    }
}

fn submit(w: &mut Window, list: &str, item: &Key, action: Action, cx: &mut Cx<Window>) {
    let Some(node) = w.component_node(&item.id) else { return };
    let nested = has_control(node);
    let press = node.callbacks.contains_key("press");
    let twice = node.callbacks.contains_key("double_press");
    let Some(parent) = w.component_node(list) else { return };
    let virtual_rows = parent.kind == "Rows";
    let parent_source = (parent.start, parent.end);
    let mixed = w.controls.scroll.get(list).and_then(Scroller::navigation).is_none();
    let double_click = w.controls.list_mut(list).is_some_and(|nav| {
        let previous = nav.last_click.take();
        if let Action::Click { twice } = action {
            nav.last_click = Some((item.clone(), nested));
            twice && previous.is_some_and(|(key, controls)| key == *item && controls == nested)
        } else {
            false
        }
    });
    // The first click already sent press. Return supplies both clicks.
    let single = press && !(twice && double_click);
    let double = twice && (double_click || matches!(action, Action::Return) || (!press && matches!(action, Action::Space)));
    let mut after_press = None;
    for action in [single.then_some("press"), double.then_some("double_press")].into_iter().flatten() {
        let target = Target { list: list.to_owned(), virtual_rows, nested, parent_source, item: item.clone(), action, after_press };
        let guard = gestures::Guard::Item(Box::new(target));
        let Some(serial) = w.invoke_item(&item.id, action, guard, cx) else { break };
        after_press = Some(serial);
        if !mixed && let Some(nav) = w.controls.list_mut(list) {
            nav.model.requested(serial, item.clone());
        }
    }
}
