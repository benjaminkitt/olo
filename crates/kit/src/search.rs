//! Searching, the same in every app: the query language, filters and
//! suggestions (`olo_kit_base::search`),
//! a search field that colours the filters typed and suggests them as
//! they are ([`SearchField`]), and a bar of filter menus ([`FilterBar`])
//! editing the same text, so what is typed and what is chosen always
//! agree (and an agent can just type a query).

use std::{ops::Range, rc::Rc};

use olo_interface::{
    BorderStyle, Bounds, Child, Corner, Cx, Element, Font, FontWeight, Hsla, InteractiveElement as _, IntoElement, KeyDownEvent, MouseButton, MouseDownEvent, MouseMoveEvent, Painter,
    ParentElement as _, PathBuilder, Pixels, Point, SharedString, Styled as _, TextRun, View, ViewRef, WindowCx, canvas, div, point, px, size,
};
use olo_kit_base::metrics as m;
pub use olo_kit_base::search::*;
use olo_theme::Palette;

use crate::{
    Menu, agent, menu, style,
    style::c,
    theme,
    widgets::{TextField, TextFieldEvent, control, text_field},
};

/// The tint behind what a search found.
pub fn mark_color(p: &Palette) -> Hsla {
    c(olo_theme::mix(p.hues.yellow, p.document_background, 0.55))
}

/// Runs for `text` in `font`: `spans` (byte ranges, in order) in their
/// colours, the rest in `color`, and `marks` (what a search found, as
/// [`found`] gives) with `mark` behind.
pub fn runs(text: &str, font: &Font, color: Hsla, spans: &[(Range<usize>, Hsla)], marks: &[Range<usize>], mark: Hsla) -> Vec<TextRun> {
    let mut cuts: Vec<usize> = vec![0, text.len()];
    for (r, _) in spans {
        cuts.extend([r.start.min(text.len()), r.end.min(text.len())]);
    }
    for r in marks {
        cuts.extend([r.start.min(text.len()), r.end.min(text.len())]);
    }
    cuts.sort_unstable();
    cuts.dedup();
    let mut out: Vec<TextRun> = Vec::with_capacity(cuts.len());
    let mut span = 0;
    for w in cuts.windows(2) {
        let (a, b) = (w[0], w[1]);
        while span < spans.len() && spans[span].0.end <= a {
            span += 1;
        }
        let ink = spans.get(span).filter(|(r, _)| r.start <= a).map_or(color, |(_, c)| *c);
        let behind = marks.iter().any(|r| r.start <= a && a < r.end).then_some(mark);
        match out.last_mut() {
            Some(last) if last.color == ink && last.background_color == behind => last.len += b - a,
            _ => out.push(TextRun { len: b - a, font: font.clone(), color: ink, background_color: behind, underline: None, strikethrough: None, size: None }),
        }
    }
    if out.is_empty() {
        out.push(TextRun { len: 0, font: font.clone(), color, background_color: None, underline: None, strikethrough: None, size: None });
    }
    out
}

/// `text` in `font` and `color`, what `query`'s words find marked: for a
/// list's cell or a label.
pub fn highlight(text: &str, query: &Query, font: &Font, color: Hsla, mark: Hsla) -> Vec<TextRun> {
    runs(text, font, color, &[], &found(text, query), mark)
}

// ---- The search field -----------------------------------------------------

/// What a [`SearchField`] says.
#[derive(Clone, Debug)]
pub enum SearchEvent {
    /// Its text changed (typed, a suggestion taken, cleared).
    Changed,
    /// Return, with no suggestion chosen.
    Entered,
}

/// A search field: a magnifier, the query (filters coloured, ones left
/// out in red), a clear button, and while typing a list under it of the
/// filters and values that fit ([`suggest`]): ↑ and ↓ choose, Tab or
/// Return takes one (Tab the first visible), Escape closes the list, then clears,
/// then lets go. Made with [`search_field`]; its list is drawn over what's
/// below it (`InteractiveElement::raised`), or above near the foot of the window.
pub struct SearchField {
    field: Child<TextField>,
    facets: Rc<Vec<Facet>>,
    /// The suggestion chosen with the arrows.
    chosen: Option<usize>,
    /// The suggestion under the pointer.
    hover: Option<usize>,
    /// Escape closed the list for this text.
    closed_for: Option<String>,
    /// What's offered now, as last shown.
    list: Vec<Suggestion>,
    /// Where the field sits in the window, including when no list is open.
    well: Bounds<Pixels>,
    /// The whole rows exposed to the pointer, keyboard and agent tree.
    shown: Range<usize>,
    wheel: f32,
    /// The pointer is over the clear button.
    over_clear: bool,
    focused: bool,
    /// It can be searched with (`set_enabled`).
    enabled: bool,
}

/// What a search field is told (by what's in it).
pub enum SearchMsg {
    Hover(Option<usize>),
    OverClear(bool),
    Focus(bool),
}

/// A search field, hinting `hint` while it's empty ("Search").
pub fn search_field<V: View>(cx: &mut Cx<V>, hint: impl Into<SharedString>) -> Child<SearchField> {
    let hint: SharedString = hint.into();
    cx.new_view(|cx| {
        let field = text_field(cx, |f| f.name(hint.clone()).hint(hint));
        cx.subscribe(&field, |s: &mut SearchField, e: &TextFieldEvent, cx| match e {
            TextFieldEvent::Changed => {
                s.chosen = None;
                cx.emit(SearchEvent::Changed);
                cx.invalidate();
            }
            TextFieldEvent::Entered => cx.emit(SearchEvent::Entered),
            TextFieldEvent::Typed(_) => {}
        });
        SearchField {
            field,
            facets: Rc::default(),
            chosen: None,
            hover: None,
            closed_for: None,
            list: Vec::new(),
            well: Bounds::default(),
            shown: 0..0,
            wheel: 0.,
            over_clear: false,
            focused: false,
            enabled: true,
        }
    })
}

