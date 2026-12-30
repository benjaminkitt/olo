//! The messages of one agent, open over the message bar: their heading, and a well with every
//! message people sent it and its replies, a conversation after another, the newest by the bar.
//!
//! - It keeps what is in view where it is as anything changes round it (a message comes, its
//!   height changes, a long message opens), or stays at the end where it is there.
//! - A new reply is seen once its first line has been on screen in the window in use. It
//!   keeps its dot till the messages are closed.
//! - It has the messages near the end alone at first, and more as it is scrolled up.

use std::ops::ControlFlow;

use olo_armada_proto::pin_board::ReceiptState;
use olo_armada_proto::replies::ThreadMessage;
use olo_kit::widgets::{EmptyState, LinkButton, ScrollView};
use olo_kit::{ClickEvent, FocusHandle, KeyDownEvent, MouseDownEvent, Point, ScrollHandle};

use super::super::*;
use super::{End, draw_end};
use crate::message_words::{MessageWords, MessageWordsEvent, WIDEST};
use crate::pins::comments::{author_mark, count_disc, receipt_mark, when_said};

/// Where a message's mark is, from the well's inner edge, and its words from there; its head
/// row; the dot of a new one.
const MARK_AT: f32 = 28.0;
pub(super) const WORDS_AT: f32 = 22.0;
pub(super) const HEAD_ROW: f32 = 18.0;
const MARK: f32 = olo_kit::person::MARK_ROW;
const DOT: f32 = 6.0;
const DOT_AT: f32 = 17.5;
/// Between two messages of a conversation, and on each side of the line between two.
const BETWEEN: f32 = 9.0;
/// Over the first message and under the last.
const PADDING: f32 = 8.0;
/// The ground of the message selected: over its head row, and under its last line.
const GROUND: (f32, f32) = (4.0, 5.0);
/// The control that opens a message's menu.
const MENU_MARK: f32 = 16.0;
/// A receipt's row, and the room over it.
const RECEIPT_ROW: f32 = 15.0;
const RECEIPT_GAP: f32 = 3.0;
/// How many messages it has at first, and how many more each time its top nears.
const FEW: usize = 20;
/// How near its top is, in points.
const NEAR: f32 = 160.0;
/// The heading's row, and the gap to the well.
pub(crate) const HEAD: f32 = m::LABEL_ROW;
pub(crate) const HEAD_GAP: f32 = m::TIGHT;

/// What a [`Drawer`] tells the window.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum DrawerEvent {
    /// Its latch: closed.
    Close,
    /// Message `0` answered from the message bar.
    Reply(String),
    /// Activity shown, at event `0` where it names one.
    Activity(Option<u64>),
    /// These new replies' first lines have been on screen.
    Seen(Vec<u64>),
    /// The top is near and it has nothing older.
    Older,
    /// The keyboard goes back to the message bar.
    Leave,
    /// Reading failed: asked for again.
    Again,
}

/// Where it scrolls to once laid out.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Place {
    /// The oldest new reply, else the end.
    New,
    /// A message, chosen too.
    Message(String),
}

/// What it shows, as the window has it.
#[derive(Clone, Default)]
pub(crate) struct Shown {
    /// The agent's key, and its handle.
    pub key: String,
    pub handle: String,
    /// None: still being read.
    pub messages: Option<Rc<Vec<ThreadMessage>>>,
    pub more: bool,
    /// They are being read, those here from before.
    pub reading: bool,
    /// Why they couldn't be read.
    pub trouble: Option<String>,
    /// The events of the replies that are new to the person.
    pub new: Vec<u64>,
    /// The agent is still one of the project.
    pub here: bool,
    /// Who is typing to it.
    pub typing: Option<(End, String)>,
    pub width: f32,
}

pub(crate) enum DrawerMsg {
    Menu(String, Bounds<Pixels>),
    MenuClosed,
    Tell(DrawerEvent),
    Newest,
}

pub(crate) struct Drawer {
    shown: Shown,
    /// The first message it has put in.
    first: usize,
    words: HashMap<String, Child<MessageWords>>,
    scroll: ScrollHandle,
    focus: FocusHandle,
    selected: Option<String>,
    hovered: Option<String>,
    /// The message whose menu is open from its mark.
    menu: Option<String>,
    /// Those that were new while it has been open.
    dots: HashSet<String>,
    /// Those whose first line has been on screen, the window in use or not.
    sighted: HashSet<String>,
    /// The events told seen.
    told: HashSet<u64>,
    place: Option<Place>,
    /// A place asked for, to be laid out once more at least.
    places: u64,
    /// Its size and how far it scrolls, as it was last put in place.
    settled: Option<(Pixels, Pixels, Pixels)>,
    at_end: bool,
    /// The first message in view, and its top under the view's.
    anchor: Option<(String, f32)>,
    /// The window is the one in use.
    active: bool,
}

