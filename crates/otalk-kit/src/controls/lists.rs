//! ItemList measures each item. Rows publishes a slice of a list with
//! a fixed pitch. Both give the list focus and keep the cursor by key.

mod input;
mod model;

use std::sync::{Arc, Weak};

use super::*;
pub(super) use input::{mixed_action, mixed_click};
pub(crate) use model::Target;
use model::{Key, Model, Slice};
use olo_kit::{FocusHandle, MouseButton, MouseDownEvent, Pixels};

// Reserve the selection mark and its gap even on unselected rows.
const MARK_WIDTH: f32 = m::TIGHT / 2.;
pub(crate) const ROW_INSET: f32 = MARK_WIDTH + m::SELECTION_PAD;

pub(crate) fn heading(n: &Node) -> bool {
    model::heading(n)
}

pub(super) fn has_control(row: &Node) -> bool {
    row.children.iter().any(model::nested)
}

pub(super) fn row_contents(item: &Node, contents: Element) -> Element {
    // The selection belongs to the row, outside the dimmed label.
    // Buttons and other embedded controls already dim themselves.
    if item.flag("disabled") && !heading(item) && !has_control(item) { contents.opacity(if theme::palette().is_dark() { 0.6 } else { 0.56 }) } else { contents }
}

fn complete(list: &Node) -> bool {
    list.kind != "Rows" || list.usize("count") == list.children.len()
}

pub(super) fn actionable(list: &Node) -> bool {
    list.children.iter().any(model::item)
}

#[derive(Default)]
pub(crate) struct Navigation {
    focus: FocusHandle,
    owner: Weak<()>,
    model: Model,
    pitch: Option<f32>,
    mixed: bool,
    source: (u32, u32),
    member: Option<(Key, FocusHandle)>,
    enabled: bool,
    pressed: Option<Key>,
    last_click: Option<(Key, bool)>,
}

fn in_view(scroll: &ScrollHandle, top: Pixels, bottom: Pixels, cx: &Cx<Window>) -> bool {
    let y = -scroll.visual_offset().y;
    let room = scroll.bounds().size.height;
    let slack = px(0.5 / cx.scale_factor() + 0.01);
    if bottom - top > room + slack {
        return top < y + room && bottom > y;
    }
    top >= y - slack && bottom <= y + room + slack
}

impl Scroller {
    pub(super) fn position_list(&self, at: ListPosition, cx: &mut Cx<Window>) {
        match at {
            // A tall first row starts at the top even when its bottom
            // extends past the well during a resize.
            ListPosition::Row(0) => self.handle.set_offset_once_laid_out(cx, point(px(0.), px(0.))),
            ListPosition::Row(row) => self.handle.scroll_to_item(cx, row),
            ListPosition::Saved(y) => self.handle.set_offset_once_laid_out(cx, point(self.handle.offset().x, px(y))),
        }
    }

    pub(super) fn navigation(&self) -> Option<&Navigation> {
        self.list.as_deref().filter(|list| list.enabled)
    }

    pub(super) fn item_to_keep(&self, cx: &Cx<Window>) -> Option<usize> {
        if self.pending.get().is_some() {
            return None;
        }
        let Some(list) = self.navigation() else {
            return self.bring.filter(|&index| self.handle.bounds_for_item(index).is_some_and(|row| in_view(&self.handle, row.top(), row.bottom(), cx)));
        };
        let index = if list.focused(cx) { list.model.at() } else { self.bring }?;
        list.in_view(&self.handle, index, cx).then_some(index)
    }
}

impl Controls {
    fn list_mut(&mut self, key: &str) -> Option<&mut Navigation> {
        self.scroll.get_mut(key)?.list.as_deref_mut()
    }

    pub(crate) fn list_scrolled(&mut self, key: &str, y: Pixels, cx: &mut Cx<Window>) {
        if let Some(list) = self.list_mut(key)
            && list.model.scrolled(y.into(), cx.scale_factor())
        {
            cx.invalidate();
        }
    }
}

impl Navigation {
    pub(super) fn enabled(&self) -> bool {
        self.enabled
    }

    pub(crate) fn focused(&self, cx: &Cx<Window>) -> bool {
        self.focus.is_focused(cx)
    }