impl SearchField {
    pub fn text<'a>(&self, cx: &'a WindowCx) -> &'a str {
        self.field.read(cx).text()
    }

    /// Its text chosen (a filter from a bar, [`FilterBar::drives`]): set,
    /// and said as typing it would be (`SearchEvent::Changed`), so one
    /// subscription follows both.
    pub fn choose(&mut self, text: impl Into<String>, cx: &mut Cx<Self>) {
        let text = text.into();
        if text != self.text(cx) {
            self.set_text(text, cx);
            cx.emit(SearchEvent::Changed);
        }
    }

    /// Its text set (a filter chosen from a bar): no event.
    pub fn set_text(&mut self, text: impl Into<String>, cx: &mut Cx<Self>) {
        let text = text.into();
        if text != self.text(cx) {
            self.field.update(cx, |f, cx| f.set_text(text, cx));
            self.chosen = None;
            cx.invalidate();
        }
    }

    /// The filters it colours and suggests. (Only what they are matters
    /// to it, not how many have each, which changes with every new list:
    /// for counts alone it isn't drawn again.)
    pub fn set_facets(&mut self, facets: Rc<Vec<Facet>>, cx: &mut Cx<Self>) {
        let alike = |a: &Facet, b: &Facet| {
            a.key == b.key
                && a.also == b.also
                && a.label == b.label
                && a.any == b.any
                && a.multiple == b.multiple
                && a.bar == b.bar
                && a.values.len() == b.values.len()
                && a.values.iter().zip(&b.values).all(|(x, y)| x.value == y.value && x.label == y.label)
        };
        if facets.len() == self.facets.len() && facets.iter().zip(self.facets.iter()).all(|(a, b)| alike(a, b)) {
            self.facets = facets;
            return;
        }
        let keys: Vec<String> = keys(&facets).iter().map(|k| k.to_string()).collect();
        self.field.update(cx, |f, cx| {
            f.set_colors(
                Some(Rc::new(move |text: &str, p: &Palette| {
                    let keys: Vec<&str> = keys.iter().map(String::as_str).collect();
                    coloured(text, &keys, p)
                })),
                cx,
            )
        });
        self.facets = facets;
        cx.invalidate();
    }

    /// Whether it can be searched with now: not, with nothing to search
    /// (no calendars, nothing read yet), it says "not now" in its place,
    /// as a text field does (its well the panel's, its words and
    /// magnifier greyed, no clear button, passed by Tab and agents read it
    /// as not enabled) rather than going ("Search and the view popup stay
    /// live with nothing to search or show": Opus 5.5's look at Calendar's
    /// empty state, 2026-11-28). Its text is kept.
    pub fn set_enabled(&mut self, on: bool, cx: &mut Cx<Self>) {
        if self.enabled != on {
            self.enabled = on;
            // (Nothing of it to be taken now: its suggestions, the one
            // chosen, the clear button lit; the field leaves the keyboard,
            // `TextField::set_enabled`.)
            if !on {
                (self.chosen, self.hover, self.over_clear) = (None, None, false);
            }
            self.field.update(cx, |f, cx| f.set_enabled(on, cx));
            cx.invalidate();
        }
    }

    pub fn enabled(&self) -> bool {
        self.enabled
    }

    /// The keyboard to it, its text selected (Find, ⌘F); nothing while it
    /// can't be searched with.
    pub fn focus(&self, cx: &mut WindowCx) {
        if !self.enabled {
            return;
        }
        self.field.update(cx, |f, cx| f.select_all_text(cx));
        self.field.focus(cx);
    }

    pub fn is_focused(&self, cx: &WindowCx) -> bool {
        self.field.is_focused(cx)
    }

    /// Its inner text field, for an app's Edit menu (`Copy`, `Paste`,
    /// `Select All`) while the search field holds the keyboard.
    pub fn field(&self) -> &Child<TextField> {
        &self.field
    }

    /// Whether it's offering suggestions now (its list showing, which
    /// ↑ ↓ move in): else an app may take them (Passwords' list).
    pub fn suggesting(&self, cx: &WindowCx) -> bool {
        !self.suggestions(cx).is_empty()
    }

    /// What to offer now.
    fn suggestions(&self, cx: &WindowCx) -> Vec<Suggestion> {
        let f = self.field.read(cx);
        let s = f.selection();
        if !self.enabled || !self.field.is_focused(cx) || s.start != s.end || self.closed_for.as_deref() == Some(f.text()) {
            return Vec::new();
        }
        let choices = suggest(f.text(), s.end, &self.facets);
        if !choices.is_empty() && self.list_room(cx, choices.len()).0 < m::LABEL_ROW + 2.0 * m::TIGHT {
            return Vec::new();
        }
        choices
    }

    /// Takes suggestion `s`: its text in, the caret after it.
    fn take(&mut self, s: &Suggestion, cx: &mut Cx<Self>) {
        let mut text = self.text(cx).to_owned();
        if s.replace.end > text.len() {
            return;
        }
        text.replace_range(s.replace.clone(), &s.insert);
        let at = (s.replace.start + s.insert.len()).min(text.len());
        self.field.update(cx, |f, cx| {
            f.set_text(text, cx);
            f.set_selection(at..at, cx);
        });
        self.field.focus(cx);
        self.chosen = None;
        cx.emit(SearchEvent::Changed);
        cx.invalidate();
    }

    fn clear(&mut self, cx: &mut Cx<Self>) {
        self.field.update(cx, |f, cx| f.set_text("", cx));
        self.chosen = None;
        cx.emit(SearchEvent::Changed);
        cx.invalidate();
    }

    /// Keys for the list (before the field sees them); whether taken.
    fn key(&mut self, e: &KeyDownEvent, cx: &mut Cx<Self>) -> bool {
        // (Not to be searched with: Escape doesn't clear it, Tab and
        // Return take nothing.)
        if !self.enabled || e.keystroke.modifiers.modified() {
            return false;
        }
        let list = self.suggestions(cx);
        let key = e.keystroke.key.as_str();
        if list.is_empty() {
            if key != "escape" {
                return false;
            }
            if self.text(cx).is_empty() {
                cx.blur();
            } else {
                self.clear(cx);
            }
            return true;
        }
        let first = self.shown.start.min(list.len() - 1);
        match key {
            "down" => self.chosen = Some(self.chosen.map_or(first, |k| (k + 1).min(list.len() - 1))),
            "up" => self.chosen = self.chosen.unwrap_or(first).checked_sub(1),
            // Tab takes the first suggestion (the one chosen) while they
            // show, rather than the keyboard to the next control; Return
            // the one chosen with the arrows (else it's the field's).
            "tab" | "enter" if key == "tab" || self.chosen.is_some() => {
                let s = list[self.chosen.unwrap_or(first).min(list.len() - 1)].clone();
                self.take(&s, cx);
                return true;
            }
            "escape" => self.closed_for = Some(self.text(cx).to_owned()),
            _ => return false,
        }
        self.hover = None;
        self.wheel = 0.;
        cx.invalidate();
        true
    }

    fn list_room(&self, cx: &WindowCx, count: usize) -> (f32, bool, f32) {
        // Reserve the same whole device pixels for the gap on either side.
        let scale = cx.scale_factor();
        let gap = (2. * scale).round();
        let room = |distance: Pixels| ((f32::from(distance) * scale).round() - gap) / scale;
        let below = room(cx.viewport_size().height - self.well.bottom());
        let above = room(self.well.top());
        let up = below < count as f32 * m::LABEL_ROW + 2. * m::TIGHT && above > below;
        (if up { above } else { below }, up, gap / scale)
    }

    fn padding(room: f32, scrolling: bool) -> f32 {
        if scrolling { m::SPACING.min((room - m::LABEL_ROW) / 2.) } else { m::TIGHT }
    }

    fn row(&self, frame: Bounds<Pixels>, k: usize) -> Bounds<Pixels> {
        let height = f32::from(frame.size.height);
        let pad = Self::padding(height, self.shown.len() < self.list.len());
        let pitch = (height - 2. * pad) / self.shown.len() as f32;
        let y = pad + (k - self.shown.start) as f32 * pitch;
        Bounds { origin: point(frame.left() + px(1.), frame.top() + px(y)), size: size(frame.size.width - px(2.), px(pitch)) }
    }

    fn row_at(&self, frame: Bounds<Pixels>, at: Point<Pixels>) -> Option<usize> {
        self.shown.clone().find(|&k| {
            let row = self.row(frame, k);
            row.contains(&at) && at.y < row.bottom()
        })
    }

    fn arrows(&self, frame: Bounds<Pixels>) -> impl Iterator<Item = (isize, Bounds<Pixels>)> {
        let h = px(Self::padding(f32::from(frame.size.height), self.shown.len() < self.list.len()));
        let width = frame.size.width;
        [(-1, frame.top(), self.shown.start != 0), (1, frame.bottom() - h, self.shown.end < self.list.len())]
            .into_iter()
            .filter_map(move |(d, y, more)| more.then_some((d, Bounds { origin: point(frame.left(), y), size: size(width, h) })))
    }

    fn move_list(&mut self, rows: isize, cx: &mut Cx<Self>) {
        let count = self.shown.len();
        let first = self.shown.start.saturating_add_signed(rows).min(self.list.len() - count);
        if first != self.shown.start {
            self.shown = first..first + count;
            self.chosen = None;
            self.hover = None;
            cx.invalidate();
        }
    }

    fn paint_well(&self, g: &mut Painter, b: Bounds<Pixels>, has_text: bool) {
        let p = theme::palette();
        let has_text = has_text && self.enabled;
        // (Not to be searched with now: the panel's ground, as a text
        // field that can't be typed in.)
        // (The field is seen by its well, as a text field is: the review
        // measures the gaps beside it from there. By its text alone, which
        // starts past the glass and stops short of the clear button, a
        // field set evenly between two buttons read as 33 and 30 points
        // from them: Agent Armada's filter beside New.)
        crate::review::frame(g, b);
        style::fill_rect(g, style::inset(g, b, 2.0), c(if self.enabled { p.document_background } else { p.panel_background }));
        style::sunken(g, b, &p, self.focused);
        let dim = style::disabled_text(&p);
        let cy = style::snap_coord(g, px(f32::from(b.center().y).round()));
        let glass = point(style::snap_coord(g, b.left() + px(m::TEXT_INSET + 5.0)), cy - px(1.0));
        let ring = Bounds { origin: point(glass.x - px(4.75), glass.y - px(4.75)), size: size(px(9.5), px(9.5)) };
        g.paint_quad(olo_interface::quad(ring, px(4.75), olo_interface::transparent_black(), px(1.5), dim, BorderStyle::Solid));
        g.paint_segment(glass + point(px(3.0), px(3.0)), glass + point(px(6.5), px(6.5)), px(1.75), true, dim);
        if has_text {
            let k = clear_bounds(g.scale_factor(), b);
            // (The pointer over it lights it: only its edge matters.)
            g.note_pointer_edge(k);
            // (By night the field's colour darkened was a near-black disc
            // on a near-black field, a hole: there, the secondary text's
            // grey, lighter under the pointer, the × cut out of it in the
            // field's colour as by day: Opus's and Neon's looks,
            // 2026-11-28.)
            let fill = if p.is_dark() {
                let grey = olo_theme::mix(p.panel_text, p.panel_background, 0.37);
                c(if self.over_clear { olo_theme::mix(grey, p.document_text, 0.35) } else { grey })
            } else if self.over_clear {
                style::shade(&p, p.document_background, 1.45)
            } else {
                style::shade(&p, p.document_background, 1.3)
            };
            g.paint_quad(olo_interface::fill(k, fill).corner_radii(px(6.0)));
            let x = Bounds { origin: point(k.left() + px(3.5), k.top() + px(3.5)), size: size(px(5.0), px(5.0)) };
            let ink = c(p.document_background);
            g.paint_segment(x.origin, x.bottom_right(), px(1.25), false, ink);
            g.paint_segment(point(x.right(), x.top()), point(x.left(), x.bottom()), px(1.25), false, ink);
            agent::record(g, agent::Node::button(crate::words::tr("Clear Search"), k));
        }
    }

    fn paint_list(&self, g: &mut Painter, frame: Bounds<Pixels>) {
        let p = theme::palette();
        style::soft_shadow(g, frame, &p);
        g.paint_quad(olo_interface::quad(frame, px(3.0), c(p.menu_background), style::hairline(g), style::shade(&p, p.menu_background, 1.4), BorderStyle::Solid));
        for (dir, band) in self.arrows(frame) {
            let center = style::snap_centred(g, band.center(), 8., 8.).center();
            let dy = px(2.25 * dir as f32);
            let mut path = PathBuilder::fill();
            path.move_to(point(center.x - px(4.5), center.y - dy));
            path.line_to(point(center.x + px(4.5), center.y - dy));
            path.line_to(point(center.x, center.y + dy));
            path.close();
            if let Ok(path) = path.build() {
                g.paint_path(path, c(p.menu_item_text));
            }
            g.agent(agent::Node::button(crate::words::tr(if dir < 0 { "Scroll Up" } else { "Scroll Down" }), band));
        }
        let font = style::ui_font(FontWeight::NORMAL);
        let detail_ink = style::secondary_on(&p, p.menu_background);
        for k in self.shown.clone() {
            let s = &self.list[k];
            let rr = self.row(frame, k);
            g.note_pointer_edge(rr);
            let lit = self.chosen == Some(k) || self.hover == Some(k);
            if lit {
                style::fill_rect(g, rr, c(p.menu_selected_background));
            }
            let ink = if lit { c(p.menu_selected_item_text) } else { c(p.menu_item_text) };
            let detail = style::label_fit(
                g,
                rr.right() - px(m::TEXT_INSET),
                rr.center().y,
                style::Align::Right,
                s.detail.clone(),
                style::PLAIN_SIZE,
                font.clone(),
                if lit { ink } else { detail_ink },
                rr.size.width / 2.0,
            );
            let room = (detail.left() - px(m::SPACING)) - (rr.left() + px(m::TEXT_INSET));
            style::label_fit(g, rr.left() + px(m::TEXT_INSET), rr.center().y, style::Align::Left, s.label.clone(), style::PLAIN_SIZE, font.clone(), ink, room);
            let name = format!("{} {}", s.label, s.detail);
            agent::record(g, agent::Node { role: "MenuItem", name: Some(name.trim().to_owned().into()), bounds: rr, enabled: true, clickable: true, selected: Some(lit), ..Default::default() });
        }
    }
}

