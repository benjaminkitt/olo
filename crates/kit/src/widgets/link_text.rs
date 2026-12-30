//! Words that wrap as a label's do ([`StringView::wrap`](super::StringView::wrap)) with
//! links in them: a web address, or a place its owner goes to (Agent Pins' `#later`,
//! `pin:NAME`). Its owner finds the links ([`Words`]); this draws and works them.
//!
//! - A link is in the link ink read against what is under it (`style::link_ink`), in the
//!   face, size and weight of the words around it. A web link is underlined in its ink: it
//!   leaves the window. A place isn't, until the pointer is on it. Over either the pointer
//!   is a hand, and its tip (where it opens and the address, or where it goes) shows after
//!   the usual rest.
//! - A press and a release on the same link opens it, as a middle click does. A web
//!   address opens on a worker, checked again as it goes ([`links::Policy::WebOnly`]);
//!   where it can't be opened an alert says so, its Copy Link copying the address and
//!   leaving the alert open. A place is told to its owner ([`LinkTextEvent::Go`]).
//! - With links, the words are one stop of Tab: Tab and Shift+Tab go from link to link in
//!   reading order and on out past either end, the link with the keyboard showing the kit's
//!   focus underline and its tip at once, brought into view of its scroller with 8 points
//!   to spare ([`LinkText::reveal_in`]). Return or Space opens it, and nothing else hears
//!   the key (no default button, no field sent). A click doesn't give it the keyboard.
//! - Right click, the Menu key or Shift+F10 on a link: Open Link and Copy Link (Open Link
//!   alone for a place). Copy Link copies the address as it opens.
//! - An address written out (not words over one) that would take more than two lines is
//!   cut in its middle with "…", its scheme and host whole: the tip and Copy Link have it
//!   whole.
//! - Agents read the words as a label and each link as a `Link`, its words its name, where
//!   it goes its value; their click opens it.
//!
//! Its owner keeps one for each place it shows words that may hold links and sets its
//! words each time it draws ([`LinkText::set`]): what didn't change draws nothing again.

use std::ops::Range;

use olo_interface::{
    Child, ClipboardItem, Cx, Element, FocusHandle, FontWeight, Hsla, InteractiveElement as _, IntoElement as _, KeyDownEvent, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, ParentElement as _,
    Point, Pixels, ScrollHandle, SharedString, Styled as _, TextLink, TextRun, View, clipboard, div, px, styled_text,
};

use crate::{Menu, links, menu, style, theme, tip};

/// What a link is to the one who presses it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum LinkKind {
    /// A web address: opened in the browser.
    Web,
    /// A place its owner goes to: told to it.
    Place,
}

/// A link in [`Words`].
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct WordsLink {
    /// Its bytes in the words.
    pub range: Range<usize>,
    /// Where it goes: a web address as it opens, or a place as its owner names it (its
    /// value to agents, what Copy Link copies).
    pub target: SharedString,
    /// Its tip: the address as written, or where it goes in words.
    pub tip: SharedString,
    pub kind: LinkKind,
    /// An address written out, not words over one: cut in its middle past two lines.
    pub written: bool,
}

/// Words and the links in them, as their owner found them.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct Words {
    pub text: String,
    pub links: Vec<WordsLink>,
    /// Stretches in the secondary ink of the words around them, no part of a link (the host
    /// added after words that could pass for an address).
    pub quiet: Vec<Range<usize>>,
    /// Stretches in the fixed-width face: what is typed or run as it stands, told from the
    /// words about it. In order.
    pub code: Vec<Range<usize>>,
}

/// How the words look, as a [`StringView`](super::StringView) that wraps is told.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Look {
    pub dim: bool,
    pub bold: bool,
    pub mono: bool,
    /// Its size, where it isn't the plain one.
    pub size: Option<f32>,
    /// Its words' ink, where it isn't the panel's (a text's warning ink).
    pub ink: Option<Hsla>,
    /// What is under the words, where it isn't the panel (a callout's fill): the link ink
    /// is read against it.
    pub surface: Option<olo_theme::Rgba>,
    /// How wide it is drawn: an address written out is cut to two lines of it.
    pub width: f32,
    /// Not told to agents as a label: what holds it says its words. Its links are.
    pub unlabelled: bool,
}