impl Drawer {
    pub(crate) fn new() -> Drawer {
        Drawer {
            shown: Shown::default(),
            first: 0,
            words: HashMap::new(),
            scroll: ScrollHandle::new(),
            focus: FocusHandle::new(),
            selected: None,
            hovered: None,
            menu: None,
            dots: HashSet::new(),
            sighted: HashSet::new(),
            told: HashSet::new(),
            place: None,
            places: 0,
            settled: None,
            at_end: true,
            anchor: None,
            active: true,
        }
    }

    fn messages(&self) -> &[ThreadMessage] {
        self.shown.messages.as_deref().map_or(&[], Vec::as_slice)
    }

    fn is_new(&self, message: &ThreadMessage) -> bool {
        message.seq.is_some_and(|seq| self.shown.new.contains(&seq) && !self.told.contains(&seq))
    }

    /// Whether it has the messages of the agent whose key is `key`.
    pub(crate) fn shows(&self, key: &str) -> bool {
        self.shown.key == key
    }

    /// Opened with an agent's messages: at `place`, with nothing of how it was left.
    pub(crate) fn open_at(&mut self, shown: Shown, place: Place, cx: &mut Cx<Self>) {
        (self.selected, self.menu, self.anchor, self.hovered) = Default::default();
        self.words.clear();
        self.told.clear();
        self.dots.clear();
        self.sighted.clear();
        self.shown = Shown::default();
        self.set(shown, cx);
        self.go(place, cx);
    }

    /// Brought to `place`, as it is open.
    pub(crate) fn go(&mut self, place: Place, cx: &mut Cx<Self>) {
        self.place = Some(place);
        self.places += 1;
        cx.invalidate();
    }

    pub(crate) fn set(&mut self, shown: Shown, cx: &mut Cx<Self>) {
        let same = match (&self.shown.messages, &shown.messages) {
            (Some(a), Some(b)) => Rc::ptr_eq(a, b),
            (None, None) => true,
            _ => false,
        } && (&self.shown.key, self.shown.more, &self.shown.trouble, &self.shown.new, self.shown.here, &self.shown.typing, self.shown.width)
            == (&shown.key, shown.more, &shown.trouble, &shown.new, shown.here, &shown.typing, shown.width);
        // (That they are being read changes only when a place asked for is gone to.)
        if same && (self.place.is_none() || self.shown.reading == shown.reading) {
            self.shown.reading = shown.reading;
            return;
        }
        // (The one it had first is the first it has still, however many came before it.)
        let had = self.messages().get(self.first).map(|m| m.id.clone());
        self.shown = shown;
        self.told.retain(|seq| self.shown.new.contains(seq));
        let len = self.messages().len();
        self.first = had.and_then(|id| self.messages().iter().position(|m| m.id == id)).unwrap_or_else(|| len.saturating_sub(FEW));
        // (Older ones read change nothing that is laid out: the place asked for is looked for
        // among them all the same.)
        if self.place.is_some() {
            self.places += 1;
        }
        let ids: HashSet<&String> = self.shown.messages.iter().flat_map(|m| m.iter()).map(|m| &m.id).collect();
        self.words.retain(|id, _| ids.contains(id));
        let new: Vec<String> = self.messages().iter().filter(|m| self.is_new(m)).map(|m| m.id.clone()).collect();
        self.dots.extend(new);
        cx.invalidate();
    }

    pub(crate) fn window_active(&mut self, active: bool, cx: &mut Cx<Self>) {
        self.active = active;
        self.look(cx);
    }

    pub(crate) fn takes_keyboard(&self, cx: &mut Cx<Self>) {
        self.focus.focus(cx);
        cx.invalidate();
    }

    /// The words of the message chosen in it, while it has the keyboard.
    pub(crate) fn copies(&self, cx: &olo_kit::WindowCx) -> Option<String> {
        self.focus.is_focused(cx).then_some(())?;
        let id = self.selected.as_ref()?;
        self.messages().iter().find(|m| m.id == *id).map(|m| m.text.clone())
    }

    /// How many new replies haven't been on screen.
    fn out_of_sight(&self) -> usize {
        self.messages().iter().filter(|m| self.is_new(m) && !self.sighted.contains(&m.id)).count()
    }

    /// Where message `i` of those there are is laid out: its top and its foot, in what scrolls.
    fn laid(&self, i: usize) -> Option<(Pixels, Pixels)> {
        self.scroll.bounds_for_item(i.checked_sub(self.first)?).map(|b| (b.top(), b.bottom()))
    }

    /// The room over message `i`: its line, or the gap.
    fn over(&self, i: usize) -> f32 {
        match i.checked_sub(1).filter(|_| i > self.first) {
            None => PADDING,
            Some(before) if self.messages()[before].thread != self.messages()[i].thread => 2.0 * BETWEEN + 1.0,
            Some(_) => BETWEEN,
        }
    }