/// The colours of a query's text: filters' keys in blue, what is left
/// out in red.
fn coloured(text: &str, keys: &[&str], p: &Palette) -> Vec<(Range<usize>, Hsla)> {
    let (key, not) = (c(p.hue_text(olo_theme::Hue::Blue)), c(p.failure));
    let mut out = Vec::new();
    for t in tokens(text, keys) {
        let mut j = t.range.start;
        if t.not {
            out.push((j..j + 1, not));
            j += 1;
        }
        if let Some((_, kr)) = &t.key {
            let end = (kr.end + 1).min(t.range.end);
            out.push((j..end, key));
            j = end;
        }
        if t.not && j < t.range.end {
            out.push((j..t.range.end, not));
        }
    }
    out
}

impl View for SearchField {
    type Message = SearchMsg;

    fn message(&mut self, message: SearchMsg, cx: &mut Cx<Self>) {
        match message {
            SearchMsg::Hover(k) => {
                if self.hover == k {
                    return;
                }
                self.hover = k;
            }
            SearchMsg::OverClear(over) => {
                if self.over_clear == over {
                    return;
                }
                self.over_clear = over;
            }
            SearchMsg::Focus(_) => {}
        }
        cx.invalidate();
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        self.focused = self.is_focused(cx);
        let has_text = !self.text(cx).is_empty();
        let list = self.suggestions(cx);
        if list != self.list {
            self.shown = 0..0;
            self.wheel = 0.;
            self.hover = None;
        }
        self.list = list;
        self.chosen = self.chosen.filter(|&k| k < self.list.len());
        self.hover = self.hover.filter(|&k| k < self.list.len());

        // The well, the magnifier and the clear button.
        let well = cx
            .canvas(move |s: &SearchField, g, b| s.paint_well(g, b, has_text))
            .id("search-well")
            .on_bounds_changed(cx.listener(|s: &mut Self, b: &Bounds<Pixels>, cx| {
                if s.well != *b {
                    s.well = *b;
                    if s.focused && !s.text(cx).is_empty() {
                        cx.invalidate();
                    }
                }
            }))
            .absolute()
            .left(px(0.0))
            .top(px(0.0))
            .size_full()
            .moves_matter_at_edges()
            .on_mouse_move(cx.listener(move |s: &mut Self, e: &MouseMoveEvent, cx| {
                let over = has_text && s.enabled && clear_bounds(cx.scale_factor(), cx.listener_bounds()).contains(&e.position);
                if over != s.over_clear {
                    cx.send(SearchMsg::OverClear(over));
                }
            }))
            .on_hover(cx.listener(|_: &mut Self, over: &bool, cx| {
                if !over {
                    cx.send(SearchMsg::OverClear(false));
                }
            }))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |s: &mut Self, e: &MouseDownEvent, cx| {
                    if has_text && s.enabled && clear_bounds(cx.scale_factor(), cx.listener_bounds()).contains(&e.position) {
                        s.clear(cx);
                        s.field.focus(cx);
                        cx.stop_propagation();
                    }
                }),
            );

        // The text, between the magnifier and the clear button, its
        // capitals on the well's middle (the field centres them on its
        // own: as tall as the well, that's on device pixels at any scale,
        // as a menu's beside it is).
        let text = div()
            .absolute()
            .left(px(m::TEXT_INSET + 10.0 + m::TIGHT + 5.0))
            .right(px(if has_text { m::TEXT_INSET + 12.0 + m::TIGHT } else { m::TEXT_INSET }))
            .top(px(0.0))
            .h(px(m::CONTROL_HEIGHT))
            .on_focus_changed(cx.msg_with(|on: &bool| SearchMsg::Focus(*on)))
            .child(&self.field);

        let mut root = div().relative().w_full().h(px(m::CONTROL_HEIGHT)).child(well).child(text).capture_key_down(cx.listener(|s: &mut Self, e: &KeyDownEvent, cx| {
            if s.key(e, cx) {
                cx.stop_propagation();
            }
        }));

        if !self.list.is_empty() {
            // Keep whole rows. A shorter list follows the arrow keys and scrolls independently.
            let n = self.list.len();
            let (room, up, gap) = self.list_room(cx, n);
            let pad = Self::padding(room, room < n as f32 * m::LABEL_ROW + 2. * m::TIGHT);
            let count = n.min(((room - 2. * pad) / m::LABEL_ROW).floor() as usize).max(1);
            let h = room.min(count as f32 * m::LIST_ROW + 2. * pad);
            let mut first = self.shown.start.min(n - count);
            if let Some(k) = self.chosen {
                first = first.clamp((k + 1).saturating_sub(count), k);
            }
            self.shown = first..first + count;
            let top = if up { -px(h + gap) } else { px(m::CONTROL_HEIGHT + gap) };
            let window = cx.viewport_size().width;
            let width = self.well.size.width.max(px(280.)).min(window);
            let left = (window - width - self.well.left()).min(px(0.)).max(-self.well.left());
            let shown = cx
                .canvas(|s: &SearchField, g, frame| s.paint_list(g, frame))
                .id("search-suggestions")
                .keeps_focus()
                .raised()
                .occlude()
                .w_full()
                .h(px(h))
                .moves_matter_at_edges()
                .on_scroll_wheel(cx.listener(|s: &mut Self, e: &olo_interface::ScrollWheelEvent, cx| {
                    if s.shown.len() < s.list.len() {
                        let frame = cx.listener_bounds();
                        let pitch = s.row(frame, s.shown.start).size.height;
                        s.wheel -= f32::from(e.delta.pixel_delta(pitch).y);
                        let rows = (s.wheel / f32::from(pitch)).trunc() as isize;
                        s.wheel -= rows as f32 * f32::from(pitch);
                        s.move_list(rows, cx);
                        s.hover = s.row_at(frame, e.position);
                        cx.stop_propagation();
                    }
                }))
                .on_mouse_move(cx.listener(|s: &mut Self, e: &MouseMoveEvent, cx| {
                    let k = s.row_at(cx.listener_bounds(), e.position);
                    cx.send(SearchMsg::Hover(k));
                }))
                .on_hover(cx.listener(|_: &mut Self, over: &bool, cx| {
                    if !over {
                        cx.send(SearchMsg::Hover(None));
                    }
                }))
                .on_mouse_down(
                    MouseButton::Left,
                    // (At once: the click takes the keyboard from the
                    // field, and the list is gone by the next turn.)
                    cx.listener(|s: &mut Self, e: &MouseDownEvent, cx| {
                        let frame = cx.listener_bounds();
                        let arrow = s.arrows(frame).find(|(_, band)| band.contains(&e.position) && e.position.y < band.bottom());
                        if let Some((dir, _)) = arrow {
                            s.wheel = 0.;
                            s.move_list(dir, cx);
                            s.field.focus(cx);
                            cx.stop_propagation();
                        } else if let Some(k) = s.row_at(frame, e.position) {
                            let sg = s.list[k].clone();
                            s.take(&sg, cx);
                            cx.stop_propagation();
                        }
                    }),
                );
            root = root.child(div().absolute().top(top).left(left).w(width).child(shown));
        }
        root
    }
}

