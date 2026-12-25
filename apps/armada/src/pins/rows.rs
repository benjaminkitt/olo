//! A pin's `list`: items each with its mark, its words and its detail; an item may have a
//! meter (`value` of `max`), and a list that says `show` folds the items past that many
//! under a row of its own, “Show 22 More”, its words a link's and its latch a section's.

use olo_armada_proto::pin_view::{self, MOST_ITEM, MOST_LABEL, MOST_LIST_ITEMS, prop, prop_text, said};
use olo_kit::widgets::PaneSwitch;

use super::words::{Look, Set};
use super::*;

/// A list's item's meter, where it has one: how full its bar is, and its figure.
pub(super) struct Meter {
    pub fraction: f32,
    pub figure: String,
}

/// An item's meter: its `value` of its `max` (100 where it has none, or none above 0), as a
/// `progress` block reads them. Its bar empty below 0 and full past its max; its figure a
/// whole percentage, or with a max “3 of 8” in the app's words, the numbers as given. None
/// where it has no `value`.
pub(super) fn meter_of(item: &Value) -> Option<Meter> {
    let Value::Object(map) = item else { return None };
    let value = map.get("value").filter(|v| !v.is_null())?;
    let number = |v: &Value| v.as_f64().or_else(|| v.as_str().and_then(|s| s.trim().parse::<f64>().ok())).filter(|n| n.is_finite());
    let v = number(value).unwrap_or(0.0);
    let given = map.get("max").filter(|m| !m.is_null()).and_then(number);
    let max = given.filter(|m| *m > 0.0).unwrap_or(100.0);
    let fraction = (v / max).clamp(0.0, 1.0) as f32;
    let figure = match map.get("max").filter(|m| !m.is_null()) {
        Some(_) => olo_kit::tr!("{} of {}", said(&serde_json::json!(v)), said(&serde_json::json!(given.unwrap_or(max)))),
        None => format!("{:.0}%", fraction * 100.0),
    };
    Some(Meter { fraction, figure })
}

/// A meter's bar beside an item's words, and the least its figure's column is.
pub(super) const METER_BAR: f32 = 84.0;
pub(super) const FIGURE_LEAST: f32 = 40.0;
/// The least a list's line is for its meters on the words' first line.
const METERS_BESIDE: f32 = 360.0;
/// How far a meter's bar and an item's detail are under what is over them.
pub(super) const UNDER: f32 = 3.0;

/// How far in an item's words begin: under the words of a section's heading, its mark under
/// the heading's latch.
pub(super) const WORDS_IN: f32 = PaneSwitch::LABEL_INSET;

/// An item's mark in its column, level with the capitals of its words' first line in `set`'s
/// plain size.
pub(super) fn mark_column(mark: Element, set: Set) -> Element {
    const MARK: f32 = 8.0;
    div().flex_shrink_0().w(px(WORDS_IN)).pl(px((WORDS_IN - m::MARK_GAP - MARK) / 2.0)).pt(px(style::paragraph_caps_middle(set.plain) - MARK / 2.0)).child(mark).into_element()
}

/// How far apart a list's or steps' lines are: where one has a meter, where one is of more
/// than a line, and where none is.
pub(super) fn line_gap(set: Set, metered: bool, tall: bool) -> f32 {
    match (metered, tall) {
        (true, _) if set.compact() => m::TIGHT,
        (true, _) => m::SPACING,
        _ if set.compact() => 3.0,
        (false, true) => m::TIGHT,
        (false, false) => 2.0,
    }
}

/// The widest of `figures`, on the device's pixels, and [`FIGURE_LEAST`] at least.
pub(super) fn figure_column<'a>(figures: impl Iterator<Item = &'a str>, set: Set) -> f32 {
    let s = olo_kit::scale_factor();
    figures.map(|f| (f32::from(style::text_width(SharedString::from(f.to_owned()), set.plain, style::ui_font(FontWeight::NORMAL))) * s).ceil() / s).fold(FIGURE_LEAST, f32::max)
}

/// A meter's figure, right-set in its column on the words' first line.
pub(super) fn figure_el(figure: &str, column: f32, set: Set) -> Element {
    div().w(px(column)).flex_shrink_0().child(set.words(figure.to_owned()).right(true).line(set.line())).into_element()
}