    pub(super) fn sync(&mut self, list: &Node, owner: &Arc<()>, bring: Option<usize>, serial: u64, cx: &Cx<Window>) -> Option<usize> {
        let virtual_rows = list.kind == "Rows";
        let source = (list.start, list.end);
        let same = self.pitch.is_some() == virtual_rows && self.source == source;
        let owner = Arc::downgrade(owner);
        if !self.owner.ptr_eq(&owner) {
            *self = Self { owner, focus: self.focus.clone(), ..Default::default() };
        } else if !same {
            // A different list can reuse the old list and row IDs.
            *self = Self { owner, ..Default::default() };
        }
        self.pitch = virtual_rows.then(|| table::height(list));
        let slice = Slice::read(list);
        self.source = source;
        let was_mixed = self.mixed;
        // A later slice may contain an editor the first one didn't.
        // Keep its Tab order even after it scrolls out of the slice.
        let complete = complete(list);
        // A menu on the list also needs its own Tab stop. Its children
        // keep their individual focus and click identities.
        self.mixed = !list.callbacks.is_empty() || slice.mixed || (!complete && self.mixed);
        let focused = self.focused(cx);
        let available = !(list.flag("disabled") || list.flag("hidden") || list.flag("away") || list.flag("secret"));
        self.enabled = available && !self.mixed && (slice.may_have_items() || (self.enabled && (focused || slice.partial())));
        // Keep a completed click across a redraw only while the same
        // job and its controls stay in this list.
        if let Some((key, nested)) = &self.last_click
            && (!available || !model::has_item(list, key, *nested))
        {
            self.last_click = None;
        }
        // A sibling can change which element owns Tab. Move the same
        // focus handle only when the list and its focused job survive.
        if complete && available && same && self.mixed != was_mixed {
            if self.mixed {
                if focused
                    && let Some(row) = self.model.active()
                    && model::has_item(list, &row.key, false)
                {
                    self.member = Some((row.key.clone(), std::mem::take(&mut self.focus)));
                }
            } else if let Some((key, handle)) = self.member.take()
                && handle.is_focused(cx)
                && let Some(index) = (0..slice.total).find(|&i| slice.key(i) == Some(&key))
            {
                self.focus = handle;
                self.model.publish(slice, bring, serial, true);
                self.model.cursor = Some(model::Cursor { index, key });
                return Some(index);
            }
        }
        if !self.enabled {
            self.pressed = None;
            self.model = Model::default();
            return None;
        }
        self.model.publish(slice, bring, serial, focused)
    }

    pub(super) fn cancel(&mut self) {
        self.model.cancel();
        self.pressed = None;
        self.last_click = None;
    }

    fn bounds(&self, scroll: &ScrollHandle, index: usize) -> Option<(Pixels, Pixels)> {
        if let Some(h) = self.pitch { Some((px(h * index as f32), px(h * (index + 1) as f32))) } else { scroll.bounds_for_item(index).map(|b| (b.top(), b.bottom())) }
    }

    pub(crate) fn span(&self, scroll: &ScrollHandle) -> Option<(Pixels, Pixels)> {
        self.bounds(scroll, self.model.at()?)
    }

    fn in_view(&self, scroll: &ScrollHandle, index: usize, cx: &Cx<Window>) -> bool {
        let Some((top, bottom)) = self.bounds(scroll, index) else { return false };
        in_view(scroll, top, bottom, cx)
    }

    pub(super) fn reveal(&mut self, scroll: &ScrollHandle, index: usize, reflow: bool, cx: &mut Cx<Window>) {
        // A new ItemList frame may have reordered or resized any row.
        if reflow && self.pitch.is_none() {
            scroll.scroll_to_item(cx, index);
            return;
        }
        let Some((mut top, bottom)) = self.bounds(scroll, index) else { return };
        let room = scroll.bounds().size.height;
        let group = self.model.slice.group(index);
        if group != index
            && let Some((start, _)) = self.bounds(scroll, group)
            && bottom - start <= room
        {
            top = start;
        }
        scroll.reveal(cx, top, bottom);
        if self.model.waiting().is_some() {
            let y = scroll.offset().y;
            self.model.pending_y = Some(f32::from(if top < -y {
                -top
            } else if bottom > room - y {
                room - bottom
            } else {
                y
            }));
        }
    }

    pub(super) fn track_item(&self, item: Element, list: &Node, row: &Node, cx: &mut Cx<Window>) -> Element {
        if !self.mixed || !model::item(row) {
            return item;
        }
        let key = Key::of(row);
        // A different list expression can reuse the same list and job IDs.
        let nested = has_control(row);
        let item = item.id(style::key((self.source, &key, nested)));
        if nested {
            return item;
        }
        let parent = list.key.clone();
        let focus = self.member.as_ref().filter(|(k, _)| *k == key).map(|(_, f)| f.clone()).unwrap_or_default();
        item.track_focus(&focus).on_focus_changed(cx.listener(move |w: &mut Window, focused: &bool, cx| {
            if *focused
                && focus.is_focused(cx)
                && let Some(nav) = w.controls.list_mut(&parent)
            {
                nav.member = Some((key.clone(), focus.clone()));
            }
        }))
    }