/// The clear button's place in the well `b` (as `style::snap_centred`).
fn clear_bounds(scale: f32, b: Bounds<Pixels>) -> Bounds<Pixels> {
    let center: Point<Pixels> = point(b.right() - px(m::TEXT_INSET + 6.0), b.center().y);
    let d = (12.0 * scale).round();
    let min = point(px(((f32::from(center.x) * scale - d / 2.0).round()) / scale), px(((f32::from(center.y) * scale - d / 2.0).round()) / scale));
    Bounds { origin: min, size: size(px(d / scale), px(d / scale)) }
}

// ---- The filter bar ------------------------------------------------------

type OnChange = Rc<dyn Fn(&String, &mut WindowCx)>;

/// A row of filter menus, one for each of `facets` in the bar ("Program:
/// Any ▾"), each choosing its filter's values in `text` (a [`Query`]'s);
/// those with values chosen are tinted and in bold. Clear, at the end,
/// empties the query. `on_change` gets the new text. In less room than
/// they take ([`FilterBar::max_width`]: a window a third of a screen
/// wide), the menus that don't fit go on in a row under it, each whole
/// (one wider than the room alone, cut to it): never cut short or left
/// out, as they were (OS Updates' Severity cut, its Repository and
/// Chosen gone, 2026-11-19).
pub struct FilterBar {
    first: Option<olo_interface::FocusHandle>,
    id: SharedString,
    text: String,
    facets: Rc<Vec<Facet>>,
    clear: bool,
    max_width: Option<f32>,
    /// Every row ends at `max_width`, one row too ([`FilterBar::fill`]).
    fill: bool,
    /// Its menus can be opened ([`FilterBar::enabled`]).
    enabled: bool,
    on_change: Option<OnChange>,
}