/// The `id` a list's fold is kept by, where it has one (else by its place: [`local_fold`]).
fn list_id(block: &Value) -> Option<String> {
    block.get("id").and_then(Value::as_str).filter(|id| pin_view::is_id(id) && !id.contains("{{")).map(str::to_owned)
}

impl PinsPane {
    /// Whether a list's items past its `show` are drawn folded, and what its fold is kept by:
    /// as the person has it, but where Find holds it open.
    pub(super) fn list_folded(&self, pin: &PinInfo, block: &Value) -> (String, bool) {
        let (key, folded) = self.own_list_folded(pin, block);
        let held = self.holds_part(&pin.name, &key);
        (key, folded && !held)
    }

    /// What the fold of the block being drawn is kept by: its `id`, where it has one and its
    /// host knows it by that. In a grid's cell, where a block of one id is in every row and
    /// its host knows none, its place.
    pub(super) fn fold_key(&self, id: Option<String>) -> String {
        id.filter(|_| self.row.is_none()).unwrap_or_else(|| local_fold(&self.path))
    }

    /// Whether the person has a list's items past its `show` folded, and what that is kept by:
    /// its host keeps it by the list's `id` (`PINS_LIST_FOLDS`), else this window; folded at
    /// first.
    pub(super) fn own_list_folded(&self, pin: &PinInfo, block: &Value) -> (String, bool) {
        let key = self.fold_key(list_id(block));
        let folded = if self.lists_kept && !key.starts_with(LOCAL_FOLD) {
            // (The person's own fold first, where the host keeps one for them.)
            let mine = self.reader().and_then(|me| pin.person_folds.get(me)).and_then(|folds| folds.get(&key)).copied();
            mine.or_else(|| pin.folds.get(&key).copied())
        } else {
            self.sections_here.get(&(pin.name.clone(), key.clone())).copied()
        };
        let folded = folded.unwrap_or(true) && !self.is_opened_here(pin, &key);
        (key, folded)
    }

    /// The row a list's items past its `show` stand under: the latch, and “Show 22 More” in
    /// the ink of a link; open, “Show Fewer”. Folded while Find is open, it says how many of
    /// Find's matches it holds ("Show 22 More · 1 match").
    #[allow(clippy::too_many_arguments)]
    pub(super) fn more_row<H: PinHost>(&mut self, cx: &mut Cx<H>, pin: &PinInfo, key: String, hidden: usize, found: usize, folded: bool, width: f32, at: usize) -> Element {
        let more = if folded { olo_kit::words::count(hidden as u64, "Show 1 More", "Show {n} More") } else { olo_kit::words::tr("Show Fewer").to_owned() };
        let more = if folded && found > 0 { olo_kit::tr!("{} · {}", more, olo_kit::words::count(found as u64, "1 match", "{n} matches")) } else { more };
        let (name, part) = (pin.name.clone(), key.clone());
        let switch = PaneSwitch::new(more, !folded).id(format!("pin {} list {at} more", pin.name)).link().max_width(width);
        let switch = if self.set.compact() { switch.size(self.set.small) } else { switch };
        let switch = match self.landing_latch(&pin.name, Some(&key)) {
            Some(handle) => switch.track_focus(handle),
            None => switch,
        };
        let latch = switch.on_toggle(cx.msg_with(move |open: &bool| H::pin_msg(PinsMsg::FoldSection(name.clone(), part.clone(), !*open)))).into_element();
        self.part_latch(&pin.name, &key, latch)
    }