/// Where each line of `words` begins, in their bytes, wrapped to `look`'s width in its size
/// and faces: for what shows the first of many lines and says how many follow. Words in one
/// face are measured by their characters' widths. Shaping them, as drawing does, takes many
/// times as long, for lines that aren't drawn.
pub fn words_rows(words: &Words, look: &Look) -> Vec<usize> {
    let weight = if look.bold { FontWeight::BOLD } else { FontWeight::NORMAL };
    let font = if look.mono { style::mono_font(weight) } else { style::ui_font(weight) };
    if words.code.is_empty() {
        let (mut rows, mut at) = (Vec::new(), 0);
        for line in words.text.split('\n') {
            rows.extend(super::views::paragraph_rows(line, look.size.unwrap_or(style::PLAIN_SIZE), &font, look.width).into_iter().map(|r| at + r.start));
            at += line.len() + 1;
        }
        return rows;
    }
    let run = TextRun { len: words.text.len(), font, color: Hsla::default(), background_color: None, underline: None, strikethrough: None, size: None };
    let runs = super::text_view::marked(vec![run], &words.code, |r| r.font = style::mono_font(weight));
    let (size, width) = (px(look.size.unwrap_or(style::PLAIN_SIZE)), px(look.width.max(1.0)));
    let (mut rows, mut at) = (Vec::new(), 0);
    for line in olo_interface::thread_text_system().shape_text(words.text.clone().into(), size, &runs, Some(width), None).unwrap_or_default() {
        rows.push(at);
        rows.extend(line.wrap_boundaries().iter().map(|b| at + line.runs()[b.run_ix].glyphs[b.glyph_ix].index));
        at += line.text.len() + 1;
    }
    rows
}

/// What a [`LinkText`] tells its owner.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LinkTextEvent {
    /// A link to a place was opened: its target, and whether from the keyboard, which then
    /// goes with the person to the place.
    Go { target: SharedString, keyboard: bool },
}

#[doc(hidden)]
pub enum LinkTextMsg {
    Opened,
    /// A web address couldn't be opened.
    Failed(SharedString),
}

/// Words with links in them ([`link_text`]).
pub struct LinkText {
    /// What tells its tips from the window's others.
    id: SharedString,
    words: Words,
    look: Look,
    /// The words as drawn, and what they were made from ([`Self::lay_out`]).
    shown: Option<(u64, Shown)>,
    /// What Find looks for, as its owner built it ([`crate::found`]).
    found: Option<crate::found::Found>,
    focus: FocusHandle,
    scroll: Option<ScrollHandle>,
    /// The link under the pointer (underlined), by its place in the words' links.
    hovered: Option<usize>,
    /// The link a press began on, and with which button: it opens if the press ends on it.
    pressed: Option<(usize, MouseButton)>,
    /// The link with the keyboard.
    focused: Option<usize>,
}

/// The words as drawn, addresses written out cut to two lines, and where the links and the
/// quiet stretches are in them.
#[derive(Clone)]
struct Shown {
    text: SharedString,
    links: Vec<Range<usize>>,
    quiet: Vec<Range<usize>>,
    code: Vec<Range<usize>>,
}

/// Words with links in them, owned by the view that makes them; `id` tells its tips from
/// the window's others.
pub fn link_text<V: View>(cx: &mut Cx<V>, id: impl Into<SharedString>) -> Child<LinkText> {
    let id = id.into();
    cx.new_view(move |_| LinkText { id, words: Words::default(), look: Look::default(), shown: None, found: None, focus: FocusHandle::new(), scroll: None, hovered: None, pressed: None, focused: None })
}

impl LinkText {
    /// The scroller it is in: a link that takes the keyboard is brought into its view.
    pub fn reveal_in(&mut self, scroll: &ScrollHandle) {
        self.scroll = Some(scroll.clone());
    }

    /// Its words and their look, told each time its owner draws: drawn again only where
    /// they changed.
    pub fn set(&mut self, words: Words, look: Look, cx: &mut Cx<Self>) {
        let found = crate::found::now();
        if self.words == words && self.look == look && self.found == found {
            return;
        }
        if self.words != words {
            // (Another link may be at a place now: nothing kept of the last.)
            let n = words.links.len();
            self.hovered = self.hovered.filter(|i| *i < n);
            self.focused = self.focused.filter(|i| *i < n);
            self.pressed = None;
        }
        (self.words, self.look, self.found) = (words, look, found);
        cx.invalidate();
    }

    fn font(&self) -> olo_interface::Font {
        let weight = if self.look.bold { FontWeight::BOLD } else { FontWeight::NORMAL };
        if self.look.mono { style::mono_font(weight) } else { style::ui_font(weight) }
    }