impl FilterBar {
    /// Let a shortcut focus the first filter. Left and Right move between filters.
    pub fn focus_first(mut self, first: &olo_interface::FocusHandle) -> Self {
        self.first = Some(first.clone());
        self
    }

    pub fn new(id: impl Into<SharedString>, text: impl Into<String>, facets: Rc<Vec<Facet>>) -> FilterBar {
        FilterBar { first: None, id: id.into(), text: text.into(), facets, clear: true, max_width: None, fill: false, enabled: true, on_change: None }
    }

    /// Whether its menus can be opened now: not, they are drawn faded and
    /// passed by Tab, as its search field is when it can't be searched
    /// with ([`SearchField::set_enabled`]), and show what they filter by.
    pub fn enabled(mut self, on: bool) -> Self {
        self.enabled = on;
        self
    }

    /// No Clear button (the app has its own).
    pub fn no_clear(mut self) -> Self {
        self.clear = false;
        self
    }

    /// The room it has across: menus that don't fit go on in the next
    /// row.
    pub fn max_width(mut self, w: f32) -> Self {
        self.max_width = Some(w);
        self
    }

    pub fn on_change(mut self, f: impl Fn(&String, &mut WindowCx) + 'static) -> Self {
        self.on_change = Some(Rc::new(f));
        self
    }

    /// Its one row ends at `max_width` too, its last menu widened, as
    /// wrapped rows do: a bar under a field it would end a hair short of
    /// ([`Header`]).
    pub fn fill(mut self) -> Self {
        self.fill = true;
        self
    }

    /// What its menus choose goes into `field` (`SearchField::choose`):
    /// the field says it changed, as typing does, so the app follows the
    /// field alone.
    pub fn drives(self, field: &Child<SearchField>) -> Self {
        let field: ViewRef<SearchField> = field.downgrade();
        self.on_change(move |text, cx| {
            let text = text.clone();
            field.update(cx, move |s, cx| s.choose(text, cx));
        })
    }

    /// How wide the bar's menus are for `text`.
    pub fn width(text: &str, facets: &[Facet]) -> f32 {
        let q = Query::parse(text, &keys(facets));
        let mut w = 0.0;
        for f in facets.iter().filter(|f| f.bar) {
            let (label, filters) = pill_text(f, &q);
            w += pill_width(&label, filters) + m::SPACING;
        }
        w - m::SPACING
    }
}

fn clear_width() -> f32 {
    let label = crate::words::tr("Clear");
    (f32::from(style::text_width(label, style::PLAIN_SIZE, style::ui_font(FontWeight::NORMAL))) + 2.0 * m::TEXT_INSET).ceil()
}

fn pill_text(f: &Facet, q: &Query) -> (String, bool) {
    let chosen = f.selection(q).labels();
    let summary = match chosen.as_slice() {
        [] => f.any.clone(),
        [one] => (*one).to_owned(),
        [first, rest @ ..] => format!("{first} +{}", rest.len()),
    };
    (if f.label.is_empty() { summary } else { format!("{}: {summary}", f.label) }, !chosen.is_empty())
}

/// How wide a menu is for `text` (in bold when it filters), about.
fn pill_width(text: &str, bold: bool) -> f32 {
    let font = style::ui_font(if bold { FontWeight::BOLD } else { FontWeight::NORMAL });
    pill_around(style::text_width_app(text, style::PLAIN_SIZE, &font))
}

/// How wide it is drawn: its text as shaped (kerned, for the display's
/// scale), so it's never cut short.
fn pill_width_shaped(text: &SharedString, bold: bool) -> f32 {
    let font = style::ui_font(if bold { FontWeight::BOLD } else { FontWeight::NORMAL });
    pill_around(f32::from(style::text_width(text.clone(), style::PLAIN_SIZE, font)))
}

fn pill_around(text: f32) -> f32 {
    // (And a pixel more: laid out on device pixels, its edges can each
    // move a fraction of one, taking it from the text's room.)
    (text + m::TEXT_INSET + 15.0 + m::TIGHT + 1.0).ceil()
}

/// A search and its filters' menus over a list, as the kit's apps have
/// them ([`header`]): the field and the menus in one row when the field
/// keeps `min_field` points beside them, else the menus under the field,
/// their first menu's text `indent` in (over the list's first column's);
/// and what the search keeps (`count`, "12 of 340") at the end of the
/// field's row. The menus write the field's text ([`FilterBar::drives`]).
pub struct Header {
    first: Option<olo_interface::FocusHandle>,
    field: Element,
    drives: ViewRef<SearchField>,
    text: String,
    id: SharedString,
    facets: Rc<Vec<Facet>>,
    width: f32,
    count: Option<SharedString>,
    clear: bool,
    min_field: f32,
    indent: f32,
}