    /// A `list` block, `width` across: its items, each with its mark, its words, its detail
    /// and its meter; the items past its `show` under their row, folded at first.
    pub(super) fn pin_list<H: PinHost>(&mut self, cx: &mut Cx<H>, pin: &PinInfo, block: &Value, width: f32, at: usize) -> Element {
        let data = self.binding(pin);
        let p = theme::palette();
        let items = match prop(block, data, "items") {
            Value::Array(items) => items,
            Value::Null => Vec::new(),
            other => vec![other],
        };
        if items.is_empty() {
            let empty = clean(&prop_text(block, data, "empty"), MOST_LABEL);
            return self.set.note(if empty.is_empty() { olo_kit::words::tr("Nothing yet.").to_owned() } else { empty }).dim(true).height(m::LABEL_ROW).into_element();
        }
        let set = self.set;
        let things = self.find_things(pin);
        let listed = &items[..items.len().min(MOST_LIST_ITEMS)];
        let meters: Vec<Option<Meter>> = listed.iter().map(meter_of).collect();
        let metered = meters.iter().any(Option::is_some);
        let column = figure_column(meters.iter().flatten().map(|m| m.figure.as_str()), set);
        // (Its meters on the words' first line where the line has room and the figures
        // aren't wider than a bar; else each bar under its words.)
        let beside_meters = width >= METERS_BESIDE && column <= METER_BAR;
        let name = pin_view::named(block, data, at);
        if metered && !beside_meters {
            self.decide(format!("{name}: its meters under their items’ words (beside them, the line would be under {METERS_BESIDE:.0} points or a figure wider than the bar)"));
        }
        let show = pin_view::shows(block).filter(|n| *n < listed.len());
        // (An item of more than a line, its words wrapped or its detail under them, and
        // the list's items stand apart as steps do: two points apart, the plan's long
        // risks read as one paragraph, the layout check finding them crowded. With a
        // meter, every item stands apart, each read as one thing.)
        let mut tall = metered;
        // (A detail beside its item's words while it is at most a third of the line;
        // longer, under them, small and flush with them: the lead's first pin's
        // details of 40 to 110 characters, kept whole beside, crushed the words to
        // nothing and ran out of the box. With a meter in the list, or a link in it,
        // always under.)
        let third = width / 3.0;
        let mut under = 0;
        let mut lines: Vec<Element> = Vec::new();
        let font = style::ui_font(FontWeight::NORMAL);
        for (i, (item, meter)) in listed.iter().zip(&meters).enumerate() {
            let (text, mark, detail) = match item {
                Value::Object(map) => (map.get("text").map(said).unwrap_or_default(), map.get("mark").and_then(Value::as_str).map(str::to_owned), map.get("detail").map(said).unwrap_or_default()),
                other => (said(other), None, String::new()),
            };
            if let Some(n) = show
                && i == n
            {
                let (key, mut folded) = self.list_folded(pin, block);
                let found = self.found_past(pin, &things, n, &key, &mut folded);
                lines.push(self.more_row(cx, pin, key, listed.len() - n, found, folded, width, at));
                tall = true;
                if folded {
                    // (What its folded items make of the pin's links, spent: a link after
                    // them is the same one folded or open.)
                    for rest in &listed[n..] {
                        let (text, detail) = match rest {
                            Value::Object(map) => (map.get("text").map(said).unwrap_or_default(), map.get("detail").map(said).unwrap_or_default()),
                            other => (said(other), String::new()),
                        };
                        self.spend_words(pin, &text, MOST_ITEM, false);
                        self.spend_words(pin, &detail, MOST_ITEM, false);
                    }
                    break;
                }
            }
            let text = self.linked(pin, &text, MOST_ITEM, false);
            let detail = self.linked(pin, &detail, MOST_ITEM, false);
            let mark = match mark.as_deref() {
                Some("done") => StatusMark::Healthy,
                Some("doing") => StatusMark::Doing,
                // (A section's word for it and a step's, too.)
                Some("blocked" | "waiting") => StatusMark::Warning,
                Some("failed") => StatusMark::Error,
                _ => StatusMark::Off,
            };
            let detail_width = f32::from(style::text_width(SharedString::from(detail.text.clone()), set.small, font.clone()));
            let beside = !metered && detail.links.is_empty() && detail.sites.is_empty() && !detail.text.is_empty() && detail_width <= third;
            let meter_room = match meter {
                Some(_) if beside_meters => METER_BAR + m::SPACING + m::TIGHT + column,
                Some(_) => column + m::TIGHT,
                None => 0.0,
            };
            // (Its words' room: the line less its mark, and its detail or meter beside.)
            let room = width - WORDS_IN - if beside { detail_width + m::TIGHT } else { 0.0 } - meter_room;
            tall |= (!detail.text.is_empty() && !beside) || f32::from(style::text_width(SharedString::from(text.text.clone()), set.plain, font.clone())) > room;
            let label = text.text.clone();
            let part = 2 * i as u32;
            under += usize::from(!beside && !detail.text.is_empty());
            let found = self.found_in_item(pin, &things, i);
            let line = self.marked(found.clone(), |pane| {
                let words = pane.linked_words(cx, pin, (at, part + 1), text, Look::default(), room);
                // (Its words, and under them, narrow, its meter, and its detail.)
                let mut body = div().flex_1().min_w_0().flex().flex_col();
                match (meter, beside_meters) {
                    (Some(meter), false) => {
                        let first = div().flex().flex_row().items_start().gap(px(m::TIGHT)).w_full().child(div().flex_1().min_w_0().child(words)).child(figure_el(&meter.figure, column, set));
                        body = body.child(first).child(div().pt(px(UNDER)).w_full().child(Self::meter_bar(&label, &meter.figure, meter.fraction)));
                    }
                    _ => body = body.child(words),
                }
                let mut beside_el = None;
                if beside {
                    beside_el = Some(set.note(detail.text).beside(set.plain).line(set.line()).dim(true));
                } else if !detail.text.is_empty() {
                    let detail_el = pane.linked_words(cx, pin, (at, part + 2), detail, Look::small_dim(), width - WORDS_IN);
                    body = body.child(if metered { div().pt(px(UNDER)).w_full().child(detail_el).into_element() } else { detail_el });
                }
                let mut line = div().flex().flex_row().items_start().w_full().child(mark_column(status_mark_el(mark, p.panel_background), set)).child(body);
                if let Some(beside_el) = beside_el {
                    line = line.child(div().flex_shrink_0().pl(px(m::TIGHT)).child(beside_el));
                }
                Self::with_meter_beside(line.into_element(), meter.as_ref().filter(|_| beside_meters), &label, column, set)
            });
            lines.push(self.find_held(found.as_ref(), line));
        }
        if under > 0 && !metered {
            self.decide(format!(
                "{name}: {under} item{} detail{} under {}, not beside (longer than a third of the line, {third:.0} points)",
                if under == 1 { "’s" } else { "s’" },
                if under == 1 { "" } else { "s" },
                if under == 1 { "its words" } else { "their words" }
            ));
        }
        if items.len() > MOST_LIST_ITEMS {
            lines.push(set.note(olo_kit::words::count((items.len() - MOST_LIST_ITEMS) as u64, "and 1 more", "and {n} more")).dim(true).height(m::LABEL_ROW).into_element());
        }
        div().flex().flex_col().gap(px(line_gap(set, metered, tall))).w_full().children(lines).into_element()
    }