    pub(super) fn attach(&self, element: Element, node: &Node, handle: &ScrollHandle, cx: &mut Cx<Window>) -> Element {
        // Retire the old stop when focus transfers to an individual row.
        // If a new page reveals an editor, let Tab leave the list first.
        let element = element.id(style::key((&node.key, &node.kind, self.source, self.mixed && complete(node))));
        let focused = self.focused(cx);
        if !self.enabled && !focused {
            return element;
        }
        let mut element = element.tab_stop().track_focus(&self.focus);
        if self.enabled {
            let active = self.model.active().filter(|_| focused).map(|r| r.index);
            let missing = focused && active.is_none() && !self.model.replaced() && (self.model.waiting().is_some() || self.model.at().is_some_and(|i| self.in_view(handle, i, cx)));
            element = element.agent_position(active, self.model.slice.total).agent_busy(missing);
        }
        let key = node.key.clone();
        let focus_key = key.clone();
        element
            .on_focus_changed(cx.listener(move |w: &mut Window, focused: &bool, cx| {
                let Some(scroll) = w.controls.scroll.get_mut(&focus_key) else { return };
                let Some(list) = scroll.list.as_deref_mut() else { return };
                list.model.keyboard = *focused;
                if !*focused {
                    list.cancel();
                    if !list.model.slice.has_items() && !list.model.slice.partial() {
                        list.enabled = false;
                    }
                } else if list.enabled
                    && let Some(index) = list.model.enter()
                {
                    list.reveal(&scroll.handle, index, false, cx);
                    w.request_list_row(&focus_key, index, cx);
                }
                cx.invalidate();
            }))
            .on_key_down(cx.listener(move |w: &mut Window, e: &KeyDownEvent, cx| input::keyboard(w, &key, e, cx)))
    }

    pub(crate) fn row(&self, mut line: Element, list: &str, index: usize, item: &Node, gestures: &gestures::Gestures, cx: &mut Cx<Window>) -> Element {
        if item.flag("away") || item.flag("hidden") || item.flag("secret") {
            return line;
        }
        if heading(item) {
            return line.agent("Heading", title(item)).agent_position(Some(index), self.model.slice.total);
        }
        if item.kind != "ListItem" {
            return line;
        }
        let chosen = item.flag("selected");
        let key = self.model.slice.key(index);
        line = line.agent("ListItem", title(item)).agent_position(Some(index), self.model.slice.total).agent_selected(Some(chosen)).agent_clickable(key.is_some());
        if let Some(value) = item.props.get("value").and_then(Value::as_str) {
            line = line.agent_value(value.to_owned());
        }
        if !item.string("tip").is_empty() {
            line = tip::on_row(line, item.key.clone(), item.string("tip").to_owned());
        }
        let p = theme::palette();
        let cursor = key.is_some() && self.focused(cx) && self.model.keyboard && self.model.active().is_some_and(|cursor| cursor.index == index);
        if chosen || cursor {
            let ink = olo_kit::palette::readable(p.keyboard_navigation, p.list_selected_background, 3.);
            if chosen {
                line = line.bg(style::c(p.list_selected_background)).child(div().absolute().left(px(0.)).top(px(0.)).bottom(px(0.)).w(px(MARK_WIDTH)).bg(style::c(ink)));
            }
            if cursor {
                let pad = m::SELECTION_PAD / 2.;
                let outline = canvas(move |g, b| style::frame_rect(g, b, style::c(ink))).paint_key(style::key(ink)).absolute().inset(px(pad));
                line = line.child(if chosen { outline.left(px(m::SELECTION_PAD)) } else { outline });
            }
        }
        let Some(key) = key else { return line.disabled(item.flag("disabled")) };
        if !chosen {
            let hover = item.color("hover").unwrap_or_else(|| style::c(p.shade(p.list_background, 1.08)));
            line = line.hover(|s| s.bg(hover));
        }
        let list = std::rc::Rc::new((list.to_owned(), key.clone()));
        let down = list.clone();
        line = line
            .active(|s| s.bg(style::c(p.list_selected_background)))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |w: &mut Window, _: &MouseDownEvent, cx| {
                    if let Some(list) = w.controls.list_mut(&down.0)
                        && list.model.slice.key(index) == Some(&down.1)
                    {
                        if list.last_click.as_ref().is_some_and(|(key, _)| key != &down.1) {
                            list.last_click = None;
                        }
                        list.pressed = Some(down.1.clone());
                        list.model.click(index);
                        cx.invalidate();
                    }
                }),
            )
            .on_click(cx.listener(move |w: &mut Window, e: &ClickEvent, cx| {
                if e.standard_click() {
                    cx.stop_propagation();
                    input::click(w, &list.0, index, &list.1, e, cx);
                }
            }));
        gestures::bind(line, item, gestures, cx)
    }
}

pub(crate) fn placeholders(content: Element, list: &str, cx: &mut Cx<Window>) -> Element {
    let key = list.to_owned();
    content.on_mouse_down(
        MouseButton::Left,
        cx.listener(move |w: &mut Window, e: &MouseDownEvent, cx| {
            let Some(scroll) = w.controls.scroll.get_mut(&key) else { return };
            let Some(list) = scroll.list.as_deref_mut().filter(|n| n.enabled) else { return };
            let Some(pitch) = list.pitch else { return };
            let y = f32::from(e.position.y - scroll.handle.bounds().top() - scroll.handle.visual_offset().y);
            let index = (y / pitch) as usize;
            if y >= 0. && index < list.model.slice.total && !list.model.slice.loaded(index) {
                list.cancel();
                list.model.click(index);
                list.model.pending_y = Some(scroll.handle.offset().y.into());
                w.request_list_row(&key, index, cx);
                cx.invalidate();
            }
        }),
    )
}