/// Where a [`Header`]'s menus start when under its field: their first
/// menu's text over a list's first column's (inside its two lines of
/// frame), as Log Viewer and Replay have them.
pub fn list_indent(cx: &WindowCx) -> f32 {
    let scale = cx.scale_factor();
    let frame = 2.0 * style::line_pixels(scale) / scale;
    frame + m::CELL_INSET - m::TEXT_INSET
}

/// How near a bar under a header's field may end to the field's right
/// edge before it's made to end at it.
const SNAP: f32 = 8.0;

/// The widths headers were last laid out at, by their ids.
#[derive(Default)]
struct HeaderWidths(std::collections::HashMap<SharedString, f32>);

/// The width header `id` was last laid out at (None before it was):
/// what to hand [`header`] rather than the window's width, so the view
/// that shows it isn't made again at every step of a live resize. The
/// header asks for that itself when a width changes what it is (the
/// menus going under the field, or cut short).
pub fn header_width(cx: &mut WindowCx, id: &str) -> Option<f32> {
    cx.window_state::<HeaderWidths>().0.get(id).copied()
}

/// [`Header`] for `field`, its menus `facets`, in `width` points.
pub fn header(cx: &WindowCx, field: &Child<SearchField>, id: impl Into<SharedString>, facets: Rc<Vec<Facet>>, width: f32) -> Header {
    Header {
        first: None,
        field: field.element(),
        drives: field.downgrade(),
        text: field.read(cx).text(cx).to_owned(),
        id: id.into(),
        facets,
        width,
        count: None,
        clear: true,
        min_field: 240.0,
        indent: 0.0,
    }
}

impl Header {
    /// Let a shortcut focus the first filter. Left and Right move between filters.
    pub fn focus_first(mut self, first: &olo_interface::FocusHandle) -> Self {
        self.first = Some(first.clone());
        self
    }

    /// What the search keeps, at the end of the field's row.
    pub fn count(mut self, count: impl Into<SharedString>) -> Self {
        self.count = Some(count.into());
        self
    }

    /// No Clear menu (the app has its own).
    pub fn no_clear(mut self) -> Self {
        self.clear = false;
        self
    }

    /// The least the field keeps beside the menus in one row.
    pub fn min_field(mut self, w: f32) -> Self {
        self.min_field = w;
        self
    }

    /// The menus' indent when under the field.
    pub fn indent(mut self, x: f32) -> Self {
        self.indent = x;
        self
    }
}

impl IntoElement for Header {
    fn into_element(self) -> Element {
        let font = style::ui_font(FontWeight::NORMAL);
        let count_w = self.count.as_ref().map_or(0.0, |c| style::text_width_app(c, style::PLAIN_SIZE, &font).ceil() + m::SPACING);
        let menus = FilterBar::width(&self.text, &self.facets);
        // What it is at a width: the menus beside the field or under it,
        // and the room they have under it (all they need, mostly). The
        // field takes what's left, so any width of the same shape lays
        // out as it is; one of another has its view say it again.
        let (min_field, indent) = (self.min_field, self.indent);
        // (What its menus take in one row, Clear too: where they'd end.)
        let clear_w = if self.clear && !self.text.trim().is_empty() { m::SPACING + clear_width() } else { 0.0 };
        let natural = menus + clear_w;
        let bar_w = (menus + m::SPACING + 40.0).max(natural);
        let shape = move |width: f32| {
            let one_row = width - bar_w - count_w - m::SPACING >= min_field;
            if one_row {
                return (true, bar_w, false);
            }
            // Under the field in one row and ending a few points off its
            // right edge: made to end at it (or, past it, at the row's end
            // under the count), its last menu widened; a hair off read as
            // a mistake (Log Viewer in a third of a 1600-point screen, 2
            // points: the lint's `control-edges`).
            let (field_right, right) = (width - count_w, indent + natural);
            if natural <= width - indent && (right - field_right).abs() <= SNAP {
                let to = if right <= field_right { field_right } else { width };
                return (false, to - indent, true);
            }
            (false, (width - indent).min(bar_w), false)
        };
        let (one_row, room, fill) = shape(self.width);
        let built = (one_row, room.to_bits(), fill);
        let laid_id = self.id.clone();
        let drives = self.drives;
        let mut bar = FilterBar::new(self.id, self.text, self.facets).on_change(move |text, cx| {
            let text = text.clone();
            drives.update(cx, move |s, cx| s.choose(text, cx));
        });
        bar.first = self.first;
        if !self.clear {
            bar = bar.no_clear();
        }
        if fill {
            bar = bar.fill();
        }
        let count = self.count.map(|c| {
            let look = style::key(&c);
            canvas(move |g, b| {
                let p = theme::palette();
                let r = style::label(g, b.right(), b.center().y, style::Align::Right, c.clone(), style::PLAIN_SIZE, style::ui_font(FontWeight::NORMAL), style::disabled_text(&p));
                agent::record(g, agent::Node::label(c.clone(), r));
            })
            .paint_key(look)
            .w(px((count_w - m::SPACING).max(0.0)))
            .h(px(m::CONTROL_HEIGHT))
            .flex_shrink_0()
        });
        let top = div().flex().flex_row().items_center().gap(px(m::SPACING)).child(div().flex_1().min_w(px(1.0)).child(self.field));
        let header = if one_row {
            top.child(div().w(px(bar_w)).flex_shrink_0().child(bar.max_width(bar_w))).children(count)
        } else {
            div().flex().flex_col().gap(px(m::SPACING)).child(top.children(count)).child(div().pl(px(self.indent)).child(bar.max_width(room)))
        };
        header.on_bounds_changed(move |b, cx| {
            let width = f32::from(b.size.width);
            cx.window_state::<HeaderWidths>().0.insert(laid_id.clone(), width);
            let (one_row, room, fill) = shape(width);
            if (one_row, room.to_bits(), fill) != built {
                cx.invalidate_owner();
            }
        })
    }
}