    /// An item's line with its meter on its words' first line, where it has one there: the
    /// bar 12 points after the words' column, and its figure right-set after it.
    fn with_meter_beside(line: Element, meter: Option<&Meter>, label: &str, column: f32, set: Set) -> Element {
        let Some(meter) = meter else { return line };
        // (Its bar centred on the capitals of the words' first line, as its mark is.)
        let bar = div().w(px(METER_BAR)).h(px(2.0 * style::paragraph_caps_middle(set.plain))).flex_shrink_0().flex().items_center().child(Self::meter_bar(label, &meter.figure, meter.fraction));
        let meter_el = div().flex().flex_row().items_start().gap(px(m::TIGHT)).flex_shrink_0().child(bar).child(figure_el(&meter.figure, column, set));
        div().flex().flex_row().items_start().gap(px(m::SPACING)).w_full().child(div().flex_1().min_w_0().child(line)).child(meter_el).into_element()
    }

    /// A meter's bar, 8 points high and as wide as it is laid out: the pin's neutral bar in
    /// every state (its item's mark says the state), read by agents as a `progress`
    /// block's bar, named by its item's words.
    pub(super) fn meter_bar(label: &str, figure: &str, fraction: f32) -> Element {
        Self::bar_canvas(label, figure, Some(fraction), None).w_full().h(px(8.0)).into_element()
    }
}

/// What begins the key of a fold this window keeps by its place: never an id, which can't
/// hold it.
pub(super) const LOCAL_FOLD: &str = "\u{1}fold ";

/// What the fold of the block at `path` is kept by in this window, where its host can't: a
/// list's with no id, and a list's or a section's in a grid's cell.
pub(super) fn local_fold(path: &[usize]) -> String {
    let at: Vec<String> = path.iter().map(usize::to_string).collect();
    format!("{LOCAL_FOLD}{}", at.join("."))
}

