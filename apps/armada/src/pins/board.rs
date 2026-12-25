//! The board: the project's pins in the order its host keeps them (`page_order`), the pins in
//! no band first, then each band under a heading of its own, then Resolved. Each pin as it
//! is set to look (its emphasis, hue and density), folded to one line or open.

use olo_armada_proto::pin_board::{Group, PinBand, RESOLVED_BAND, Reader, page_order};
use olo_armada_proto::pin_view::outline::{Gathered, Kind};
use olo_kit::widgets::group_heading;
use olo_theme::Hue;

use super::*;

/// The extra room over a band's heading, above the board's own gap: none over the first, and
/// none after a band folded to its heading (their headings are 34 points apart).
const BAND_ABOVE: f32 = 8.0;
/// From a band's heading to its first pin.
const BAND_BELOW: f32 = 4.0;
/// Between two pins folded to their lines, one over the other ([`between`]).
const FOLDED_GAP: f32 = 6.0;

/// The tab-group colour a pin's hue names (`oa pin set --hue`); none for none, or a name
/// this app doesn't know.
pub(super) fn hue_of(name: Option<&str>) -> Option<Hue> {
    Some(match name? {
        "red" => Hue::Red,
        "orange" => Hue::Orange,
        "yellow" => Hue::Yellow,
        "green" => Hue::Green,
        "teal" => Hue::Teal,
        "blue" => Hue::Blue,
        "purple" => Hue::Purple,
        "gray" => Hue::Gray,
        _ => return None,
    })
}

/// Whether Resolved is folded for `person`: as they left it, else folded, as it starts.
pub(super) fn resolved_folded(bands: &[PinBand], person: Option<&str>) -> bool {
    bands.iter().find(|b| b.name == RESOLVED_BAND).is_none_or(|b| b.is_folded_for(person))
}

/// The band `pin` stands in on the board (Resolved: `""`), where it is in one.
pub(super) fn band_of(pin: &PinInfo) -> Option<String> {
    if pin.resolved.is_some() { Some(RESOLVED_BAND.to_owned()) } else { pin.band.clone().filter(|b| !b.is_empty()) }
}

/// The height of the line a pin's title and latch stand on, at its box's top.
const TITLE_LINE: f32 = 24.0;

/// Between two pins one over the other: 12 points, or 6 where both are folded to their
/// `lines`.
fn between(lines: bool) -> f32 {
    if lines { FOLDED_GAP } else { m::SPACING }
}

/// Pins one over another, as far apart as [`between`] says.
fn stacked(items: Vec<(Element, bool)>) -> Element {
    let mut column = div().flex().flex_col().w_full();
    let mut before: Option<bool> = None;
    for (item, folded) in items {
        let gap = before.map_or(0.0, |was| between(was && folded));
        column = column.child(div().w_full().pt(px(gap)).child(item));
        before = Some(folded);
    }
    column
}

impl PinsPane {
    /// `boxed`, the box of `pin`, as the pin is set to look: its title stronger or quieter,
    /// the chip of its hue before it, and tighter inside where it is compact.
    pub(super) fn styled(&self, boxed: BBox, pin: &PinInfo) -> BBox {
        let mut boxed = match pin.emphasis.as_deref() {
            Some("strong") => boxed.lead(),
            Some("quiet") => boxed.quiet(),
            _ => boxed,
        };
        if let Some(hue) = hue_of(pin.hue.as_deref()) {
            boxed = boxed.chip(theme::palette().hue(hue), crate::accent::said(hue));
        }
        boxed.compact(pin.density.as_deref() == Some("compact"))
    }