    /// Laid out, or its size changed: put where it was asked to be, else kept where it was.
    fn laid_out(&mut self, cx: &mut Cx<Self>) {
        if self.messages().is_empty() {
            return;
        }
        let (view, max) = (self.scroll.bounds().size, self.scroll.max_offset().height);
        let now = (view.width, view.height, max);
        if let Some(place) = self.place.clone() {
            if self.put(&place, cx).is_continue() {
                return;
            }
            self.place = None;
        } else if self.settled != Some(now) {
            let to = match &self.anchor {
                Some((id, at)) if !self.at_end => self.messages().iter().position(|m| m.id == *id).and_then(|i| self.laid(i)).map(|(top, _)| px(*at) - top),
                _ => None,
            };
            self.scroll.set_offset(cx, point(px(0.0), to.unwrap_or(-max)));
        }
        self.settled = Some(now);
        self.moved(cx);
    }

    /// Scrolled to `place`. Continue: it isn't there yet, and is once more is laid out or read
    /// (what is being read may have it; else the older ones, asked for till it is).
    fn put(&mut self, place: &Place, cx: &mut Cx<Self>) -> ControlFlow<()> {
        let (at, all_read) = match place {
            Place::New => (self.messages().iter().position(|m| self.is_new(m)), self.shown.new.iter().all(|seq| self.messages().iter().any(|m| m.seq == Some(*seq)))),
            Place::Message(id) => {
                let at = self.messages().iter().position(|m| m.id == *id);
                (at, at.is_some())
            }
        };
        if !all_read && self.shown.reading {
            return ControlFlow::Continue(());
        }
        if !all_read && self.shown.more {
            cx.emit(DrawerEvent::Older);
            return ControlFlow::Continue(());
        }
        let Some(i) = at else {
            self.scroll.set_offset(cx, point(px(0.0), -self.scroll.max_offset().height));
            return ControlFlow::Break(());
        };
        if i < self.first {
            self.first = i;
            self.places += 1;
            cx.invalidate();
            return ControlFlow::Continue(());
        }
        let Some((top, _)) = self.laid(i) else { return ControlFlow::Continue(()) };
        if let Place::Message(id) = place {
            self.selected = Some(id.clone());
            cx.invalidate();
        }
        // (Its own room over it cut, but the well's padding.)
        let over = px((self.over(i) - PADDING).max(0.0));
        self.scroll.set_offset(cx, point(px(0.0), -(top + over)));
        ControlFlow::Break(())
    }

    /// Scrolled, by whatever moved it: what is in view now.
    fn moved(&mut self, cx: &mut Cx<Self>) {
        let (view, max, offset) = (self.scroll.bounds().size, self.scroll.max_offset().height, self.scroll.offset().y);
        // (Moved by a layout that isn't settled yet: that puts it back.)
        if self.settled != Some((view.width, view.height, max)) {
            return;
        }
        self.at_end = -offset >= max - px(1.0);
        self.anchor = (self.first..self.messages().len()).find_map(|i| self.laid(i).filter(|(_, foot)| *foot > -offset).map(|(top, _)| (self.messages()[i].id.clone(), f32::from(top + offset))));
        self.look(cx);
        if -offset < px(NEAR) && max > px(0.0) {
            if self.first > 0 {
                self.first = self.first.saturating_sub(FEW);
                cx.invalidate();
            } else if self.shown.more {
                cx.emit(DrawerEvent::Older);
            }
        }
    }

    /// The new replies whose first line is on screen: seen, where the window is in use.
    fn look(&mut self, cx: &mut Cx<Self>) {
        if self.place.is_some() || self.settled.is_none() {
            return;
        }
        let (view, offset) = (self.scroll.bounds().size.height, self.scroll.offset().y);
        let line = style::PLAIN_SIZE * style::LINE_HEIGHT;
        let on: Vec<(String, u64)> = (self.first..self.messages().len())
            .filter_map(|i| {
                let message = &self.messages()[i];
                let seq = message.seq.filter(|_| self.is_new(message))?;
                let first = self.laid(i)?.0 + px(self.over(i) + HEAD_ROW) + offset;
                (first >= px(0.0) && first + px(line) <= view).then(|| (message.id.clone(), seq))
            })
            .collect();
        if on.is_empty() {
            return;
        }
        let before = self.sighted.len();
        self.sighted.extend(on.iter().map(|(id, _)| id.clone()));
        if self.sighted.len() != before {
            cx.invalidate();
        }
        if self.active {
            let seqs: Vec<u64> = on.into_iter().map(|(_, seq)| seq).collect();
            self.told.extend(&seqs);
            cx.emit(DrawerEvent::Seen(seqs));
        }
    }

