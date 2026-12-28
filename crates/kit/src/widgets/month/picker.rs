//! A month for choosing a single date. Moving the cursor leaves the
//! selected day alone until Enter, Space or a click.

use std::{cell::Cell, ops::RangeInclusive, rc::Rc};

use olo_interface::{
    Bounds, Corner, Cx, Element, FocusHandle, InteractiveElement as _, IntoElement as _, KeyDownEvent, LocalWindow, ParentElement as _, Pixels, SharedString, Styled as _, View, WindowCx, WindowId,
    WindowKind, WindowSpec, canvas, div, px, with_window_on,
};
use olo_kit_base::metrics as m;

use super::{COMPACT_HEIGHT, Day, MONTHS, MonthGrid, WIDTH, turned, week_start};
use crate::{menu, theme, words};

impl Day {
    /// Calendar date in year-month-day order, independent of the language.
    pub fn iso(self) -> String {
        self.date_in(super::DateOrder::YearMonthDay, false, true)
    }

    /// A four-digit year, a two-digit month and a two-digit day.
    pub fn parse_iso(text: &str) -> Option<Day> {
        if text.len() != 10 || !text.bytes().enumerate().all(|(i, c)| if matches!(i, 4 | 7) { c == b'-' } else { c.is_ascii_digit() }) {
            return None;
        }
        let (year, month, day) = (text[..4].parse::<i32>().ok()?, text[5..7].parse::<u8>().ok()?, text[8..].parse::<u8>().ok()?);
        chrono::NaiveDate::from_ymd_opt(year, month.into(), day.into())?;
        Some(Day::new(year, month, day))
    }

    /// A date as the field shows it, an ISO date, or “24 Dec” with
    /// an optional year. The caller supplies the current local year.
    pub fn parse_entry(text: &str, year: i32) -> Option<Day> {
        let text = text.trim();
        if text.is_empty() || text.len() > 128 {
            return None;
        }
        if text.contains('-') {
            return Self::parse_iso(text);
        }
        if let Some(day) = Day::parse_date(text) {
            return Some(day);
        }
        let mut words = text.split_whitespace();
        let (first, second) = (words.next()?, words.next()?);
        let (number, month) = if first.as_bytes()[0].is_ascii_digit() { (first, second) } else { (second.strip_suffix(',').unwrap_or(second), first) };
        let digits = |s: &str| s.bytes().all(|c| c.is_ascii_digit());
        let year = match words.next() {
            None => year,
            Some(s) if s.len() == 4 && digits(s) && words.next().is_none() => s.parse().ok()?,
            _ => return None,
        };
        if number.len() > 2 || !digits(number) {
            return None;
        }
        let day = number.parse::<u8>().ok()?;
        let word = month.strip_suffix('.').unwrap_or(month).to_lowercase();
        let month = (1..=12).find(|&m| {
            let en = MONTHS[m as usize - 1];
            [en, &en[..3], crate::clock::month_name(m, true), crate::clock::month_name(m, false), crate::clock::month_in_date(m, false)].iter().any(|s| s.trim_end_matches('.').to_lowercase() == word)
        })?;
        chrono::NaiveDate::from_ymd_opt(year, month.into(), day.into())?;
        Some(Day::new(year, month, day))
    }
}

#[derive(Clone, Hash)]
pub(super) struct Details {
    pub(super) range: RangeInclusive<Day>,
    pub(super) cursor: Option<Day>,
    pub(super) unlabelled: bool,
    mark: SharedString,
}

impl Details {
    pub(super) fn can_turn(&self, first: Day, back: bool) -> bool {
        if back { *self.range.start() < first } else { (self.range.end().year, self.range.end().month) > (first.year, first.month) }
    }

    pub(super) fn status(&self, today: bool, marked: bool, enabled: bool) -> Option<SharedString> {
        if !today && !marked && enabled {
            return None;
        }
        let mut s = String::new();
        for word in [today.then_some(words::tr("Today")), marked.then_some(self.mark.as_ref()), (!enabled).then_some(words::tr("Unavailable"))].into_iter().flatten() {
            if !s.is_empty() {
                s.push_str(" · ");
            }
            s.push_str(word);
        }
        Some(s.into())
    }
}