    /// A pin's foot, with what its open thread says at its right end ("3 comments, 1 new"),
    /// which opens the Comments pane at the pin's card.
    pub(super) fn foot_with_thread<H: PinHost>(&mut self, cx: &mut Cx<H>, pin: &PinInfo, width: f32) -> Element {
        let Some((said, new)) = self.comments_said(pin).filter(|_| self.comments_kept) else {
            return self.pin_foot(cx, pin, width);
        };
        let font = style::ui_font(if new { FontWeight::SEMIBOLD } else { FontWeight::NORMAL });
        // (In the size of the foot it stands beside, a compact pin's too: on one baseline.)
        let size = self.set.small;
        let words_w = f32::from(style::text_width(SharedString::from(said.clone()), size, font.clone())).ceil() + 1.0;
        let foot = self.pin_foot(cx, pin, (width - words_w - m::SPACING).max(0.0));
        let name = pin.name.clone();
        let shown: SharedString = said.into();
        let named = shown.clone();
        let words = olo_kit::widgets::control(format!("pin {} comments", pin.name), words_w, m::LABEL_ROW, move |g, b, state| {
            let p = theme::palette();
            let ink = if new || state.hovered { style::c(p.panel_text) } else { style::secondary_text(&p) };
            style::label(g, b.right(), b.center().y, style::Align::Right, shown.clone(), size, font.clone(), ink);
        })
        .look((named.clone(), new, size.to_bits()))
        .pointing()
        .agent("Button", named, None)
        .on_click(cx.msg(H::pin_msg(PinsMsg::ShowComments(Some(name), false))));
        div().flex().flex_row().items_center().w_full().gap(px(m::SPACING)).child(div().flex_1().min_w_0().child(foot)).child(words).into_element()
    }

    /// What a pin's open thread says to the person: how many comments, and how many are new
    /// to them ("3 comments, 1 new"), and whether any are. None where it has none open.
    pub(super) fn comments_said(&self, pin: &PinInfo) -> Option<(String, bool)> {
        let thread = pin.thread.as_ref().filter(|t| t.is_open())?;
        let new = self.me.as_ref().map_or(0, |me| thread.new_for(&Reader::Person(me.clone())));
        let all = olo_kit::words::count(thread.size() as u64, "1 comment", "{n} comments");
        Some(if new > 0 { (olo_kit::tr!("{}, {}", all, olo_kit::words::count(new as u64, "1 new", "{n} new")), true) } else { (all, false) })
    }

    /// The words at the end of a pin's line, folded: who resolved it and when, for a pin
    /// resolved; its thread, where one is open (in the primary ink where it has news); else
    /// how long ago it changed, following the clock. With the room they take.
    pub(super) fn folded_words<H: PinHost>(&mut self, cx: &mut Cx<H>, pin: &PinInfo) -> (Element, f32) {
        let font = style::ui_font(FontWeight::NORMAL);
        let measure = |t: &str, font: &olo_kit::Font| f32::from(style::text_width(SharedString::from(t.to_owned()), style::SMALL_SIZE, font.clone())).ceil() + 1.0;
        if let Some(resolved) = &pin.resolved {
            let when = olo_kit::when::short(resolved.at.div_euclid(1000), olo_kit::when::now(), olo_kit::when::twenty_four_hour());
            let said = format!("{} · {when}", clean(&resolved.by, olo_armada_proto::presence::HANDLE_MOST));
            let w = measure(&said, &font);
            return (StringView::new(said).small(true).dim(true).height(m::LABEL_ROW).into_element(), w);
        }
        if let Some((said, new)) = self.comments_said(pin) {
            let semibold = style::ui_font(FontWeight::SEMIBOLD);
            let w = measure(&said, if new { &semibold } else { &font });
            // (News in the primary ink and semibold; else quiet, in the secondary.)
            let words = if new {
                let p = theme::palette();
                div().h(px(m::LABEL_ROW)).flex().items_center().text_size(px(style::SMALL_SIZE)).font_weight(FontWeight::SEMIBOLD).text_color(style::c(p.panel_text)).whitespace_nowrap().child(said).into_element()
            } else {
                StringView::new(said).small(true).dim(true).height(m::LABEL_ROW).into_element()
            };
            return (words, w);
        }
        // (Its age, as its foot says it, in a view of its own that follows the clock; its room
        // the widest those words come to within a day, so a turn of the clock lays nothing out.)
        let at = pin.data_updated_at.max(pin.updated_at);
        let ages = [0u64, 59 * 60, 23 * 3600, (olo_kit::when::now() * 1000 - at).max(0) as u64 / 1000];
        let w = ages.into_iter().map(|secs| measure(&crate::board::said_of_age(std::time::Duration::from_secs(secs)), &font)).fold(0.0, f32::max);
        let key = (pin.name.clone(), 0, 1);
        let foot = blocks::FootLine { parts: Vec::new(), changed: false, width: w, size: style::SMALL_SIZE, right: true };
        (self.foot_words_at(cx, key, at, foot), w)
    }
}