    /// The message chosen moved `by`, from the first or the last in view where none is.
    fn step(&mut self, by: isize, cx: &mut Cx<Self>) {
        let len = self.messages().len();
        if len == 0 {
            return;
        }
        let offset = self.scroll.offset().y;
        let view = self.scroll.bounds().size.height;
        let chosen = self.selected.as_ref().and_then(|id| self.messages().iter().position(|m| m.id == *id));
        let to = match chosen {
            Some(i) => i.saturating_add_signed(by).clamp(self.first, len - 1),
            None if by > 0 => (self.first..len).find(|i| self.laid(*i).is_some_and(|(top, _)| top >= -offset)).unwrap_or(len - 1),
            None => (self.first..len).rev().find(|i| self.laid(*i).is_some_and(|(top, _)| top < view - offset)).unwrap_or(len - 1),
        };
        self.selected = Some(self.messages()[to].id.clone());
        if let Some((top, foot)) = self.laid(to) {
            // (Taller than the well: its head and as much of it as fits.)
            let foot = foot.min(top + view);
            self.scroll.reveal(cx, top, foot + px(if to + 1 == len { PADDING } else { 0.0 }));
        }
        cx.invalidate();
    }

    fn key_down(&mut self, e: &KeyDownEvent, cx: &mut Cx<Self>) {
        let k = &e.keystroke;
        if !self.focus.is_focused(cx) || k.modifiers.modified() {
            return;
        }
        let page = self.scroll.bounds().size.height - px(2.0 * style::PLAIN_SIZE * style::LINE_HEIGHT);
        match k.key.as_str() {
            "up" => self.step(-1, cx),
            "down" => self.step(1, cx),
            "enter" => {
                let Some(id) = self.selected.clone() else { return };
                cx.emit(DrawerEvent::Reply(id));
            }
            "pageup" => self.scroll.scroll_by(cx, point(px(0.0), page)),
            "pagedown" => self.scroll.scroll_by(cx, point(px(0.0), -page)),
            "home" => self.scroll.set_offset(cx, point(px(0.0), px(0.0))),
            "end" => self.scroll.set_offset(cx, point(px(0.0), -self.scroll.max_offset().height)),
            "escape" => cx.emit(DrawerEvent::Leave),
            _ => return,
        }
        cx.stop_propagation();
    }

    /// Message `id`'s menu: under its mark, or at a place (one with no size).
    fn open_menu(&mut self, id: String, at: Bounds<Pixels>, cx: &mut Cx<Self>) {
        let Some(message) = self.messages().iter().find(|m| m.id == id) else { return };
        let (seq, text) = (message.seq, message.text.clone());
        // (Its event may have gone by the project's retention, and last words have none.)
        let menu = Menu::new("").item("Reply", "reply").item("Copy", "copy").item("Show in Activity", "activity").enabled(seq.is_some());
        let of = id.clone();
        let chosen = cx.listener(move |_: &mut Drawer, cmd: &str, cx| match cmd {
            "reply" => cx.emit(DrawerEvent::Reply(of.clone())),
            "copy" => olo_kit::clipboard::write(olo_kit::ClipboardItem::new_string(text.clone())),
            "activity" => cx.emit(DrawerEvent::Activity(seq)),
            _ => {}
        });
        self.selected = Some(id.clone());
        if at.size.width > px(0.0) {
            self.menu = Some(id);
            let view = cx.view_ref();
            olo_kit::menu::popup_then(cx, menu, at, olo_kit::Corner::BottomLeft, chosen, move |wcx| view.send(wcx, DrawerMsg::MenuClosed));
        } else {
            olo_kit::menu::context_menu(cx, menu, at.origin, chosen);
        }
        cx.invalidate();
    }

