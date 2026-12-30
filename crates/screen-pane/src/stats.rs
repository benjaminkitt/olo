//! A screen's use as cards (the Stats tab): when it was started and last
//! used, how long it has run and been in use; its actions by kind and how
//! many failed; how busy it was minute by minute over the last hour of
//! use; and the programs run on it. From the history the pane already
//! follows, so it changes as the agent works.

use std::collections::VecDeque;
use std::rc::Rc;

use olo_kit::tr;
use olo_kit::{
    Bounds, Child, Element, FontWeight, IntoElement, ParentElement as _, ScrollHandle, SharedString, Styled as _, WindowCx, agent, canvas, div, metrics as m, point, px,
    style::{self, c},
    theme, when,
    widgets::{
        self, Graph, ScrollView, Series, StringView,
        dashboard::{self, Card, FACT_ROW, Facts, GAP},
    },
};

use crate::{
    history::{self, Action},
    pane::tab_placeholder,
    replay::{KINDS, Replay},
};

const MIN_CARD: f32 = 250.0;
const GRAPH_H: f32 = 96.0;
/// Round the cards in their well.
const OUTER_PAD: f32 = 12.0;

/// "14 min", "2 h 3 min", "45 s".
pub(crate) fn span(ms: u64) -> String {
    let s = ms / 1000;
    match s {
        0..60 => tr!("{} s", s),
        60..3600 => tr!("{} min", s / 60),
        _ => tr!("{} h {} min", s / 3600, s / 60 % 60),
    }
}

/// When `ms` was: the time today, else the day and time.
pub(crate) fn when(ms: u64, now: u64) -> String {
    when::date_and_time((ms / 1000) as i64, (now / 1000) as i64, when::twenty_four_hour())
}

/// "3 min ago", "just now": said again as it changes (`olo_kit::ago`), using
/// `now` so live windows schedule `holds_until` wakeups while unit tests stay
/// deterministic.
pub(crate) fn ago(ms: u64, now: u64) -> String {
    olo_kit::ago::age(std::time::Duration::from_millis(now.saturating_sub(ms)), ago_words)
}

/// An age as `ago` says it.
pub(crate) fn ago_words(age: std::time::Duration) -> String {
    match age.as_secs() {
        0..10 => tr!("just now").into(),
        s @ 10..60 => tr!("{} s ago", s),
        s => tr!("{} ago", span(s * 1000)),
    }
}

/// Empty/loading placeholder copy for the Stats tab (Agy-review R2 #3): matches
/// `Replay::body` so an unloaded history shows `"Reading the history…"` rather
/// than falsely claiming nothing has been done on the screen.
fn empty_message(loaded: bool, empty: bool, unavailable: Option<&str>) -> Option<String> {
    if !loaded {
        return Some(tr!("Reading the history…").to_owned());
    }
    if empty {
        return Some(unavailable.unwrap_or(tr!("Nothing has been done on this screen yet.")).to_owned());
    }
    None
}