/// A pin's words `gathered` ([`PinsPane::words_shown`]) as plain text, as Copy as Text copies
/// them: its title, then its sections' titles and each block's words in its view's order, each
/// under its section.
pub(super) fn pin_text(gathered: &Gathered) -> String {
    let mut text = String::new();
    for thing in &gathered.things {
        let depth = thing.in_sections.len();
        match thing.kind {
            Kind::Pin => text.push_str(&thing.words),
            Kind::Section => {
                text.push_str("\n\n");
                text.push_str(&"  ".repeat(depth.saturating_sub(1)));
                text.push_str(&thing.words);
            }
            Kind::Block => {
                text.push('\n');
                text.push_str(&"  ".repeat(depth));
                text.push_str(&thing.words);
            }
        }
    }
    text.push('\n');
    text
}

impl ArmadaApp {
    /// The board, in its well: each group of [`page_order`] (the pins in no band with no
    /// heading; a band under its heading; Resolved last), its pins set wide across it, then
    /// the rest in `across` columns `col_w` wide, a pin in the column shortest so far. A
    /// band folded is its heading alone. `held` puts each pin in what holds it on the tab
    /// (its keys, its menu, the place it is brought into view).
    #[allow(clippy::too_many_arguments)]
    pub(super) fn pins_board(&mut self, cx: &mut Cx<Self>, pins: &Rc<Vec<PinInfo>>, across: usize, col_w: f32, box_w: f32, wide_w: f32, folds: bool) -> Element {
        let bands = self.pins_pane.bands.clone();
        let person = self.pins_pane.reader().map(str::to_owned);
        let groups = page_order(pins, &bands);
        let mut board = div().flex().flex_col().gap(px(m::SPACING)).w_full();
        let mut close = true;
        for group in &groups {
            let held = group.pins();
            // (Resolved pins are lines across the band, whatever their place.)
            let resolved = matches!(group, Group::Resolved(_));
            let heading = match group {
                Group::Loose(_) => None,
                Group::Band(band, _) => Some((band.name.clone(), band.name.clone(), band.is_folded_for(person.as_deref()))),
                Group::Resolved(_) => Some((RESOLVED_BAND.to_owned(), olo_kit::words::tr("Resolved").to_owned(), resolved_folded(&bands, person.as_deref()))),
            };
            let heading = heading.map(|(name, label, folded)| {
                let folded = folded && !self.pins_pane.holds_band(&name);
                (name, label, folded)
            });
            let mut part = div().flex().flex_col().w_full();
            if let Some((name, label, folded)) = &heading {
                let words = self.band_words(name, held, *folded);
                let name = name.clone();
                let id = if name.is_empty() { "pins band resolved".to_owned() } else { format!("pins band {name}") };
                let latch = group_heading(id, label.clone(), words, !folded, cx.msg_with(move |open: &bool| Msg::Pins(PinsMsg::FoldBand(name.clone(), !*open))));
                part = part.child(div().w_full().pt(px(if close { 0.0 } else { BAND_ABOVE })).child(latch));
                close = *folded;
                if *folded {
                    board = board.child(part);
                    continue;
                }
            }
            let mut wide: Vec<(Element, bool)> = Vec::new();
            let mut columns: Vec<(usize, Vec<(Element, bool)>)> = (0..across).map(|_| (0, Vec::new())).collect();
            for pin in held {
                let across_band = resolved || pin.is_wide();
                let folded = self.pins_pane.folded(pin);
                let element = self.held_pin(cx, pin, if across_band { wide_w } else { box_w }, folds, folded);
                if across_band {
                    wide.push((element, folded));
                    continue;
                }
                // (Placed by the blocks its view has, folded or open: folding a pin moves no
                // other between columns, only closes the room under it.)
                let shortest = (0..across).min_by_key(|i| columns[*i].0).unwrap_or(0);
                columns[shortest].0 += olo_armada_proto::pin_view::blocks_in(&pin.view) + 3 + 2 * pin.files.len();
                columns[shortest].1.push((element, folded));
            }
            let mut body = div().flex().flex_col().w_full();
            // (From the pins set wide to the columns: as between two pins of one column, by the
            // last wide one and the first of every column that has one.)
            let lines = wide.last().is_some_and(|(_, folded)| *folded) && columns.iter().filter_map(|(_, boxes)| boxes.first()).all(|(_, folded)| *folded);
            let under_wide = if wide.is_empty() { 0.0 } else { between(lines) };
            if !wide.is_empty() {
                body = body.child(stacked(wide));
            }
            if columns.iter().any(|(_, boxes)| !boxes.is_empty()) {
                let mut grid = div().flex().flex_row().items_start().gap(px(GUTTER)).w_full().pt(px(under_wide));
                for (_, boxes) in columns {
                    grid = grid.child(div().w(px(col_w)).flex_shrink_0().child(stacked(boxes)));
                }
                body = body.child(grid);
            }
            part = part.child(div().w_full().pt(px(if heading.is_some() { BAND_BELOW } else { 0.0 })).child(body));
            board = board.child(part);
            close = false;
        }
        // (Where a pin not drawn now was: nowhere, for what asks whether it is on screen.)
        let keys = &self.pins_pane.keys;
        self.pins_pane.placed.retain(|name, _| keys.iter().any(|k| &k.name == name));
        board
    }