impl IntoElement for FilterBar {
    fn into_element(self) -> Element {
        let keys_owned: Vec<String> = keys(&self.facets).iter().map(|k| k.to_string()).collect();
        let q = Query::parse(&self.text, &keys(&self.facets));
        let most = self.max_width.unwrap_or(f32::INFINITY).max(40.0);
        let bar: Vec<&Facet> = self.facets.iter().filter(|f| f.bar).collect();
        let labels: Vec<(SharedString, bool)> = bar
            .iter()
            .map(|f| {
                let (label, filters) = pill_text(f, &q);
                (SharedString::from(label), filters)
            })
            .collect();
        let clear_w = (self.clear && !self.text.trim().is_empty()).then(clear_width);
        // Each menu's row and width (and Clear's, last), wrapped in `most`.
        let mut widths: Vec<(f32, bool)> = labels.iter().map(|(l, filters)| (pill_width_shaped(l, *filters), true)).collect();
        widths.extend(clear_w.map(|w| (w, false)));
        let placed = rows_of(&widths, most, self.fill);
        let mut cells: Vec<Vec<Element>> = (0..=placed.last().map_or(0, |p| p.0)).map(|_| Vec::new()).collect();
        for (i, f) in bar.iter().enumerate() {
            let (label, filters) = labels[i].clone();
            let (at, w) = placed[i];
            let (facet, text, keys, on_change) = ((*f).clone(), self.text.clone(), keys_owned.clone(), self.on_change.clone());
            let shown = label.clone();
            let pill = control(SharedString::from(format!("{}-{}", self.id, f.key)), w, m::CONTROL_HEIGHT, move |g, pill, s| {
                // Raised, as a menu field; tinted when it filters.
                let p = theme::palette();
                let base = if filters { olo_theme::mix(p.keyboard_navigation, p.menu_background, 0.82) } else { p.menu_background };
                let inner = style::inset(g, pill, 1.0);
                style::vgradient(g, inner, style::tint(base, 0.82), style::shade(&p, base, 1.05));
                style::frame_rect(g, pill, style::shade(&p, p.panel_background, 1.55));
                style::bevel(g, inner, c(p.shine), style::shade(&p, base, 1.2));
                let ink = c(p.control_text);
                let font = style::ui_font(if filters { FontWeight::BOLD } else { FontWeight::NORMAL });
                // (Its middle on the device grid, as a row beside it puts its own.)
                let cy = style::snap_coord(g, pill.center().y);
                let words = style::label_fit(g, pill.left() + px(m::TEXT_INSET), cy, style::Align::Left, shown.clone(), style::PLAIN_SIZE, font, ink, pill.size.width - px(m::TEXT_INSET + 15.0 + m::TIGHT));
                // With the keyboard: its words underlined, as a menu field's are.
                if s.focused {
                    crate::widgets::buttons::focus_underline(g, words, &p);
                }
                let ax = pill.right() - px(11.0);
                let ay = px(f32::from(pill.center().y).round());
                let mut path = PathBuilder::fill();
                path.move_to(point(ax - px(4.0), ay - px(2.0)));
                path.line_to(point(ax + px(4.0), ay - px(2.0)));
                path.line_to(point(ax, ay + px(2.5)));
                path.close();
                if let Ok(path) = path.build() {
                    g.paint_path(path, ink);
                }
            })
            .look((label.clone(), filters))
            .enabled(self.enabled)
            // (Tab reaches it, and Space opens its menu, as a menu field's: the Jobs view's
            // four were passed over, the keyboard going from the search to the list,
            // jobs-view 2026-12-10.)
            .focusable()
            .agent_value("ComboBox", f.label.clone(), label.clone())
            .on_click(move |_, cx| {
                let pill = cx.listener_bounds();
                let q = Query::parse(&text, &keys.iter().map(String::as_str).collect::<Vec<_>>());
                let chosen = facet.selection(&q);
                let mut menu = Menu::new(facet.label.clone()).item(facet.any.clone(), "any").checked(chosen.is_empty()).separator();
                for v in &facet.values {
                    menu = menu.item(v.label.clone(), format!("v:{}", v.value)).checked(chosen.checked(&v.value));
                    if let Some(n) = v.count {
                        menu = menu.detail(style::thousands(n));
                    }
                }
                let (facet, text, keys, on_change) = (facet.clone(), text.clone(), keys.clone(), on_change.clone());
                menu::popup(cx, menu, pill, Corner::BottomLeft, move |cmd, cx| {
                    let keys: Vec<&str> = keys.iter().map(String::as_str).collect();
                    let query = Query::parse(&text, &keys);
                    let refs = if cmd == "any" {
                        Vec::new()
                    } else if let Some(v) = cmd.strip_prefix("v:") {
                        facet.selection(&query).toggled(v)
                    } else {
                        return;
                    };
                    let mut new = text.clone();
                    facet.set(&mut new, &keys, &refs);
                    if let Some(f) = &on_change
                        && new != text
                    {
                        f(&new, cx);
                    }
                });
            });
            let mut pill = pill.into_element();
            if let Some(first) = &self.first {
                if i == 0 {
                    pill = pill.track_focus(first);
                }
                let last = i + 1 == bar.len();
                pill = pill.on_key_down(move |e, cx| {
                    if e.keystroke.modifiers.modified() {
                        return;
                    }
                    let back = match e.keystroke.key.as_str() {
                        "left" if i > 0 => true,
                        "right" if !last => false,
                        _ => return,
                    };
                    cx.stop_propagation();
                    cx.focus_next(back);
                });
            }
            cells[at].push(pill);
        }
        if clear_w.is_some()
            && let Some(&(at, w)) = placed.last()
        {
            {
                let on_change = self.on_change.clone();
                let clear = crate::words::tr("Clear");
                cells[at].push(
                    control(SharedString::from(format!("{}-clear", self.id)), w, m::CONTROL_HEIGHT, move |g, r, s| {
                        let p = theme::palette();
                        let ink = if s.hovered { c(olo_theme::readable(p.keyboard_navigation, p.panel_background, 4.5)) } else { style::link_ink(&p, p.panel_background) };
                        let words = style::label(g, r.left() + px(m::TEXT_INSET), r.center().y, style::Align::Left, clear, style::PLAIN_SIZE, style::ui_font(FontWeight::NORMAL), ink);
                        if s.focused {
                            crate::widgets::buttons::focus_underline(g, words, &p);
                        }
                    })
                    .look(clear)
                    .pointing()
                    .focusable()
                    .agent("Button", "Clear", None)
                    .on_click(move |_, cx| {
                        if let Some(f) = &on_change {
                            f(&String::new(), cx);
                        }
                    })
                    .into_element(),
                );
            }
        }
        let mut rows: Vec<Element> = cells.into_iter().map(|row| div().flex().flex_row().gap(px(m::SPACING)).h(px(m::CONTROL_HEIGHT)).children(row)).collect();
        if rows.len() == 1 {
            return rows.remove(0);
        }
        div().flex().flex_col().gap(px(m::TIGHT)).children(rows)
    }
}