/// A cursor move can change the month shown. Only Pick changes the date.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MonthAction {
    Browse(Day),
    Pick(Day),
    Cancel,
    /// Leave the month and move from its field in the window’s Tab order.
    Tab {
        back: bool,
    },
}

fn in_month(day: Day, year: i32, month: u8) -> Day {
    let (y, m) = turned(year, month, 1);
    Day::new(year, month, day.day.min(Day::new(y, m, 1).plus(-1).day))
}

fn key_action(day: Day, key: &str, start: u8, range: &RangeInclusive<Day>) -> Option<MonthAction> {
    let offset = i64::from((day.weekday() + 7 - start) % 7);
    let next = match key {
        "left" => day.plus(-1),
        "right" => day.plus(1),
        "up" => day.plus(-7),
        "down" => day.plus(7),
        "home" => day.plus(-offset),
        "end" => day.plus(6 - offset),
        "pageup" | "pagedown" => {
            let (y, m) = turned(day.year, day.month, if key == "pageup" { -1 } else { 1 });
            in_month(day, y, m)
        }
        "enter" | "space" => return Some(MonthAction::Pick(day)),
        "escape" => return Some(MonthAction::Cancel),
        _ => return None,
    };
    Some(MonthAction::Browse(next.clamp(*range.start(), *range.end())))
}

/// Show this month below a field or in its popup. Keep the cursor in
/// the field's owner so a layout change can reuse it.
#[derive(Clone, PartialEq, Eq)]
pub struct MonthPicker {
    pub name: SharedString,
    pub today: Day,
    pub selected: Option<Day>,
    pub cursor: Day,
    pub range: RangeInclusive<Day>,
    /// Days in ascending order, as in MonthGrid::marked.
    pub marks: Rc<[Day]>,
    pub mark: SharedString,
    pub enabled: bool,
    pub unlabelled: bool,
}

type Listener = Rc<dyn Fn(&MonthAction, &mut WindowCx)>;

impl MonthPicker {
    /// A full-height month. Give focus to the handle to enter it from a field.
    pub fn element(&self, focus: &FocusHandle, cx: &WindowCx, on_action: impl Fn(&MonthAction, &mut WindowCx) + 'static) -> Element {
        self.grid(false, focus, cx, Rc::new(on_action))
    }

    fn grid(&self, compact: bool, focus: &FocusHandle, cx: &WindowCx, action: Listener) -> Element {
        let enabled = self.enabled && !self.range.is_empty();
        let day = if enabled { self.cursor.clamp(*self.range.start(), *self.range.end()) } else { self.cursor };
        let mut grid = MonthGrid::new(self.name.clone(), day.year, day.month, self.today).marked(self.marks.clone()).compact(compact);
        if let Some(d) = self.selected {
            grid = grid.chosen(d, d);
        }
        grid.picker = Some(Details { range: self.range.clone(), cursor: (enabled && focus.is_focused(cx)).then_some(day), unlabelled: self.unlabelled, mark: self.mark.clone() });
        if !enabled {
            return grid.into_element();
        }

        let pick = action.clone();
        let turn = action.clone();
        let range = self.range.clone();
        let limits = range.clone();
        // Two key repeats can arrive before the next draw.
        let cursor = Cell::new(day);
        grid.on_pick(move |d, cx| pick(&MonthAction::Pick(*d), cx))
            .on_turn(move |&(y, m), cx| {
                let next = in_month(day, y, m).clamp(*limits.start(), *limits.end());
                turn(&MonthAction::Browse(next), cx);
            })
            .into_element()
            .track_focus(focus)
            .on_focus_changed(|_, cx| cx.invalidate_owner())
            .capture_key_down(move |event: &KeyDownEvent, cx| {
                let key = &event.keystroke;
                let mods = key.modifiers;
                if key.composing || mods.control || mods.alt || mods.platform || mods.function {
                    return;
                }
                if key.key == "tab" {
                    if event.is_held {
                        cx.stop_propagation();
                        return;
                    }
                    cx.capture_press(event);
                    action(&MonthAction::Tab { back: mods.shift }, cx);
                    return;
                }
                if mods.shift {
                    return;
                }
                let Some(change) = key_action(cursor.get(), &key.key, week_start(), &range) else { return };
                if matches!(change, MonthAction::Pick(_) | MonthAction::Cancel) {
                    // Leave the release with the owner of the first press.
                    // A new pick can send focus back to the field.
                    if event.is_held {
                        cx.stop_propagation();
                        return;
                    }
                    cx.capture_press(event);
                } else {
                    cx.stop_propagation();
                }
                if let MonthAction::Browse(next) = change
                    && cursor.replace(next) == next
                {
                    return;
                }
                action(&change, cx);
            })
    }