    /// What a band's heading says after its name: how many pins it holds; folded, how many
    /// of them changed since the person last looked too.
    fn band_words(&self, band: &str, pins: &[&PinInfo], folded: bool) -> String {
        let mut said = olo_kit::words::count(pins.len() as u64, "1 pin", "{n} pins");
        if folded {
            let changed = pins.iter().filter(|p| self.pins_pane.marks.contains_key(&p.name)).count();
            if changed > 0 {
                said = format!("{said} · {}", olo_kit::words::count(changed as u64, "1 changed", "{n} changed"));
            }
            // (While Find is open: the matches it hides.)
            let found = self.pins_pane.matches_in_band(band);
            if found > 0 {
                said = format!("{said} · {}", olo_kit::words::count(found as u64, "1 match", "{n} matches"));
            }
        }
        said
    }

    /// Pin `pin` in its box, `width` across, held as the tab holds each: in the focus scope
    /// its keys go to, its menu on a right press, and brought into view where it was asked.
    fn held_pin(&mut self, cx: &mut Cx<Self>, pin: &PinInfo, width: f32, folds: bool, folded: bool) -> Element {
        self.pins_pane.attach_why = self.attach_why(pin);
        let scope = olo_kit::FocusHandle::new();
        self.pins_pane.keys.push(PinKeys { name: pin.name.clone(), scope: scope.clone(), ..Default::default() });
        let boxed = self.pins_pane.pin_box(cx, pin, width, folds, folded);
        let boxed = self.pins_pane.title_marked(pin, boxed);
        let (name, over, placed, entered) = (pin.name.clone(), pin.name.clone(), pin.name.clone(), pin.name.clone());
        let latch = self.pins_pane.latch_pressed.clone();
        // (Asked to be brought into view: over it, in a node of its own keyed anew at each
        // time asked, which is laid out anew and so says where it is.)
        let asked = (self.pins_pane.reveal.as_deref() == Some(pin.name.as_str())).then(|| {
            let name = pin.name.clone();
            div().id(format!("pin asked for {}", self.pins_pane.reveals)).absolute().inset_0().on_bounds_changed(cx.listener(move |this: &mut Self, b: &Bounds<Pixels>, cx| this.pin_laid_out(&name, b, cx)))
        });
        div()
            .id(format!("pin {} held", pin.name))
            .relative()
            .with_focus_handle(&scope)
            .w_full()
            // (Where it is, told as it is laid out or moves: what is on screen is seen.)
            .on_bounds_changed(cx.listener(move |this: &mut Self, b: &Bounds<Pixels>, cx| this.pin_laid_out(&placed, b, cx)))
            .on_mouse_down(MouseButton::Right, cx.listener(move |this: &mut Self, e: &MouseDownEvent, cx| this.message(Msg::Pins(PinsMsg::Context(name.clone(), e.position)), cx)))
            // (A press on its latch, or the keyboard come into it, told to what Find holds
            // open.)
            .on_mouse_down(MouseButton::Left, move |e: &MouseDownEvent, cx| {
                if folds && e.position.y - cx.listener_bounds().top() < px(TITLE_LINE) {
                    latch.set(true);
                }
            })
            .on_focus_changed(cx.listener(move |this: &mut Self, inside: &bool, cx| {
                if *inside {
                    this.pin_entered(&entered, cx);
                }
            }))
            // (The pin under the pointer: what ⌥⌘Y M comments on where no pin has the keyboard.)
            .on_hover(cx.listener(move |this: &mut Self, hovered: &bool, _| {
                if *hovered {
                    this.pins_pane.pointer = Some(over.clone());
                } else if this.pins_pane.pointer.as_deref() == Some(over.as_str()) {
                    this.pins_pane.pointer = None;
                }
            }))
            .child(boxed)
            .children(asked)
            .into_element()
    }