    fn size(&self) -> f32 {
        self.look.size.unwrap_or(style::PLAIN_SIZE)
    }

    /// The words as drawn: each address written out that would take more than two lines of
    /// its width cut in its middle. Worked out once for its words, look and width.
    fn lay_out(&mut self) -> Shown {
        let key = style::key((&self.words, self.look.width.to_bits(), self.look.bold, self.look.mono, self.look.size.map(f32::to_bits)));
        if let Some((k, shown)) = &self.shown
            && *k == key
        {
            return shown.clone();
        }
        let (size, font, width) = (self.size(), self.font(), self.look.width);
        let fits = |s: &str| {
            // (Most addresses are shorter than a line: measured across first. One that isn't
            // is wrapped to see, as it breaks at its parts: a long part goes down whole, and
            // what is shorter than two lines may take three.)
            if f32::from(style::text_width(s.to_owned(), size, font.clone())) <= width - 1.0 {
                return true;
            }
            let mut wrapper = olo_interface::text_system().line_wrapper(font.clone(), px(size));
            wrapper.wrap_line(&[olo_interface::LineFragment::text(s)], px(width)).count() < 2
        };
        let w = &self.words;
        let mut text = String::with_capacity(w.text.len());
        let (mut links, mut quiet) = (Vec::with_capacity(w.links.len()), Vec::with_capacity(w.quiet.len()));
        // (From which byte of the words on, how far each moved: what follows a cut address.)
        let mut at = 0;
        let mut marks: Vec<(usize, isize)> = Vec::new();
        for link in &w.links {
            text.push_str(&w.text[at..link.range.start]);
            let words = &w.text[link.range.clone()];
            let start = text.len();
            if link.written && width > 0.0 && !fits(words) {
                text.push_str(&links::cut_address(words, 24, fits));
            } else {
                text.push_str(words);
            }
            links.push(start..text.len());
            at = link.range.end;
            marks.push((at, text.len() as isize - at as isize));
        }
        text.push_str(&w.text[at..]);
        let place = |b: usize| b as isize + marks.iter().rev().find(|(from, _)| *from <= b).map_or(0, |(_, s)| *s);
        let moved = |r: &Range<usize>| place(r.start) as usize..place(r.end) as usize;
        quiet.extend(w.quiet.iter().map(moved));
        let code = w.code.iter().map(moved).collect();
        let shown = Shown { text: text.into(), links, quiet, code };
        self.shown = Some((key, shown.clone()));
        shown
    }

    /// The link at `position` (in the window), if it's over one.
    fn link_at(&mut self, position: Point<Pixels>, cx: &Cx<Self>) -> Option<usize> {
        let at = cx.text_hit_at(position)?;
        self.lay_out().links.iter().position(|r| r.contains(&at))
    }

    /// Where link `i` is drawn, in the window: its first line, and all of it.
    fn link_bounds(&mut self, i: usize, cx: &Cx<Self>) -> Option<(olo_interface::Bounds<Pixels>, olo_interface::Bounds<Pixels>)> {
        let range = self.lay_out().links.get(i)?.clone();
        let rects = cx.text_range_bounds(range);
        let first = *rects.first()?;
        Some((first, rects.iter().skip(1).fold(first, |a, b| a.union(b))))
    }

    fn tip_key(&self, i: usize) -> SharedString {
        format!("{} link {i}", self.id).into()
    }

    /// Opens link `i`.
    fn open(&mut self, i: usize, keyboard: bool, cx: &mut Cx<Self>) {
        if let Some(link) = self.words.links.get(i) {
            Self::go(link.target.clone(), link.kind, keyboard, cx);
        }
    }

    /// Opens a link: a web address on a worker, a place told to its owner.
    fn go(target: SharedString, kind: LinkKind, keyboard: bool, cx: &mut Cx<Self>) {
        match kind {
            LinkKind::Place => cx.emit(LinkTextEvent::Go { target, keyboard }),
            LinkKind::Web => cx.work(
                {
                    let target = target.clone();
                    move || links::try_open(&target, links::Policy::WebOnly)
                },
                move |opened| match opened {
                    Ok(()) => LinkTextMsg::Opened,
                    Err(e) => {
                        tracing::warn!("open a pin's link: {e}");
                        LinkTextMsg::Failed(target)
                    }
                },
            ),
        }
    }