    /// Message `i`, `words_w` across its words.
    fn message_view(&mut self, i: usize, words_w: f32, keyboard: bool, cx: &mut Cx<Self>) -> Element {
        let messages = self.shown.messages.clone().unwrap_or_default();
        let message = &messages[i];
        let id = message.id.clone();
        let p = theme::palette();
        let selected = keyboard && self.selected.as_ref() == Some(&id);
        let surface = if selected { olo_theme::mix(p.document_background, p.list_selected_background, 0.45) } else { p.document_background };
        let over = self.over(i);
        let ruled = i > self.first && messages[i - 1].thread != message.thread;

        let words = match self.words.get(&id) {
            Some(words) => words,
            None => {
                let (said, scroll) = (format!("message {id}"), self.scroll.clone());
                let view = cx.new_view(move |_| MessageWords::new(said, true, Some(&scroll)));
                cx.subscribe(&view, |this: &mut Drawer, event: &MessageWordsEvent, _| {
                    let MessageWordsEvent::Unfolded = event;
                    // (What is in view stays where it is, at the end too: it opens in place.)
                    this.at_end = false;
                });
                self.words.entry(id.clone()).or_insert(view)
            }
        };
        words.update(cx, |w, cx| w.set(&message.text, words_w, surface, cx));

        let marked = self.hovered.as_ref() == Some(&id) || selected || self.menu.as_ref() == Some(&id);
        let head = Head::of(message, self.dots.contains(&id), MARK_AT, p.document_background);
        let head_w = head.width().min(MARK_AT + WORDS_AT + words_w - MENU_MARK);
        let head = div().flex().flex_row().items_center().h(px(HEAD_ROW)).child(head.draw(head_w)).children(marked.then(|| self.menu_mark(&id, cx)));

        let mut value = value_of(message, self.dots.contains(&id));
        let said = receipt_of(&messages, i, self.shown.here);
        if let Some((_, said)) = &said {
            value.push(said.clone());
        }
        let node = (message.text.clone(), value.join(", "));
        let rule = ruled.then(|| {
            canvas(|g, b| {
                let p = theme::palette();
                style::hline(g, b.left(), b.right(), b.top(), style::c(p.shade(p.panel_background, 0.94)));
            })
            .absolute()
            .left(px(PADDING))
            .right(px(PADDING))
            .top(px(BETWEEN))
            .h(px(1.0))
        });
        let whole = canvas(move |g, b| {
            if selected {
                style::fill_rect(g, style::snap(g, b), style::c(surface));
            }
            g.agent(olo_kit::agent::Node {
                role: "ListItem",
                name: Some(node.0.clone().into()),
                value: Some(node.1.clone().into()),
                bounds: Bounds::from_corners(point(b.left(), b.top() + px(GROUND.0)), point(b.right(), b.bottom() - px(GROUND.1))),
                enabled: true,
                clickable: true,
                focused: selected,
                ..Default::default()
            });
        })
        .absolute()
        .left(px(0.0))
        .right(px(0.0))
        .top(px(over - GROUND.0))
        .bottom(px(-GROUND.1));

        let (of, on_double, on_menu) = (id.clone(), id.clone(), id.clone());
        let mut item = div()
            .id(format!("message {id}"))
            .relative()
            .flex()
            .flex_col()
            .w_full()
            .flex_shrink_0()
            .pt(px(over))
            .on_hover(cx.listener(move |this: &mut Drawer, on: &bool, cx| {
                let was = this.hovered.clone();
                if *on {
                    this.hovered = Some(of.clone());
                } else if this.hovered.as_ref() == Some(&of) {
                    this.hovered = None;
                }
                if this.hovered != was {
                    cx.invalidate();
                }
            }))
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this: &mut Drawer, e: &MouseDownEvent, cx| {
                    this.open_menu(on_menu.clone(), Bounds { origin: e.position, size: Default::default() }, cx);
                    cx.stop_propagation();
                }),
            )
            .on_click(cx.listener(move |this: &mut Drawer, e: &ClickEvent, cx| {
                this.selected = Some(on_double.clone());
                if e.click_count() == 2 {
                    cx.emit(DrawerEvent::Reply(on_double.clone()));
                }
                cx.invalidate();
            }))
            .children(rule)
            .child(whole)
            .child(head)
            .child(div().pl(px(MARK_AT + WORDS_AT)).child(self.words[&id].element()));
        if let Some(files) = files_row(message, words_w) {
            item = item.child(files.pl(px(MARK_AT + WORDS_AT)));
        }
        if let Some((state, said)) = said {
            item = item.child(receipt_row(state, said, MARK_AT, words_w, p.document_background));
        }
        item.into_element()
    }

    /// The mark after a message's time, which opens its menu.
    fn menu_mark(&self, id: &str, cx: &mut Cx<Self>) -> Element {
        let open = self.menu.as_deref() == Some(id);
        let (view, of) = (cx.view_ref(), id.to_owned());
        olo_kit::widgets::control(format!("message {id} menu"), MENU_MARK, MENU_MARK, move |g, b, state| {
            let p = theme::palette();
            let on = open || state.pressed;
            if on {
                style::fill_rect(g, style::snap(g, b), style::c(p.menu_selected_background));
            }
            let ink = match (on, state.hovered || state.focused) {
                (true, _) => style::c(p.menu_selected_item_text),
                (false, true) => style::c(p.document_text),
                (false, false) => style::secondary_on(&p, p.document_background),
            };
            style::latch(g, b, true, ink);
            if state.focused {
                style::frame_rect(g, style::snap(g, b), style::c(p.keyboard_navigation));
            }
        })
        .look(open)
        .agent("Button", olo_kit::words::tr("Message Menu").to_owned(), None)
        .tip(olo_kit::words::tr("Message Menu").to_owned())
        .on_click(move |_, wcx| {
            let at = wcx.listener_bounds();
            view.send(wcx, DrawerMsg::Menu(of.clone(), at));
        })
        .into_element()
    }

    fn head(&self, cx: &mut Cx<Self>) -> Element {
        let count = self.out_of_sight();
        let width = self.shown.width;
        let activity = olo_kit::words::tr("Show in Activity");
        // (In a narrow window the way to Activity gives way: a message's menu has it.)
        let link = (width > 220.0 + olo_kit::widgets::link_button_width(activity))
            .then(|| LinkButton::new("Show in Activity").beside(style::PLAIN_SIZE).on_click(cx.msg_with(|_| DrawerMsg::Tell(DrawerEvent::Activity(None)))));
        let mut row = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(m::TIGHT))
            .w_full()
            .h(px(HEAD))
            .flex_shrink_0()
            .child(latch_heading(olo_kit::words::tr("Messages").to_owned(), true).on_click(cx.msg_with(|_| DrawerMsg::Tell(DrawerEvent::Close))).into_element().keeps_focus());
        if count > 0 {
            let said = olo_kit::words::count(count as u64, "1 new reply out of sight", "{n} new replies out of sight");
            let to = div()
                .id("messages out of sight")
                .keeps_focus()
                .on_click(cx.listener(|_: &mut Drawer, _: &ClickEvent, cx| cx.view_ref().send(cx, DrawerMsg::Newest)))
                .child(count_disc(count.to_string(), said));
            row = row.child(to);
        }
        // (Who is typing, as the line has it while they are closed.)
        let before = if link.is_some() { m::SPACING - m::TIGHT } else { 0.0 };
        let typing = self.shown.typing.clone().map(|end| {
            canvas(move |g, b| {
                let p = theme::palette();
                draw_end(g, &end, b, b.right(), b.size.width, p.panel_background);
                g.agent(olo_kit::agent::Node { role: "Label", name: Some(end.1.clone().into()), bounds: b, enabled: true, ..Default::default() });
            })
            .size_full()
        });
        row.child(div().flex_1().min_w_0().h(px(HEAD)).pr(px(before)).children(typing)).children(link).into_element()
    }

    /// What the well says with no message in it.
    fn nothing(&self, cx: &mut Cx<Self>) -> Element {
        let said = match (&self.shown.trouble, &self.shown.messages) {
            (Some(why), _) => EmptyState::new("Couldn’t Read the Messages").compact(true).detail(why.clone()).action("Try Again", cx.msg_with(|_| DrawerMsg::Tell(DrawerEvent::Again))).into_element(),
            (None, None) => StringView::new("Reading the messages…").dim(true).height(m::LABEL_ROW).into_element(),
            (None, Some(_)) => StringView::new(nothing_yet(&self.shown.handle)).dim(true).cut(true).centred(true).height(m::LABEL_ROW).into_element(),
        };
        div().size_full().flex().flex_col().items_center().justify_center().px(px(m::SPACING)).child(said).into_element()
    }
}