/// The Stats tab for `replay`'s screen: its cards, two abreast when
/// `width` has room, scrolled with `scroll`.
pub(crate) fn view(replay: &Child<Replay>, running: bool, width: f32, compact: bool, scroll: &ScrollHandle, cx: &mut WindowCx) -> Element {
    let (key, st, (series, busiest), end, loaded, empty, unavailable) = replay.update(cx, |r, _| {
        let st = r.stats(running).clone();
        let now = history::now_ms();
        let end = if running { now } else { st.last_used.unwrap_or(now) };
        (r.id_key().to_owned(), st, per_minute(r.actions(), end), end, r.loaded(), r.actions().is_empty(), r.unavailable().map(str::to_owned))
    });
    if let Some(message) = empty_message(loaded, empty, unavailable.as_deref()) {
        return tab_placeholder(message, None, "agent-screens", compact, scroll);
    }
    let p = theme::palette();
    let now = history::now_ms();
    let inner = width - 2.0 * OUTER_PAD;
    let columns = if inner >= 2.0 * MIN_CARD + GAP { 2 } else { 1 };
    let w = ((inner - GAP * (columns - 1) as f32) / columns as f32).floor();
    let total: usize = st.actions.values().sum();

    // Use.
    let mut facts: Vec<(SharedString, SharedString)> = Vec::new();
    if let Some(t) = st.started {
        facts.push((tr!("Started").into(), format!("{} ({})", when(t, now), ago(t, now)).into()));
    }
    if let Some(t) = st.last_used {
        facts.push((tr!("Last used").into(), format!("{} ({})", when(t, now), ago(t, now)).into()));
    }
    facts.push((tr!("Ran for").into(), span(st.ran_ms).into()));
    facts.push((tr!("In use").into(), span(st.active_ms).into()));
    let caption = if running { tr!("Running now") } else { tr!("Stopped") };
    let use_card = Card::new(format!("stats-use-{key}"), "Time in Use").figure(span(st.active_ms)).caption(caption).child(Facts::new(facts));

    // Actions by kind.
    let kinds: Vec<(&str, usize)> = KINDS.iter().map(|(_, label, ks)| (olo_kit::words::tr(label), ks.iter().map(|k| st.actions.get(*k).copied().unwrap_or(0)).sum())).filter(|(_, n)| *n > 0).collect();
    let failed = if st.failed == 0 { tr!("None failed").to_owned() } else { olo_kit::words::count(st.failed as u64, "1 failed", "{n} failed") };
    let actions_card = Card::new(format!("stats-actions-{key}"), "Actions").figure(style::thousands(total)).caption(failed).child(kind_bars(kinds));

    // How busy, minute by minute.
    let graph = actions_graph(&key, series, end, running);
    let activity_card =
        Card::new(format!("stats-activity-{key}"), tr!("Actions a Minute")).figure(tr!("{} at most", busiest)).caption(tr!("The last hour of use")).child(div().h(px(GRAPH_H)).child(graph));

    // Programs.
    let programs: Vec<(SharedString, SharedString)> =
        st.programs.iter().map(|(p, n)| (SharedString::from(p.clone()), SharedString::from(olo_kit::words::count(*n as u64, "once", "{n} times")))).collect();
    let mut programs_card = Card::new(format!("stats-programs-{key}"), "Programs").figure(st.programs.len().to_string()).caption(tr!("Run on it with “olo-screen run”"));
    programs_card = if programs.is_empty() {
        let ink = style::card_ink(&p);
        programs_card.child(StringView::new("None run.").height(FACT_ROW).color(ink.dim))
    } else {
        programs_card.child(Facts::new(programs))
    };

    let cards = vec![use_card, actions_card, activity_card, programs_card];
    // (Twelve points round the cards, the well's own inset.)
    let mut grid = div().flex().flex_col().gap(px(GAP)).p(px(OUTER_PAD));
    let mut cards = cards.into_iter().peekable();
    while cards.peek().is_some() {
        let mut row = div().flex().flex_row().gap(px(GAP));
        for card in cards.by_ref().take(columns) {
            row = row.child(div().w(px(w)).flex().flex_col().child(card));
        }
        grid = grid.child(row);
    }
    ScrollView::new(scroll).border(false).auto_hide(true).background(dashboard::gutter(&p)).child(grid).into_any_element()
}

fn actions_graph(key: &str, series: VecDeque<(f64, f64)>, end: u64, running: bool) -> Graph {
    let fmt = |v: f64| format!("{v:.0}");
    let lines = vec![Series::new(tr!("Actions"), c(theme::palette().keyboard_navigation), Rc::new(series)).fill(true)];
    let graph = Graph::new(format!("screen-activity-{key}"), lines, end as f64 / 1000.0).span(3600.0).grid(600.0).unit(fmt).smooth(false).plain();
    if running { graph } else { graph.readout_time(|seconds| when((seconds * 1000.0) as u64, history::now_ms())) }
}