/// The path `key` is kept by, where it is of such a fold.
pub(super) fn local_path(key: &str) -> Option<Vec<usize>> {
    key.strip_prefix(LOCAL_FOLD)?.split('.').filter(|at| !at.is_empty()).map(|at| at.parse().ok()).collect()
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use olo_armada_proto::Request;
    use olo_kit::{WindowOptions, point, px};
    use serde_json::Value;

    use super::super::tests::{ask, conn_to, host_dir, named, on_pins, pin, pins_host, until_nodes};

    /// A list that folds itself: its first items and a latch reading “Show 22 More”, folded at
    /// first, each meter read by agents as a bar named by its item's words; its latch opens
    /// the rest, and its fold goes to a host that keeps a list's fold, by the list's id,
    /// and stays in the window with a host older than that, which would refuse the id.
    /// Faults caught: every item shown past `show`, a meter agents can't read, a list's
    /// fold sent to a host that refuses it, or not kept by one that keeps it.
    #[test]
    fn a_lists_rest_folds_under_its_latch_kept_where_its_host_keeps_it() {
        let _lint = olo_kit::lint::Lint::new();
        let dir = host_dir("pin-list-fold");
        let sock = dir.join("d.sock");
        let (asked, _) = pins_host(&sock, Vec::new(), 0);
        let conn = conn_to(&sock);
        let mut items: Vec<Value> = (1..=25).map(|i| serde_json::json!({ "text": format!("Queued {i}"), "mark": "todo" })).collect();
        items[0] = serde_json::json!({ "text": "Disk on build-3", "value": 12, "max": 120 });
        let view = serde_json::json!({ "type": "list", "id": "queue", "show": 3, "items": items });
        let window = olo_kit::open_window(WindowOptions::new("Olo Agent Armada", 1060.0, 760.0), move |cx| {
            let mut app = on_pins(vec![pin("queue", "Queue", false, view, Value::Null, 1)], Some(conn), cx);
            app.status = Some(olo_armada_proto::DaemonStatus { pins: olo_armada_proto::PINS_LIST_FOLDS, ..crate::projects::test_host::status(true) });
            app
        });
        let nodes = until_nodes(&window, "the list drawn folded", |nodes| named(nodes, "DisclosureTriangle", "Show 22 More").len() == 1);
        let meter = named(&nodes, "ProgressBar", "Disk on build-3");
        assert_eq!(meter.first().and_then(|m| m.value.as_deref()), Some("12 of 120"), "the meter as agents read it");
        assert!(named(&nodes, "Label", "Queued 3").len() == 1 && named(&nodes, "Label", "Queued 4").is_empty(), "the items past show");
        let folds = |within: Duration| -> Vec<(Vec<String>, Option<bool>)> {
            let until = std::time::Instant::now() + within;
            let mut said = Vec::new();
            while let Some(left) = until.checked_duration_since(std::time::Instant::now()) {
                match asked.recv_timeout(left) {
                    Ok(Request::PinFold { ids, fold, .. }) => said.push((ids, fold)),
                    Ok(_) => {}
                    Err(_) => break,
                }
            }
            said
        };
        let press_latch = |nodes: &[olo_kit_base::commands::UiNode]| {
            let latch = named(nodes, "DisclosureTriangle", "Show 22 More")[0];
            let at = point(px(latch.x + latch.width / 2.0), px(latch.y + latch.height / 2.0));
            ask(&window, move |_, cx| cx.headless_click(at));
        };
        press_latch(&nodes);
        until_nodes(&window, "the rest shown", |nodes| named(nodes, "Label", "Queued 25").len() == 1 && named(nodes, "DisclosureTriangle", "Show Fewer").len() == 1);
        assert_eq!(folds(Duration::from_secs(1)), [(vec!["queue".to_owned()], Some(false))], "the fold sent by the list's id");

        // (A host that keeps a section's fold and not a list's: the window's own, folded at
        // first, opened by the latch, and nothing sent.)
        ask(&window, |app, cx| {
            app.status.as_mut().unwrap().pins = olo_armada_proto::PINS_SECTION_FOLDS;
            cx.invalidate();
        });
        let nodes = until_nodes(&window, "folded in the window", |nodes| named(nodes, "Label", "Queued 25").is_empty() && named(nodes, "DisclosureTriangle", "Show 22 More").len() == 1);
        press_latch(&nodes);
        until_nodes(&window, "opened in the window", |nodes| named(nodes, "Label", "Queued 25").len() == 1);
        assert!(folds(Duration::from_millis(500)).is_empty(), "a list's fold sent to a host that keeps none");
        window.close();
    }
}