/// Where a bar's items go in `most` points across, a spacing apart, from
/// their widths (and whether each may be widened): each one's row and
/// the width it's given. Each starts a row when it doesn't fit the room
/// its row has left (a row's first wider than `most` is cut to it). In
/// more than one row, each row's last that may be widened takes what its
/// row has left, so every row ends at the bar's edge: never a ragged
/// edge a few points off another (the layout lint's `control-edges`);
/// with `fill`, one row too.
fn rows_of(widths: &[(f32, bool)], most: f32, fill: bool) -> Vec<(usize, f32)> {
    let mut placed: Vec<(usize, f32)> = Vec::with_capacity(widths.len());
    let (mut row, mut room, mut first) = (0, most, true);
    for &(w, _) in widths {
        if !first && w > room {
            (row, room) = (row + 1, most);
        }
        let w = w.min(room);
        placed.push((row, w));
        room -= w + m::SPACING;
        first = false;
    }
    if row > 0 || (fill && most.is_finite()) {
        for r in 0..=row {
            let at: Vec<usize> = (0..placed.len()).filter(|&i| placed[i].0 == r).collect();
            let used: f32 = at.iter().map(|&i| placed[i].1).sum::<f32>() + m::SPACING * (at.len().saturating_sub(1)) as f32;
            if let Some(&last) = at.iter().rev().find(|&&i| widths[i].1) {
                placed[last].1 += (most - used).max(0.0);
            }
        }
    }
    placed
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A search field with words in it, set evenly between two buttons,
    /// is spaced evenly to the review too: it measures the field by its
    /// well, not by its text between the glass and the clear button.
    #[test]
    fn the_review_measures_a_search_field_by_its_well() {
        use crate::widgets::Button;
        use olo_interface::{Element, IntoElement as _, ParentElement as _, Styled as _, View, div};
        struct Row(Child<SearchField>);
        impl View for Row {
            type Message = ();

            fn body(&mut self, _: &mut Cx<Self>) -> Element {
                let field = div().w(px(96.0)).h(px(m::CONTROL_HEIGHT)).child(&self.0);
                div().size_full().p(px(m::WINDOW_INSET)).flex().flex_row().items_start().gap(px(m::TIGHT)).child(Button::new("New")).child(field).child(Button::new("Show")).into_element()
            }
        }
        let _lint = crate::lint::Lint::new();
        let window = crate::open_window(crate::WindowOptions::new("Filter", 320.0, 80.0), |cx| {
            let field = search_field(cx, "Filter…");
            field.update(cx, |s, cx| s.set_text("docs", cx));
            Row(field)
        });
        // (Once its first frame is drawn: before it, there is nothing to review.)
        let (review, _) = crate::lint::drawn(&window, |cx| crate::review::review_window(cx, false));
        let clear = crate::words::tr("Clear Search");
        assert!(crate::lint::nodes(&window).iter().any(|n| n.name.as_deref() == Some(clear)), "the field shows no clear button");
        let uneven: Vec<String> = review.findings.iter().filter(|f| f.kind == "uneven-gaps").map(|f| f.text.clone()).collect();
        window.close();
        assert!(uneven.is_empty(), "{uneven:?}");
    }

    /// A filter's other key is coloured in the field's text from when the filter has it, and
    /// no longer once it hasn't. (Fault: the field took facets that differ in that alone for
    /// the ones it had, and went on colouring by the first keys it was given.)
    #[test]
    fn a_filters_other_keys_are_coloured_as_they_change() {
        use olo_interface::{Element, IntoElement as _, View};
        struct Row(Child<SearchField>);
        impl View for Row {
            type Message = ();

            fn body(&mut self, _: &mut Cx<Self>) -> Element {
                self.0.element().into_element()
            }
        }
        let _lint = crate::lint::Lint::new();
        let window = crate::open_window(crate::WindowOptions::new("Filter", 320.0, 80.0), |cx| {
            let field = search_field(cx, "Search");
            field.update(cx, |s, cx| s.set_text("who:b-1", cx));
            Row(field)
        });
        let coloured = |facet: Facet| {
            crate::lint::drawn(&window, move |cx| {
                cx.update_main_view(move |row: &mut Row, cx| {
                    row.0.update(cx, |s, cx| s.set_facets(Rc::new(vec![facet]), cx));
                    row.0.read(cx).field.read(cx).coloured()
                })
            })
            .expect("the window's view")
        };
        let by = || Facet::new("by", "By");
        let first = [coloured(by()), coloured(by().also("who")), coloured(by())].map(|c| c.first().cloned());
        assert_eq!(first, [None, Some(0..4), None]);
        window.close();
    }

    #[test]
    fn runs_colour_and_mark() {
        let font = style::ui_font(FontWeight::NORMAL);
        let (base, red, mark) = (Hsla::black(), Hsla::red(), Hsla::white());
        let text = "pool: quota 429";
        let r = runs(text, &font, base, &[(0..4, red)], &[2..8], mark);
        let got: Vec<(usize, bool, bool)> = r.iter().map(|r| (r.len, r.color == red, r.background_color.is_some())).collect();
        assert_eq!(got, vec![(2, true, false), (2, true, true), (4, false, true), (7, false, false)]);
        assert_eq!(r.iter().map(|r| r.len).sum::<usize>(), text.len());
    }

    /// In room for them, in one row as they are; wrapped, each row's last
    /// menu (not Clear) takes its row's room, every row ending at the
    /// bar's edge; one alone wider than the room is cut to it.
    #[test]
    fn a_bar_wraps_into_rows_that_end_together() {
        let menus = [(110.0, true), (140.0, true), (184.0, true), (150.0, true)];
        let all: f32 = 110.0 + 140.0 + 184.0 + 150.0 + 3.0 * m::SPACING;
        assert_eq!(rows_of(&menus, all, false), vec![(0, 110.0), (0, 140.0), (0, 184.0), (0, 150.0)]);
        // One row asked to fill: its last menu takes the rest.
        let filled = rows_of(&menus, all + 8.0, true);
        assert_eq!(filled[3], (0, 158.0));
        let placed = rows_of(&menus, 385.0, false);
        assert_eq!(placed.iter().map(|p| p.0).collect::<Vec<_>>(), [0, 0, 1, 1]);
        for r in 0..2 {
            let row: Vec<f32> = placed.iter().filter(|p| p.0 == r).map(|p| p.1).collect();
            assert_eq!(row.iter().sum::<f32>() + m::SPACING * (row.len() - 1) as f32, 385.0, "row {r} ends at the edge");
        }
        assert_eq!(placed[0].1, 110.0, "only the last widens");
        let with_clear = rows_of(&[(110.0, true), (140.0, true), (184.0, true), (40.0, false)], 300.0, false);
        assert_eq!(with_clear[3].1, 40.0, "Clear keeps its width");
        assert_eq!(with_clear[2].1, 300.0 - 40.0 - m::SPACING, "the menu before it takes the room");
        assert_eq!(rows_of(&[(500.0, true)], 300.0, false), vec![(0, 300.0)]);
    }
}