    /// Link `i`'s menu, at `position` (in the window). What is chosen in it is of that link,
    /// whatever the words are by then.
    fn menu(&mut self, i: usize, position: Point<Pixels>, keyboard: bool, cx: &mut Cx<Self>) {
        let Some(link) = self.words.links.get(i) else { return };
        let (target, kind) = (link.target.clone(), link.kind);
        let mut m = Menu::new("").item("Open Link", "open-link");
        if kind == LinkKind::Web {
            m = m.item("Copy Link", "copy-link");
        }
        let chosen = cx.listener(move |_: &mut Self, cmd: &str, cx| match cmd {
            "open-link" => Self::go(target.clone(), kind, keyboard, cx),
            "copy-link" => clipboard::write(ClipboardItem::new_string(target.to_string())),
            _ => {}
        });
        menu::context_menu(cx, m, position, chosen);
    }

    /// Gives link `i` the keyboard: its focus underline and its tip, in view.
    fn focus_link(&mut self, i: usize, cx: &mut Cx<Self>) {
        self.focused = Some(i);
        if let Some((first, all)) = self.link_bounds(i, cx) {
            if let Some(scroll) = &self.scroll {
                let (view, offset) = (scroll.bounds(), scroll.offset());
                let top = all.top() - view.origin.y - offset.y;
                scroll.reveal(cx, top - px(SPARE), top + all.size.height + px(SPARE));
            }
            if let Some(link) = self.words.links.get(i) {
                tip::show_now(cx, self.tip_key(i), link.tip.clone(), first);
            }
        }
        cx.notify();
    }

    fn mouse_down(&mut self, e: &MouseDownEvent, cx: &mut Cx<Self>) {
        let on = self.link_at(e.position, cx);
        if let Some(i) = on {
            match e.button {
                MouseButton::Right => self.menu(i, e.position, false, cx),
                button if e.click_count == 1 => self.pressed = Some((i, button)),
                _ => {}
            }
            // (Its press is the link's: the pin under it hears none of it.)
            cx.stop_propagation();
        }
    }

    fn mouse_up(&mut self, e: &MouseUpEvent, cx: &mut Cx<Self>) {
        if let Some((i, button)) = self.pressed.take()
            && button == e.button
            && self.link_at(e.position, cx) == Some(i)
        {
            tip::hide(cx);
            self.open(i, false, cx);
        }
    }

    fn mouse_move(&mut self, e: &MouseMoveEvent, cx: &mut Cx<Self>) {
        let on = self.link_at(e.position, cx);
        if on == self.hovered {
            return;
        }
        if let Some(was) = self.hovered.take() {
            tip::hover(cx, self.tip_key(was), "", olo_interface::Bounds::default(), false);
        }
        self.hovered = on;
        if let Some(i) = on
            && let Some((first, _)) = self.link_bounds(i, cx)
            && let Some(link) = self.words.links.get(i)
        {
            tip::hover(cx, self.tip_key(i), link.tip.clone(), first, true);
        }
        cx.notify();
    }

    fn key_down(&mut self, e: &KeyDownEvent, cx: &mut Cx<Self>) {
        let k = &e.keystroke;
        let Some(i) = self.focused else { return };
        let plain = !k.modifiers.control && !k.modifiers.alt && !k.modifiers.platform && !k.modifiers.function;
        match k.key.as_str() {
            "tab" if plain => {
                let next = if k.modifiers.shift { i.checked_sub(1) } else { Some(i + 1).filter(|n| *n < self.words.links.len()) };
                match next {
                    Some(n) => {
                        self.focus_link(n, cx);
                        cx.stop_propagation();
                    }
                    // (Past either end: Tab goes on to what is after it, or before.)
                    None => self.leave(cx),
                }
            }
            "enter" | "space" if plain && !k.modifiers.shift => {
                self.open(i, true, cx);
                cx.stop_propagation();
            }
            "menu" => self.key_menu(i, cx),
            "f10" if plain && k.modifiers.shift => self.key_menu(i, cx),
            _ => {}
        }
    }

    /// The link's menu from the keyboard: under its first line.
    fn key_menu(&mut self, i: usize, cx: &mut Cx<Self>) {
        if let Some((first, _)) = self.link_bounds(i, cx) {
            self.menu(i, olo_interface::point(first.left(), first.bottom()), true, cx);
        }
        cx.stop_propagation();
    }

    /// The keyboard left it, or its last link.
    fn leave(&mut self, cx: &mut Cx<Self>) {
        if let Some(i) = self.focused.take() {
            if tip::shown(cx).as_ref() == Some(&self.tip_key(i)) {
                tip::hide(cx);
            }
            cx.notify();
        }
    }
}

/// The room kept above and below a link brought into view.
const SPARE: f32 = 8.0;