    fn title(&self) -> String {
        if self.unlabelled { String::new() } else { crate::tr!("Calendar for {}", self.name) }
    }

    /// A compact month attached to its owner's window. Open it in
    /// response to a keystroke or a click, when Wayland can grab focus.
    pub fn popup(self, cx: &mut WindowCx, anchor: Bounds<Pixels>, on_action: impl Fn(&MonthAction, &mut WindowCx) + 'static) -> Option<LocalWindow<MonthPopup>> {
        if !self.enabled || self.range.is_empty() {
            return None;
        }
        let parent = cx.window_id();
        let kind = WindowKind::Popup { parent, anchor, corner: Corner::BottomLeft, offset: Default::default() };
        let spec = WindowSpec { kind, ..WindowSpec::new(self.title(), WIDTH + 2. * m::TIGHT, COMPACT_HEIGHT + 2. * m::TIGHT) };
        let privacy = crate::agent::popup_privacy(cx);
        cx.open_window_here(spec, move |cx| {
            *cx.window_state::<crate::agent::Privacy>() = privacy;
            MonthPopup { picker: self, parent, focus: FocusHandle::new(), action: Rc::new(on_action) }
        })
    }
}

/// A popup month opened by MonthPicker::popup.
pub struct MonthPopup {
    picker: MonthPicker,
    parent: WindowId,
    focus: FocusHandle,
    action: Listener,
}

impl MonthPopup {
    /// Refresh a month still open when the field or its limits change.
    pub fn refresh(&mut self, picker: MonthPicker, cx: &mut Cx<Self>) {
        if !picker.enabled || picker.range.is_empty() {
            cx.close_window();
        } else if picker != self.picker {
            self.picker = picker;
            cx.invalidate();
        }
    }

    fn act(&mut self, action: &MonthAction, cx: &mut Cx<Self>) {
        if let MonthAction::Browse(day) = action {
            self.picker.cursor = *day;
            cx.invalidate();
        } else {
            cx.close_window();
        }
        if with_window_on(cx.looper(), self.parent, |cx| (self.action)(action, cx)).is_none() {
            cx.close_window();
        }
    }
}

impl View for MonthPopup {
    type Message = ();

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        cx.set_window_title(self.picker.title());
        self.focus.focus_if_none(cx);
        let month = self.picker.grid(true, &self.focus, cx, Rc::new(cx.listener(Self::act)));
        let frame = canvas(|g, b| {
            let p = theme::palette();
            menu::paint_frame(g, b, &p, menu::menu_ground(&p));
        })
        .paint_key(1)
        .absolute()
        .size_full();
        div().size_full().child(frame).child(div().p(px(m::TIGHT)).child(month))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_year_means_this_year() {
        let date = Day::new(2026, 12, 24);
        for entry in ["2026-12-24", "24 Dec 2026", "24 Dec", "Dec 24, 2026", "24 dEc.", "  24  December   "] {
            assert_eq!(Day::parse_entry(entry, 2026), Some(date), "{entry:?}");
        }
        assert_eq!(Day::parse_entry("1 Jan", 2026), Some(Day::new(2026, 1, 1)));
        assert_eq!(Day::parse_entry("29 Feb", 2028), Some(Day::new(2028, 2, 29)));
        for year in [53, 2026, 9909] {
            for month in 1..=12 {
                let d = Day::new(year, month, 4);
                for text in [d.date(true, true), d.date(false, true), d.iso(), format!("4 {}", d.month_name(true))] {
                    assert_eq!(Day::parse_entry(&text, year), Some(d), "{text:?}");
                }
            }
        }
    }