/// An agent people haven't written to since it was made.
pub(super) fn nothing_yet(handle: &str) -> String {
    olo_kit::tr!("{}’s replies show here.", handle)
}

/// What the sender of a message is.
pub(super) fn role_of(message: &ThreadMessage) -> &'static str {
    if message.last_words {
        olo_kit::words::tr("latest words in its terminal")
    } else if message.from.is_person() {
        olo_kit::words::tr_keyed("Comment Role Person", "person")
    } else {
        olo_kit::words::tr_keyed("Comment Role Agent", "agent")
    }
}

/// What an agent reads of a message beside its words: who wrote it, when, and what it is.
pub(super) fn value_of(message: &ThreadMessage, new: bool) -> Vec<String> {
    let mut value = vec![message.from.name().to_owned(), role_of(message).to_owned(), when_said(message.at)];
    if new {
        value.push(olo_kit::words::tr("new").to_owned());
    }
    if message.reply_to.is_some() {
        value.push(olo_kit::tr!("reply to {}", message.to.name()));
    }
    value
}

/// The names of the files sent with a message, under its words, `words_w` across.
pub(super) fn files_row(message: &ThreadMessage, words_w: f32) -> Option<Element> {
    let files = (!message.files.is_empty()).then(|| olo_kit::tr!("Files: {}", message.files.join(", ")))?;
    Some(div().pt(px(RECEIPT_GAP)).child(div().w(px(words_w)).child(StringView::new(files).small(true).dim(true).wrap(true))))
}

/// Where message `i` of `messages` stands, and the words for it: until it is answered, where
/// it was given. `here`: the agent it is for is still one of the project.
pub(super) fn receipt_of(messages: &[ThreadMessage], i: usize, here: bool) -> Option<(ReceiptState, String)> {
    let message = &messages[i];
    let state = message.state?;
    let answers = |m: &ThreadMessage| m.reply_to.as_ref() == Some(&message.id) || (!m.from.is_person() && message.from.is_person());
    if state == ReceiptState::Delivered && messages[i + 1..].iter().take_while(|m| m.thread == message.thread).any(answers) {
        return None;
    }
    Some((state, receipt_said(state, message.to.name(), message.state_at, here)))
}