impl View for LinkText {
    type Message = LinkTextMsg;

    fn message(&mut self, message: LinkTextMsg, cx: &mut Cx<Self>) {
        let LinkTextMsg::Failed(address) = message else { return };
        // (The address in the alert's width, three lines at most: past them cut in its
        // middle, its scheme and host whole and its last 24 characters kept.)
        let buttons = ["Copy Link", "OK"];
        let width = super::message_width(&buttons);
        let shown = links::cut_address(&address, 24, |s| super::paragraph_lines(s, width) <= 3);
        let said = format!("{}\n\n{shown}", crate::words::tr("The link couldn’t be opened."));
        super::open_alert_keeping(cx, &crate::app_menu::app_name(), "warning", &said, &buttons, 0, move |choice, _| {
            if *choice == Some(0) {
                clipboard::write(ClipboardItem::new_string(address.to_string()));
            }
        });
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        let p = theme::palette();
        let Shown { text, links: ranges, quiet, code } = self.lay_out();
        let surface = self.look.surface.unwrap_or(p.panel_background);
        let ink = self.look.ink.unwrap_or_else(|| if self.look.dim { style::secondary_on(&p, surface) } else { style::c(p.panel_text) });
        let link_ink = style::link_ink(&p, surface);
        let weight = if self.look.bold { FontWeight::BOLD } else { FontWeight::NORMAL };
        let runs = vec![TextRun { len: text.len(), font: self.font(), color: ink, background_color: None, underline: None, strikethrough: None, size: None }];
        let runs = super::text_view::marked(runs, &ranges, |r| r.color = link_ink);
        let runs = super::text_view::marked(runs, &quiet, |r| r.color = style::secondary_on(&p, surface));
        let runs = super::text_view::marked(runs, &code, |r| r.font = style::mono_font(weight));
        let runs = match &self.found {
            Some(found) => {
                let runs = found.behind(&text, runs);
                let reached: Vec<Range<usize>> = ranges.iter().zip(&self.words.links).filter(|(_, link)| found.only_in(&link.target, &text)).map(|(range, _)| range.clone()).collect();
                found.behind_at(&reached, runs)
            }
            None => runs,
        };
        let keyboard = self.focus.is_focused(cx);
        let focus_ink = style::c(p.keyboard_navigation);
        let text_links: Vec<TextLink> = ranges
            .iter()
            .zip(&self.words.links)
            .enumerate()
            .map(|(i, (range, link))| TextLink {
                range: range.clone(),
                target: link.target.clone(),
                underline: (link.kind == LinkKind::Web || self.hovered == Some(i)).then_some(link_ink),
                focus: (keyboard && self.focused == Some(i)).then_some(focus_ink),
            })
            .collect();
        let mut d = div().w_full().line_height(olo_interface::relative(style::LINE_HEIGHT)).font_weight(weight).text_color(ink);
        if self.size() != style::PLAIN_SIZE {
            d = d.text_size(px(self.size()));
        }
        if self.look.mono {
            d = d.font_family(style::MONO_FONT);
        }
        let shown = styled_text(text, runs).links(text_links);
        let d = d.child(if self.look.unlabelled { shown.unlabelled() } else { shown });
        if self.words.links.is_empty() {
            return d.into_element();
        }
        d.with_focus_handle(&self.focus)
            .tab_stop()
            .on_focus_changed(cx.listener(|v: &mut Self, on: &bool, cx| {
                if !*on {
                    v.leave(cx);
                } else if v.focused.is_none() && !v.words.links.is_empty() {
                    // (Come to with Shift+Tab: at its last link.)
                    let last = v.words.links.len() - 1;
                    v.focus_link(if cx.modifiers().shift { last } else { 0 }, cx);
                }
            }))
            .on_key_down(cx.listener(Self::key_down))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::mouse_down))
            .on_mouse_down(MouseButton::Middle, cx.listener(Self::mouse_down))
            .on_mouse_down(MouseButton::Right, cx.listener(Self::mouse_down))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::mouse_up))
            .on_mouse_up(MouseButton::Middle, cx.listener(Self::mouse_up))
            .on_mouse_move(cx.listener(Self::mouse_move))
            .on_hover(cx.listener(|v: &mut Self, inside: &bool, cx| {
                if !*inside && let Some(was) = v.hovered.take() {
                    tip::hover(cx, v.tip_key(was), "", olo_interface::Bounds::default(), false);
                    cx.notify();
                }
            }))
            .into_element()
    }
}