    /// The pin a key for one acts on: the one with the keyboard, else the one under the
    /// pointer.
    pub(crate) fn pin_in_reach(&self, cx: &Cx<Self>) -> Option<String> {
        let focused = self.pins_pane.keys.iter().find(|k| k.scope.contains_focused(cx)).map(|k| k.name.clone());
        focused.or_else(|| self.pins_pane.pointer.clone()).filter(|name| self.pins.iter().any(|p| &p.name == name))
    }

    /// The Comments pane at the next thread with comments new to the person, after the one
    /// open, in the board's order.
    pub(crate) fn next_new_comment(&mut self, cx: &mut Cx<Self>) {
        let me = self.reader_here();
        let order: Vec<String> = page_order(&self.pins, &self.pin_bands).iter().flat_map(|g| g.pins().iter().filter(|p| p.thread.as_ref().is_some_and(|t| t.is_open() && t.new_for(&me) > 0)).map(|p| p.name.clone()).collect::<Vec<_>>()).collect();
        let open = self.pins_pane.comments.card.clone();
        let after = open.and_then(|o| order.iter().position(|n| *n == o)).map_or(0, |i| i + 1);
        if let Some(next) = order.get(after).or_else(|| order.first()).cloned() {
            self.show_comments(Some(next), false, cx);
        }
    }

    /// The next pin that asks the person something, after the one last brought into view,
    /// in the board's order: its band opened and the pin brought into view.
    pub(crate) fn next_pin_that_asks(&mut self, cx: &mut Cx<Self>) {
        let order: Vec<String> = page_order(&self.pins, &self.pin_bands).iter().flat_map(|g| g.pins().iter().filter(|p| p.attention.is_some()).map(|p| p.name.clone()).collect::<Vec<_>>()).collect();
        let after = self.pins_pane.asked_last.as_ref().and_then(|o| order.iter().position(|n| n == o)).map_or(0, |i| i + 1);
        if let Some(next) = order.get(after).or_else(|| order.first()).cloned() {
            self.pins_pane.asked_last = Some(next.clone());
            if self.pins.iter().find(|p| p.name == next).is_some_and(|p| self.pins_pane.own_folded(p)) {
                self.pins_message(PinsMsg::Fold(vec![next.clone()], Some(false)), cx);
            }
            self.pin_reveal(next, cx);
        }
    }

    /// Whether the person has band `name` (Resolved: `""`) folded.
    pub(super) fn band_folded(&self, name: &str) -> bool {
        self.pin_bands.iter().find(|b| b.name == name).map_or(name == RESOLVED_BAND, |b| b.is_folded_for(Some(&self.config.user.handle)))
    }

    /// Whether the person has folded or opened band `name` (Resolved: `""`) themselves.
    pub(super) fn band_folded_by_me(&self, name: &str) -> bool {
        self.pin_bands.iter().any(|b| b.name == name && b.folded_by.contains_key(&self.config.user.handle))
    }

    /// Band `name` (Resolved: `""`) folded or opened for the person: at once here, and kept
    /// for them by the host.
    pub(super) fn fold_band(&mut self, name: String, fold: bool, cx: &mut Cx<Self>) {
        let Some(tree_id) = self.active_tree.clone() else { return };
        let me = self.config.user.handle.clone();
        match self.pin_bands.iter_mut().find(|b| b.name == name) {
            Some(band) => {
                band.folded_by.insert(me, fold);
            }
            None if name == RESOLVED_BAND => {
                self.pin_bands.push(PinBand { name: name.clone(), folded: true, folded_by: [(me, fold)].into_iter().collect() });
            }
            None => return,
        }
        cx.invalidate();
        let Some(conn) = self.conn.clone() else { return };
        let (messenger, from) = (cx.messenger(), Arc::downgrade(&conn));
        let request = Request::PinFold { tree_id, names: Vec::new(), fold: Some(fold), ids: Vec::new(), mine: true, bands: vec![name] };
        cx.work(
            move || match conn.call_reply(request) {
                Ok(reply) if reply.ok => None,
                Ok(reply) => Some(reply.error.unwrap_or_else(|| olo_kit::words::tr("daemon error").into())),
                Err(trouble) => {
                    messenger.send(Msg::CallTrouble(from, trouble));
                    None
                }
            },
            |refused| Msg::Pins(PinsMsg::Refused(refused)),
        );
    }
}