    #[test]
    fn invalid_dates_stay_invalid() {
        for input in ["", "   ", "2026-2-29", "2026-02-29", "2026-02-28T09:05", "2026-12-24!", "29 Feb", "29 Feb 2027", "31 Apr", "0 Dec", "Dec 00", "24 Dec 26", "24 Dec 2026 ago", "24 D", "24 Dec.."]
        {
            assert_eq!(Day::parse_entry(input, 2026), None, "{input:?}");
        }
    }

    #[test]
    fn browsing_uses_the_local_week_and_stops_at_the_limits() {
        use MonthAction::{Browse, Cancel, Pick};
        let first = Day::new(2027, 12, 30);
        let last = Day::new(2028, 3, 12);
        let keys = |d, k, start| key_action(d, k, start, &(first..=last)).unwrap();
        let day = Day::new(2028, 1, 5);
        for (key, target) in [("home", 3), ("end", 9), ("left", 4), ("right", 6), ("down", 12)] {
            assert_eq!(keys(day, key, 0), Browse(Day::new(2028, 1, target)));
        }
        assert_eq!(keys(day, "home", 6), Browse(Day::new(2028, 1, 2)));
        assert_eq!(keys(day, "end", 6), Browse(Day::new(2028, 1, 8)));
        assert_eq!(keys(day, "up", 6), Browse(first));
        assert_eq!(keys(first, "home", 0), Browse(first));
        assert_eq!(keys(last, "right", 0), Browse(last));
        assert_eq!(keys(last, "pagedown", 0), Browse(last));
        assert_eq!(keys(day, "enter", 6), Pick(day));
        assert_eq!(keys(day, "space", 6), Pick(day));
        assert_eq!(keys(day, "escape", 6), Cancel);
        assert_eq!(key_action(day, "tab", 0, &(first..=last)), None);
    }

    #[test]
    fn page_keys_keep_the_day_when_the_month_has_it() {
        use MonthAction::Browse;
        let range = Day::new(2026, 1, 1)..=Day::new(2029, 12, 31);
        for (year, last) in [(2026, 28), (2028, 29)] {
            let day = Day::new(year, 1, 31);
            assert_eq!(key_action(day, "pagedown", 0, &range), Some(Browse(Day::new(year, 2, last))));
            assert_eq!(key_action(Day::new(year, 3, 30), "pageup", 6, &range), Some(Browse(Day::new(year, 2, last))));
        }
        assert_eq!(key_action(Day::new(2027, 1, 12), "pageup", 0, &range), Some(Browse(Day::new(2026, 12, 12))));
    }

    #[test]
    fn month_arrows_skip_unavailable_months_and_marks_stay_readable() {
        let state = Details { range: Day::new(2027, 12, 31)..=Day::new(2028, 1, 1), cursor: None, unlabelled: false, mark: "Serviced".into() };
        let december = Day::new(2027, 12, 1);
        let january = Day::new(2028, 1, 1);
        assert!(!state.can_turn(december, true));
        assert!(state.can_turn(december, false));
        assert!(state.can_turn(january, true));
        assert!(!state.can_turn(january, false));
        assert_eq!(state.status(false, false, true), None);
        assert_eq!(state.status(false, true, true).unwrap().as_str(), "Serviced");
        let detail = state.status(true, true, false).unwrap();
        for value in ["Serviced", words::tr("Today"), words::tr("Unavailable")] {
            assert!(detail.contains(value), "{detail}");
        }
    }
}