/// Each kind of action: its name, a bar as long as its share of the
/// most, and how many.
fn kind_bars(kinds: Vec<(&'static str, usize)>) -> impl IntoElement {
    let h = kinds.len().max(1) as f32 * FACT_ROW;
    canvas(move |g, r| {
        let p = theme::palette();
        let ink = style::card_ink(&p);
        let font = style::ui_font(FontWeight::NORMAL);
        let most = kinds.iter().map(|(_, n)| *n).max().unwrap_or(1).max(1);
        let label_w = kinds.iter().map(|(l, _)| style::text_width_app(l, style::PLAIN_SIZE, &font)).fold(0.0, f32::max).ceil() + m::SPACING;
        let count_w = kinds.iter().map(|(_, n)| style::text_width_app(&n.to_string(), style::PLAIN_SIZE, &font)).fold(0.0, f32::max).ceil() + m::SPACING;
        for (i, (label, n)) in kinds.iter().enumerate() {
            let mid = r.top() + px(i as f32 * FACT_ROW + FACT_ROW / 2.0);
            let l = style::label(g, r.left(), mid, style::Align::Left, *label, style::PLAIN_SIZE, font.clone(), ink.dim);
            let v = style::label(g, r.right(), mid, style::Align::Right, n.to_string(), style::PLAIN_SIZE, font.clone(), ink.text);
            agent::record(g, agent::Node { value: Some(n.to_string().into()), ..agent::Node::label(*label, l.union(&v)) });
            let bar = Bounds::from_corners(point(r.left() + px(label_w), mid - px(4.0)), point(r.right() - px(count_w), mid + px(4.0)));
            if bar.size.width > px(8.0) {
                widgets::level_bar(g, style::snap(g, bar), *n as f32 / most as f32, Some(c(p.keyboard_navigation)), &p);
            }
        }
    })
    .w_full()
    .h(px(h))
    .flex_shrink_0()
}

/// Actions begun each minute over the hour up to `end` (ms), as a graph's
/// samples (seconds, count), and the most in a minute.
fn per_minute(actions: &[Action], end: u64) -> (VecDeque<(f64, f64)>, usize) {
    let end_min = end / 60_000;
    let first = end_min.saturating_sub(59);
    let mut counts = [0usize; 60];
    for a in actions.iter().rev().filter(|a| !a.is_oversized()).take_while(|a| a.at / 60_000 >= first) {
        let m = a.at / 60_000;
        if m <= end_min {
            counts[(m - first) as usize] += 1;
        }
    }
    let samples = counts.iter().enumerate().map(|(i, n)| (((first + i as u64) * 60) as f64, *n as f64)).collect();
    (samples, counts.iter().copied().max().unwrap_or(0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hovering_a_stopped_screens_last_hour_shows_when_the_action_happened() {
        use olo_kit::{Cx, Modifiers, View, WindowOptions, lint, review};

        if crate::private_test_process(concat!(module_path!(), "::hovering_a_stopped_screens_last_hour_shows_when_the_action_happened"), "stats-") {
            return;
        }
        struct Chart {
            end: u64,
            running: bool,
        }
        impl View for Chart {
            type Message = ();
            fn body(&mut self, _: &mut Cx<Self>) -> Element {
                let click = Action { at: self.end - 1_800_000, kind: "click".into(), ..Default::default() };
                let (series, _) = per_minute(&[click], self.end);
                actions_graph("test", series, self.end, self.running).into_any_element()
            }
        }

        let _lint = lint::Lint::new();
        let now = history::now_ms();
        for (running, language, value) in [(true, "en", "Actions: 1"), (false, "en", "Actions: 1"), (false, "de", "Aktionen: 1")] {
            olo_kit::words::set(language);
            let end = if running { now } else { now - 2 * 86_400_000 };
            // Place the action in the middle of its minute as well as the graph.
            let end = end / 60_000 * 60_000 + 30_000;
            let window = olo_kit::open_window(WindowOptions::new("Stats", 360., GRAPH_H), move |_| Chart { end, running });
            let sent = lint::drawn(&window, |cx| {
                let at = cx.agent_nodes().into_iter().find(|n| n.role == "Figure").unwrap().bounds.center();
                cx.headless_move(at, None, Modifiers::default())
            });
            sent.recv_timeout(lint::DRAWN_GUARD).expect("pointer on the activity graph");
            let lines = lint::drawn(&window, review::drawn_lines);
            window.close();
            let label = if running { tr!("{} min ago", 30) } else { when(end - 1_800_000, now) };
            assert!(lines.iter().any(|(text, _, _)| text == value), "{lines:?}");
            assert!(lines.iter().any(|(text, _, _)| text == &label), "expected {label:?} in {lines:?}");
        }
    }

    #[test]
    fn counts_a_minute() {
        let a = |at: u64| Action { at, ms: 1, kind: "click".into(), args: vec![], result: None, error: None, ..Default::default() };
        let end = 100 * 60_000 + 30_000;
        let actions = vec![a(10 * 60_000), a(41 * 60_000), a(99 * 60_000 + 1), a(99 * 60_000 + 2), a(100 * 60_000)];
        let (samples, most) = per_minute(&actions, end);
        assert_eq!(samples.len(), 60);
        assert_eq!(most, 2);
        assert_eq!(samples[0], ((41 * 60) as f64, 1.0));
        assert_eq!(samples[58].1, 2.0);
        assert_eq!(samples[59].1, 1.0);
        assert_eq!(span(45_000), "45 s");
        assert_eq!(span(3_780_000), "1 h 3 min");

        // Empty history produces 60 zero samples.
        let (empty_samples, empty_most) = per_minute(&[], end);
        assert_eq!(empty_samples.len(), 60);
        assert_eq!(empty_most, 0);

        // Oversized placeholder (at == 0) in the middle must not truncate earlier actions.
        let oversized = Action { at: 0, ms: 0, kind: "oversized".into(), args: vec![], result: None, error: None, ..Default::default() };
        let with_oversized = vec![a(41 * 60_000), a(99 * 60_000 + 1), oversized, a(100 * 60_000)];
        let (ov_samples, ov_most) = per_minute(&with_oversized, end);
        assert_eq!(ov_most, 1);
        assert_eq!(ov_samples[0], ((41 * 60) as f64, 1.0));
        assert_eq!(ov_samples[58].1, 1.0);
        assert_eq!(ov_samples[59].1, 1.0);
    }

    #[test]
    fn when_formats_today_vs_earlier_day() {
        let now = 1_750_000_000_000u64;
        let today = when(now - 60_000, now);
        assert_eq!(today, when::time(((now - 60_000) / 1000) as i64, when::twenty_four_hour()));
        let earlier = when(now - 2 * 86_400_000, now);
        assert!(earlier.starts_with("Jun ") && earlier.contains(", "), "{earlier}");
    }

    #[test]
    fn agy_r2_f3_unloaded_stats_shows_reading_history_not_empty() {
        assert_eq!(empty_message(false, true, None).as_deref(), Some("Reading the history…"));
        assert_eq!(empty_message(true, true, None).as_deref(), Some("Nothing has been done on this screen yet."));
        assert_eq!(empty_message(true, true, Some("host unreachable")).as_deref(), Some("host unreachable"));
        assert_eq!(empty_message(true, false, None), None);
    }
}