/// Where a message to agent `to` stands, in a comment's words. `here`: it is still an agent of
/// the project.
fn receipt_said(state: ReceiptState, to: &str, at: Option<i64>, here: bool) -> String {
    match (state, at) {
        (ReceiptState::Delivered, Some(at)) => olo_kit::tr!("Delivered to {} · {}", to, when_said(at)),
        (ReceiptState::Delivered, None) => olo_kit::tr!("Delivered to {}", to),
        (ReceiptState::Waiting, _) => olo_kit::tr!("{} is in the middle of a step. It reads this when the step ends.", to),
        (ReceiptState::Kept, _) => olo_kit::tr!("Kept for {} until it runs again", to),
        (ReceiptState::NotDelivered, _) if !here => olo_kit::tr!("Not delivered: {} has left the project", to),
        (ReceiptState::NotDelivered, _) => olo_kit::tr!("Not delivered to {}", to),
    }
}

/// A heading with a latch before it that opens and closes what is under it.
pub(super) fn latch_heading(label: String, open: bool) -> olo_kit::widgets::Control {
    let w = f32::from(style::text_width(SharedString::from(label.clone()), style::PLAIN_SIZE, style::ui_font(FontWeight::BOLD))).ceil() + super::LATCH_WORDS;
    let shown = label.clone();
    olo_kit::widgets::control("messages latch", w, HEAD, move |g, b, state| {
        let p = theme::palette();
        let ink = if state.hovered || state.pressed { style::c(p.panel_text) } else { style::secondary_text(&p) };
        style::latch(g, Bounds::new(b.origin, size(px(super::LATCH), b.size.height)), open, ink);
        let r = style::label(g, b.left() + px(super::LATCH_WORDS), b.center().y, style::Align::Left, shown.clone(), style::PLAIN_SIZE, style::ui_font(FontWeight::BOLD), style::c(p.panel_text));
        if state.focused {
            style::hline(g, r.left(), r.right(), r.bottom() - px(1.0), style::c(p.keyboard_navigation));
        }
    })
    .look((&label, open))
    .focusable()
    .agent("Button", label, Some(open))
}

/// Who wrote a message and when, in a row: its mark `mark_at` points in, on `ground`.
pub(super) struct Head {
    agent: bool,
    name: String,
    role: String,
    when: String,
    dot: bool,
    mark_at: f32,
    ground: olo_theme::Rgba,
}

impl Head {
    pub(super) fn of(message: &ThreadMessage, dot: bool, mark_at: f32, ground: olo_theme::Rgba) -> Head {
        Head { agent: !message.from.is_person(), name: message.from.name().to_owned(), role: role_of(message).to_owned(), when: when_said(message.at), dot, mark_at, ground }
    }

    fn name_width(&self) -> f32 {
        f32::from(style::text_width(SharedString::from(self.name.clone()), style::PLAIN_SIZE, style::ui_font(FontWeight::BOLD)))
    }

    fn small(text: &str) -> f32 {
        f32::from(style::text_width(SharedString::from(text.to_owned()), style::SMALL_SIZE, style::ui_font(FontWeight::NORMAL)))
    }

    pub(super) fn width(&self) -> f32 {
        (self.mark_at + WORDS_AT + self.name_width() + m::MARK_GAP + Head::small(&self.role) + m::MARK_GAP + Head::small(&self.when) + 2.0).ceil()
    }

    pub(super) fn draw(self, width: f32) -> Element {
        let key = style::key(("message-head", &self.name, &self.role, &self.when, self.agent, self.dot, self.mark_at.to_bits(), self.ground, width.to_bits()));
        canvas(move |g, b| {
            let p = theme::palette();
            let y = b.center().y;
            if self.dot {
                style::dot(g, point(b.left() + px(DOT_AT), y), DOT, style::c(crate::badges::slate()));
            }
            author_mark(g, point(b.left() + px(self.mark_at), y), self.agent, &self.name, &self.name, self.ground);
            let baseline = style::baseline_at(g, y, style::PLAIN_SIZE);
            let quiet = style::secondary_on(&p, self.ground);
            let small = style::ui_font(FontWeight::NORMAL);
            let (role_w, when_w) = (Head::small(&self.role), Head::small(&self.when));
            let from = b.left() + px(self.mark_at + WORDS_AT);
            // (The name gives way first, then the role, whole or not at all.)
            let full = f32::from(b.right() - from) - when_w - m::MARK_GAP;
            let with_role = full - role_w - m::MARK_GAP;
            let roled = with_role >= self.name_width().min(48.0);
            let name = style::label_on_baseline_fit(
                g,
                from,
                baseline,
                style::Align::Left,
                self.name.clone(),
                style::PLAIN_SIZE,
                style::ui_font(FontWeight::BOLD),
                style::c(p.document_text),
                px(if roled { with_role } else { full.max(12.0) }),
            );
            let mut at = name.right() + px(m::MARK_GAP);
            if roled {
                at = style::label_on_baseline(g, at, baseline, style::Align::Left, self.role.clone(), style::SMALL_SIZE, small.clone(), quiet).right() + px(m::MARK_GAP);
            }
            style::label_on_baseline(g, at, baseline, style::Align::Left, self.when.clone(), style::SMALL_SIZE, small, quiet);
        })
        .paint_key(key)
        .w(px(width))
        .h(px(HEAD_ROW))
        .flex_shrink_0()
        .into_element()
    }
}

/// Where a message stands, under its words: its mark in the column of the message's own.
pub(super) fn receipt_row(state: ReceiptState, said: String, mark_at: f32, words_w: f32, ground: olo_theme::Rgba) -> Element {
    let mark = canvas(move |g, b| {
        let p = theme::palette();
        let failed = style::c(olo_theme::readable(p.failure, ground, 4.5));
        receipt_mark(g, point(b.left() + px(mark_at + MARK / 2.0), b.top() + px(RECEIPT_ROW / 2.0)), state, style::secondary_on(&p, ground), failed);
    })
    .paint_key(style::key(("message-receipt", state as u8, mark_at.to_bits(), ground)))
    .w(px(mark_at + WORDS_AT))
    .h(px(RECEIPT_ROW))
    .flex_shrink_0();
    let p = theme::palette();
    // (Agents read them with the message.)
    let words = StringView::new(said).small(true).color(style::secondary_on(&p, ground)).wrap(true).unlabelled();
    div().flex().flex_row().pt(px(RECEIPT_GAP)).child(mark).child(div().w(px(words_w)).child(words)).into_element()
}

impl View for Drawer {
    type Message = DrawerMsg;

    fn message(&mut self, message: DrawerMsg, cx: &mut Cx<Self>) {
        match message {
            DrawerMsg::Menu(id, at) => self.open_menu(id, at, cx),
            DrawerMsg::MenuClosed => {
                self.menu = None;
                cx.invalidate();
            }
            DrawerMsg::Tell(event) => cx.emit(event),
            DrawerMsg::Newest => self.go(Place::New, cx),
        }
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        let p = theme::palette();
        let scale = cx.scale_factor();
        let keyboard = self.focus.is_focused(cx);
        let inner = self.shown.width - 4.0 * style::line_pixels(scale) / scale - olo_kit::widgets::SCROLL_BAR;
        let words_w = (inner - MARK_AT - WORDS_AT - m::SPACING).clamp(40.0, WIDEST);
        let mut well = div()
            .id("messages well")
            .relative()
            .flex_1()
            .min_h_0()
            .w_full()
            .track_focus(&self.focus)
            .tab_stop()
            .agent("List", olo_kit::words::tr("Messages"))
            .on_focus_changed(cx.listener(|_: &mut Drawer, _: &bool, cx| cx.invalidate()))
            .on_key_down(cx.listener(|this: &mut Drawer, e: &KeyDownEvent, cx| this.key_down(e, cx)))
            .on_bounds_changed(cx.listener(|this: &mut Drawer, _: &Bounds<Pixels>, cx| this.laid_out(cx)));
        well = if self.messages().is_empty() {
            let nothing = self.nothing(cx);
            well.child(ScrollView::new(&self.scroll).vertical(false).focused(keyboard).background(p.document_background).child(nothing))
        } else {
            let items: Vec<Element> = (self.first..self.messages().len()).map(|i| self.message_view(i, words_w, keyboard, cx)).collect();
            // (Told as anything over it changes height; a place asked for has it told again.)
            let end =
                div().id(format!("messages end {}", self.places)).w_full().h(px(PADDING)).flex_shrink_0().on_bounds_changed(cx.listener(|this: &mut Drawer, _: &Bounds<Pixels>, cx| this.laid_out(cx)));
            well.child(
                ScrollView::new(&self.scroll)
                    .auto_hide(true)
                    .focused(keyboard)
                    .background(p.document_background)
                    .on_scroll({
                        let view = cx.listener(|this: &mut Drawer, _: &Point<Pixels>, cx| this.moved(cx));
                        move |at, wcx| view(at, wcx)
                    })
                    .children(items)
                    .child(end),
            )
        };
        let head = self.head(cx);
        div().flex().flex_col().gap(px(HEAD_GAP)).size_full().child(head).child(well).into_element()
    }
}
