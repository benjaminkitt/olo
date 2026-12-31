//! The sections that are cards of graphs and facts: Overview, the
//! Supervisor's work, CPU, Memory, Disks, Network, GPU, Displays, Inputs,
//! Sensors, System and the Graphs of your choosing. (Processes is
//! processes.rs.)

use std::rc::Rc;

use crate::monitor::{self, Selection};
use olo_kit::parts::Part;
use olo_kit::words::{grouped_count as count, of_text, tr, tr_keyed};
use olo_kit::{
    Bounds, Cx, Element, FontWeight, Hsla, InteractiveElement as _, IntoElement as _, Menu, MouseButton, ParentElement as _, Pixels, SharedString, Styled as _, ViewRef, agent, canvas, div,
    files::format_size,
    menu, metrics as m, point, px,
    style::{self, c},
    theme, transparent_black,
    widgets::{
        Button, CheckBox, Column, ColumnListView, Graph, HEADER_HEIGHT, LegendItem, MenuField, SCROLL_BAR, ScrollView, Series, StringView, TextControl,
        charts::FACT_ROW,
        dashboard::{self, Card, Facts, GAP, meter},
        legend, legend_height, nice_ceiling,
    },
};
use olo_protocol::performance::{Lowered, PerformanceSettings};
use olo_system::process::Id;
use olo_theme::Palette;

use crate::{
    Access, Activity, Section,
    actions::Action,
    sample::{Group, Source, Unit},
};

mod lately;

/// A big graph's height in a card.
const GRAPH: f32 = 120.0;
/// A small one's (each core, each sensor).
const MINI_GRAPH: f32 = 44.0;
const MINI_MIN_WIDTH: f32 = 150.0;
/// The room for a column of names and their values when two lists go abreast.
const FACTS_LEAST: f32 = 260.0;
const OVERVIEW_CARD: f32 = 196.0;
const CONNECTIONS_HEIGHT: f32 = 320.0;

type Me = ViewRef<Activity>;

// A resource's usual ink. The sampler's keys stay the same in every language.
fn source_color(route: crate::Route, p: &Palette, source: &Source) -> olo_theme::Rgba {
    use olo_theme::Hue;

    if route == crate::Route::Standalone {
        return p.hue(source.color);
    }
    let slate = style::neutral_bar_rgba(p);
    let ink = match (source.group, source.key.as_str()) {
        (Group::Main, "cpu") | (Group::Pressure, "psi-cpu") => p.hue(Hue::Blue),
        (Group::Main, "memory") | (Group::Pressure, "psi-memory") => p.hue(Hue::Purple),
        (Group::Main, "net-rx") => p.hue(Hue::Teal),
        (Group::Main, "disk-read") | (Group::Pressure, "psi-io") => p.hue(Hue::Brown),
        (Group::Main, "battery") => p.hue(Hue::Green),
        (Group::Main, "cpu-user") => olo_theme::mix(slate, p.document_background, 0.35),
        (Group::Gpu, key) if key.ends_with("-busy") || key.ends_with("-render") => p.hue(Hue::Pink),
        (Group::Gpu, key) if key.ends_with("-memory") => p.hue(Hue::Purple),
        (Group::Gpu, key) if key.ends_with("-media") || key.ends_with("-encode") => slate,
        (Group::Gpu, key) if key.ends_with("-decode") => olo_theme::mix(slate, p.document_text, 0.5),
        (Group::Network, key) if key.ends_with(":rx") => p.hue(Hue::Teal),
        (Group::Disks, key) if key.ends_with(":read") => p.hue(Hue::Brown),
        (Group::Main, "cpu-system" | "cached" | "net-tx" | "battery-power") | (Group::Pressure, "psi-memory-full" | "psi-io-full") => slate,
        (Group::Network, key) if key.ends_with(":tx") => slate,
        // Network and disk rates also appear together on one graph.
        (Group::Main, "cpu-iowait" | "swap" | "disk-write") => olo_theme::mix(slate, p.document_text, 0.5),
        (Group::Disks, key) if key.ends_with(":write") => olo_theme::mix(slate, p.document_text, 0.5),
        _ => return p.hue(source.color),
    };
    olo_theme::readable(ink, style::card_paper(p).1, 3.0)
}

fn warning_ink(app: &Activity, p: &Palette) -> Hsla {
    if app.browser.is_some() { c(olo_theme::readable(p.warning, style::card_paper(p).1, 4.5)) } else { c(p.hue(olo_theme::Hue::Red)) }
}

/// A source's series for a graph: its name, colour and samples.
fn series(app: &Activity, p: &Palette, key: &str, fill: bool) -> Option<Series> {
    let i = app.source(key)?;
    let s = &app.sources[i];
    Some(Series::new(s.display_name(app.route), c(source_color(app.route, p, s)), app.history[i].clone()).fill(fill))
}

fn value(app: &Activity, key: &str) -> String {
    let unit = app.source(key).map(|i| app.sources[i].unit);
    match (app.latest(key), unit) {
        (Some(v), Some(u)) => u.format(v),
        _ => "–".into(),
    }
}

fn legend_items(app: &Activity, p: &Palette, keys: &[&str], names: &[&str]) -> Vec<LegendItem> {
    keys.iter()
        .zip(names)
        .filter_map(|(k, n)| {
            let i = app.source(k)?;
            Some(LegendItem { color: c(source_color(app.route, p, &app.sources[i])), name: SharedString::from(n.to_string()), value: value(app, k).into() })
        })
        .collect()
}

/// A figure with no line on the graph: no swatch.
fn figure(name: &'static str, value: impl Into<SharedString>) -> LegendItem {
    LegendItem { color: transparent_black(), name: tr(name).into(), value: value.into() }
}

/// A graph of `keys` (the first filled, its unit the graph's), scaled
/// to `max` or what it shows, `h` tall; a click looks back to then
/// (`drill`: the app to tell).
fn graph(app: &Activity, drill: Option<&Me>, keys: &[&str], max: Option<f64>, h: f32, _: &Cx<Activity>) -> Element {
    let p = theme::palette();
    let lines = keys.iter().enumerate().filter_map(|(i, k)| series(app, &p, k, i == 0)).collect();
    plot(app, drill, keys, max, h, lines)
}

fn plot(app: &Activity, drill: Option<&Me>, keys: &[&str], max: Option<f64>, h: f32, lines: Vec<Series>) -> Element {
    let unit = keys.first().and_then(|k| app.source(k)).map_or(Unit::Percent, |i| app.sources[i].unit);
    let id = SharedString::from(format!("activity-{}", keys.join(",")));
    let mut g = Graph::live(id, lines, app.graph_clock()).span(app.settings.span as f64).grid(grid_for(app.settings.span)).unit(move |v| unit.format(v)).smooth(app.settings.smooth).plain();
    if let Some(m) = max {
        g = g.max(m);
    }
    if let Some(me) = drill {
        let me = *me;
        g = g.on_click(move |t, cx| {
            let t = *t;
            me.update(cx, move |a, cx| {
                a.drill = Some(t);
                cx.invalidate();
            })
        });
    }
    div().h(px(h)).flex_shrink_0().child(g).into_any_element()
}

/// Time lines: every 10 s over a minute, a minute over 5, 5 over 30.
fn grid_for(span: u32) -> f64 {
    match span {
        0..=60 => 10.0,
        61..=300 => 60.0,
        301..=900 => 180.0,
        _ => 300.0,
    }
}

/// A legend of `items`, as wide as `width`.
fn legend_el(items: Vec<LegendItem>, width: f32, _: &Cx<Activity>) -> Element {
    let h = legend_height(width, &items);
    legend_row(items, h)
}

fn legend_row(items: Vec<LegendItem>, h: f32) -> Element {
    canvas(move |g, b| legend(g, b, &items)).w_full().h(px(h)).flex_shrink_0().into_any_element()
}

/// A bar of parts of a whole (`dashboard::meter`), `h` tall.
fn meter_el(parts: Vec<(Hsla, f64)>, total: f64, h: f32) -> Element {
    canvas(move |g, b| meter(g, b, &parts, total)).w_full().h(px(h)).flex_shrink_0().into_any_element()
}

/// Keep the kit's compact facts where every value fits. Longer accounts
/// (a display's pacing, the supervisor's log) wrap in the value column.
fn facts(rows: Vec<(String, String)>, width: f32) -> Element {
    let rows: Vec<_> = rows.into_iter().map(|(name, value)| (olo_kit::words::of(name), SharedString::from(value))).collect();
    let divider = dashboard::facts_label_width(rows.iter().map(|(label, _)| label.as_ref()));
    let font = style::ui_font(FontWeight::NORMAL);
    if rows.iter().all(|(_, v)| divider + f32::from(style::text_width(v.clone(), style::PLAIN_SIZE, font.clone())).ceil() <= width) {
        return Facts::new(rows).into_any_element();
    }
    let ink = style::card_ink(&theme::palette());
    let label_w = (divider - m::LABEL_GAP).min(width / 2.0);
    div()
        .flex()
        .flex_col()
        .children(rows.into_iter().map(|(label, value)| {
            div()
                .agent("Label", label.clone())
                .agent_value(value.clone())
                .flex()
                .flex_row()
                .min_h(px(FACT_ROW))
                .gap(px(m::LABEL_GAP))
                .child(div().w(px(label_w)).flex_shrink_0().child(para(label, ink.dim)))
                .child(div().flex_1().min_w_0().child(para(value, ink.text)))
        }))
        .into_any_element()
}

/// Facts in two columns where both fit, read down the first then the second.
fn facts_two(mut rows: Vec<(String, String)>, width: f32) -> Element {
    let widths = columns(width, rows.len(), FACTS_LEAST, 2);
    if widths.len() == 1 {
        return facts(rows, width);
    }
    let right = rows.split_off(rows.len().div_ceil(2));
    flow(vec![facts(rows, widths[0]), facts(right, widths[1])], width, FACTS_LEAST, 2)
}

/// A caption wider than its card continues underneath the heading.
trait CardCaption {
    fn caption_within(self, text: impl Into<SharedString>, width: f32) -> Self;
}

impl CardCaption for Card {
    fn caption_within(self, text: impl Into<SharedString>, width: f32) -> Self {
        let text = olo_kit::words::of(text);
        if f32::from(style::text_width(text.clone(), style::SMALL_SIZE, style::ui_font(FontWeight::NORMAL))).ceil() <= width {
            self.caption(text)
        } else {
            self.child(StringView::new(text).small(true).wrap(true).color(style::card_ink(&theme::palette()).dim)).child(div().h(px(m::TIGHT)))
        }
    }
}

/// A device or process can have a long name. If the heading would cut it
/// short, use the kind of item as the heading and put its name in the caption.
fn named_card(id: String, name: String, kind: &'static str, figure: Option<String>, caption: impl Into<SharedString>, inner: f32) -> Card {
    let font = style::ui_font(FontWeight::BOLD);
    let name = SharedString::from(name);
    let figure = figure.map(SharedString::from);
    let figure_w = figure.as_ref().map_or(0.0, |f| f32::from(style::text_width(f.clone(), dashboard::FIGURE_SIZE, font.clone())) + m::SPACING);
    let caption = olo_kit::words::of(caption);
    let (title, caption) =
        if f32::from(style::text_width(name.clone(), style::PLAIN_SIZE, font)).ceil() + figure_w <= inner { (name, caption) } else { (kind.into(), format!("{name} · {caption}").into()) };
    let card = Card::new(id, title).caption_within(caption, inner);
    if let Some(f) = figure { card.figure(f) } else { card }
}

/// Text wrapped to the card, quiet or not.
fn para(text: impl Into<SharedString>, color: Hsla) -> Element {
    StringView::new(text).wrap(true).color(color).into_any_element()
}

/// A small graph with its name and value over it (a core, a sensor).
fn mini(app: &Activity, key: &str, label: String, max: Option<f64>, cx: &Cx<Activity>) -> Element {
    if app.source(key).is_none() {
        return div().into_any_element();
    }
    let v = value(app, key);
    let ink = style::card_ink(&theme::palette());
    let head = div()
        .flex()
        .flex_row()
        .gap(px(m::SPACING))
        .agent("Label", label.clone())
        .agent_value(v.clone())
        .child(div().flex_1().min_w_0().child(StringView::new(label).small(true).wrap(true).color(ink.dim)))
        .child(StringView::new(v).small(true).height(m::LABEL_ROW).color(ink.text));
    div().flex().flex_col().pb(px(4.0)).child(head).child(graph(app, None, &[key], max, MINI_GRAPH, cx)).into_any_element()
}

/// How many columns of at least `min` go in `width` (at most `max`), and
/// each one's width (the last takes what rounding left).
fn columns(width: f32, n: usize, min: f32, max: usize) -> Vec<f32> {
    let cols = dashboard::across(width, min, max).min(n.max(1));
    let w = ((width - GAP * (cols - 1) as f32) / cols as f32).floor();
    (0..cols).map(|i| if i == cols - 1 { width - w * (cols - 1) as f32 - GAP * (cols - 1) as f32 } else { w }).collect()
}

/// `items` in rows of as many columns as fit, cells in a row as tall as
/// the tallest.
fn flow(items: Vec<Element>, width: f32, min: f32, max: usize) -> Element {
    let widths = columns(width, items.len(), min, max);
    let mut out = div().flex().flex_col().gap(px(GAP));
    let mut items = items.into_iter().peekable();
    while items.peek().is_some() {
        let mut row = div().flex().flex_row().gap(px(GAP));
        for (w, item) in widths.iter().zip(items.by_ref()) {
            row = row.child(div().w(px(*w)).flex_shrink_0().flex().flex_col().child(item));
        }
        out = out.child(row);
    }
    out.into_any_element()
}

/// Small graphs in a grid across `width`.
fn mini_grid(cells: Vec<Element>, width: f32) -> Element {
    flow(cells, width, MINI_MIN_WIDTH, 8)
}

fn clock(secs: f64) -> String {
    let t = olo_kit::clock::local(secs as i64);
    olo_kit::clock::time(t.hour as u32, t.minute as u32, Some(t.second as u32), olo_kit::clock::twenty_four_hour())
}

/// How long `secs` is, for people ("3 days, 4 hours").
pub fn duration(secs: f64) -> String {
    let s = secs.max(0.0) as u64;
    let (d, h, mi) = (s / 86400, s % 86400 / 3600, s % 3600 / 60);
    match (d, h, mi) {
        (0, 0, 0) => count(s, "1 second", "{n} seconds"),
        (0, 0, m) => count(m, "1 minute", "{n} minutes"),
        (0, h, m) => olo_kit::tr!("{}, {}", count(h, "1 hour", "{n} hours"), count(m, "1 minute", "{n} minutes")),
        (d, h, _) => olo_kit::tr!("{}, {}", count(d, "1 day", "{n} days"), count(h, "1 hour", "{n} hours")),
    }
}

/// Wall-clock seconds for a sample time `t` (the app's clock).
fn wall(app: &Activity, t: f64) -> f64 {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64());
    now - (app.t() - t)
}

pub(super) fn pressure(values: [f64; 3]) -> String {
    values.map(|v| Unit::Percent.format(v)).join(", ")
}

fn ghz(mhz: f64) -> String {
    if mhz >= 1000.0 { olo_kit::tr!("{} GHz", style::fixed(mhz / 1000.0, 2)) } else { Unit::Megahertz.format(mhz) }
}

/// The sidebar's figure for a section.
pub fn sidebar_value(app: &Activity, s: Section) -> String {
    let rate = |a: &str, b: &str| app.latest(a).unwrap_or(0.0) + app.latest(b).unwrap_or(0.0);
    match s {
        Section::Processes if !app.processes.is_empty() => style::thousands(app.processes.len()),
        Section::Cpu => app.latest("cpu").map(|v| style::percent(v, 0)).unwrap_or_default(),
        Section::Memory => app.latest("memory").map(|v| format_size(v as u64)).unwrap_or_default(),
        Section::Disks => Unit::Rate.format(rate("disk-read", "disk-write")),
        Section::Network => Unit::Rate.format(rate("net-rx", "net-tx")),
        Section::Gpu => app.latest("gpu-busy").map(|v| style::percent(v, 0)).unwrap_or_default(),
        Section::Sensors => match app.latest("battery") {
            Some(b) => style::percent(b, 0),
            None => hottest(app).map(|(_, v)| Unit::Celsius.format(v)).unwrap_or_default(),
        },
        Section::Supervisor => match (app.supervisor.running, app.supervisor.findings.len()) {
            (false, _) => tr("Off").to_owned(),
            (true, 0) => tr("On").to_owned(),
            (true, n) => style::thousands(n),
        },
        // Dropped frames in the last minute, if any.
        Section::Displays => match app.displays.iter().map(|d| d.late_minute).sum::<u32>() {
            0 => String::new(),
            n => count(n as u64, "1 dropped", "{n} dropped"),
        },
        // The pointer's reports going missing, if they are.
        Section::Inputs => match app.pointer_health.gaps_minute {
            0 => String::new(),
            n => count(n as u64, "1 gap", "{n} gaps"),
        },
        // Of the suggestions shown, how many were taken.
        Section::Ai => match &app.model {
            Some(s) if s.offered > 0 => percent(s.accepted as f64 / s.offered as f64),
            _ if app.model_known && !app.model_on => tr("Off").to_owned(),
            _ => String::new(),
        },
        _ => String::new(),
    }
}

/// The hottest temperature sensor now.
fn hottest(app: &Activity) -> Option<(String, f64)> {
    app.sources
        .iter()
        .enumerate()
        .filter(|(_, s)| s.unit == Unit::Celsius)
        .filter_map(|(i, s)| app.history[i].back().map(|(_, v)| (s, *v)).filter(|(_, v)| v.is_finite()))
        .max_by(|a, b| a.1.total_cmp(&b.1))
        .map(|(s, v)| (s.display_name(app.route), v))
}

/// Section `s`, `width` wide: cards on the gutter, scrolling.
pub fn view(app: &mut Activity, page: Section, width: f32, chooser: bool, cx: &mut Cx<Activity>) -> Element {
    let tree = app.browser.as_ref().and_then(|b| b.tree.clone());
    if let Some(part) = tree.as_ref().and_then(|t| t.find("GraphCollection")) {
        return graphs(app, width, monitor::enabled(part, "editable"), cx);
    }
    if tree.is_none() && page == Section::Graphs {
        return graphs(app, width, true, cx);
    }
    let p = theme::palette();
    let area = (width - SCROLL_BAR - 2. * GAP).max(1.);
    let mut cards = Vec::new();
    if let Some(layout) = tree.as_ref() {
        for part in &layout.children {
            if let Some(section) = monitor::group(&part.kind) {
                cards.extend(group_cards(app, section, area, Selection(Some(part)), chooser, cx));
            }
        }
    } else {
        cards.extend(group_cards(app, page, area, Selection::default(), chooser, cx));
    }
    if cards.is_empty() {
        return olo_kit::widgets::EmptyState::new("Page unavailable").into_element();
    }
    let body = div().flex().flex_col().gap(px(GAP)).p(px(GAP)).children(cards);
    ScrollView::new(&app.scroll).border(false).background(dashboard::gutter(&p)).child(body).into_any_element()
}

fn group_cards(app: &Activity, section: Section, area: f32, selection: Selection, shares_height: bool, cx: &Cx<Activity>) -> Vec<Element> {
    let me = cx.view_ref();
    let inner = (area - 2.0 * m::CARD_INSET).max(1.);
    match section {
        Section::Overview => overview(app, &me, area, selection, shares_height, cx),
        Section::Cpu => cpu(app, &me, inner, cx, selection),
        Section::Memory => memory(app, area, inner, cx, selection),
        Section::Disks => disks(app, &me, inner, cx, selection),
        Section::Network => network(app, &me, inner, cx, selection),
        Section::Gpu => gpu(app, &me, area, inner, cx, selection),
        Section::Displays => displays(app, &me, inner, cx, selection),
        Section::Inputs => inputs(app, inner, cx, selection),
        Section::Ai => ai(app, inner, cx, selection),
        Section::Sensors => sensors(app, inner, cx, selection),
        Section::System => system(app, &me, inner, cx, selection),
        Section::Supervisor => supervisor(app, &me, inner, cx, selection),
        Section::Processes | Section::Graphs => Vec::new(),
    }
}

/// Consecutive cards above or below the process list share a scroll
/// well. Keep the list and its own scroll position independent.
pub(super) fn alongside_processes(app: &Activity, parts: &[&Part], width: f32, scroll: &olo_kit::ScrollHandle, cx: &Cx<Activity>) -> Option<Element> {
    let mut cards = Vec::new();
    let area = (width - SCROLL_BAR - 2. * GAP).max(1.);
    for &part in parts {
        if let Some(section) = monitor::group(&part.kind) {
            // The process list has its own share of this pane's height.
            cards.extend(group_cards(app, section, area, Selection(Some(part)), true, cx));
        }
    }
    if cards.is_empty() {
        return None;
    }
    let body = div().flex().flex_col().gap(px(GAP)).p(px(GAP)).children(cards);
    Some(div().flex_1().min_h_0().child(ScrollView::new(scroll).border(false).auto_hide(true).background(dashboard::gutter(&theme::palette())).child(body)).into_any_element())
}

// ---- Overview --------------------------------------------------------

pub(super) fn battery_status(status: &str) -> &str {
    match status {
        "Charging" => tr("Charging"),
        "Discharging" => tr("Discharging"),
        "Full" => tr("Full"),
        "Not charging" => tr("Not charging"),
        "Unknown" => tr("Unknown"),
        other => other,
    }
}

fn overview(app: &Activity, me: &Me, area: f32, selection: Selection, shares_height: bool, cx: &Cx<Activity>) -> Vec<Element> {
    let p = theme::palette();
    let sys = &app.system;
    let inner = (area - 2. * m::CARD_INSET).max(1.);
    let mut cards = Vec::new();
    let mut max_columns = 3;
    if let Some(part) = selection.0 {
        match part.kind.as_str() {
            "BusyProcesses" => {
                return vec![busiest(app, me, inner, part.number("rows").unwrap_or(6.) as usize)];
            }
            "ResourceValue" | "ResourceGraph" => {
                return reading(app, part, inner, cx).into_iter().collect();
            }
            "ReadingGrid" => max_columns = part.number("columns").unwrap_or(3.) as usize,
            _ => {}
        }
        let tiles = if part.kind == "ReadingGrid" { &part.children[..] } else { std::slice::from_ref(part) };
        for tile in tiles {
            if let Some(section) = Section::ALL.into_iter().find(|s| s.name() == tile.string("source")) {
                cards.push((section, Selection(Some(tile))));
            }
        }
    } else {
        cards.extend([Section::Cpu, Section::Memory, Section::Network, Section::Disks, Section::Gpu, Section::Sensors].map(|s| (s, Selection::default())));
    }
    cards.retain(|(section, _)| match section {
        Section::Gpu => app.source("gpu-busy").is_some(),
        Section::Sensors => app.source("battery").is_some() || hottest(app).is_some(),
        _ => true,
    });
    if cards.is_empty() {
        return Vec::new();
    }
    let widths = columns(area, cards.len(), crate::OVERVIEW_MIN_WIDTH, max_columns);
    // A short tile fits a sparkline below the CPU caption. Give the plot
    // the space saved when the section chooser or example label is absent.
    let viewport = cx.viewport_size();
    let mut graph_limit = MINI_GRAPH + (f32::from(viewport.height) - crate::MIN_HEIGHT).max(0.0);
    if !shares_height {
        graph_limit += m::CONTROL_HEIGHT + m::SPACING;
    }
    if !app.example_data() {
        graph_limit += m::LABEL_ROW;
    }
    let mut out = Vec::new();
    for (k, (s, tile)) in cards.iter().enumerate() {
        let card_inner = widths[k % widths.len()] - 2.0 * m::CARD_INSET;
        let mem_total = sys.memory.iter().find(|(k, _)| k == "MemTotal").map_or(0, |(_, v)| *v);
        let (title, figure_text, caption, keys, names, max): (&str, String, String, Vec<&str>, Vec<&str>, Option<f64>) = match s {
            Section::Cpu => (
                "CPU",
                value(app, "cpu"),
                olo_kit::tr!(
                    "{}{} · load {}",
                    count(sys.cores as u64, "1 core", "{n} cores"),
                    app.latest("cpu-freq").map(|f| format!(" · {}", ghz(f))).unwrap_or_default(),
                    Unit::Load.format(sys.load[0])
                ),
                vec!["cpu", "cpu-system", "cpu-iowait"],
                vec![tr("Busy"), tr("System"), tr("I/O wait")],
                Some(100.0),
            ),
            Section::Memory => (
                "Memory",
                value(app, "memory"),
                olo_kit::tr!("of {} · {} swap used", format_size(mem_total), value(app, "swap")),
                vec!["memory", "cached"],
                vec![tr("Used"), tr("Cached")],
                Some(mem_total as f64),
            ),
            Section::Network => (
                "Network",
                Unit::Rate.format(app.latest("net-rx").unwrap_or(0.0) + app.latest("net-tx").unwrap_or(0.0)),
                sys.interfaces.iter().filter(|i| i.up).map(|i| i.name.clone()).collect::<Vec<_>>().join(", "),
                vec!["net-rx", "net-tx"],
                vec![tr_keyed("Network In", "In"), tr_keyed("Network Out", "Out")],
                None,
            ),
            Section::Disks => (
                "Disks",
                Unit::Rate.format(app.latest("disk-read").unwrap_or(0.0) + app.latest("disk-write").unwrap_or(0.0)),
                sys.volumes.first().and_then(|v| Some(olo_kit::tr!("{} free on {}", format_size(v.free?), v.mount.split(", ").next().unwrap_or(&v.mount)))).unwrap_or_default(),
                vec!["disk-read", "disk-write"],
                vec![tr_keyed("Disk Read", "Read"), tr_keyed("Disk Written", "Written")],
                None,
            ),
            Section::Gpu => {
                // (The one the computer started on; the others in the GPU section.)
                let more = sys.gpus.len().saturating_sub(1);
                let first = sys.gpus.first().map(|g| format!("{} · {}", g.name, g.driver)).unwrap_or_default();
                ("GPU", value(app, "gpu-busy"), if more > 0 { olo_kit::tr!("{} · and {} more", first, more) } else { first }, vec!["gpu-busy"], vec![tr("Busy")], Some(100.0))
            }
            _ => match &sys.battery {
                Some(b) => ("Battery", value(app, "battery"), format!("{} · {}", battery_status(&b.status), Unit::Watts.format(b.watts.abs())), vec!["battery"], vec![tr("Charge")], Some(100.0)),
                None => {
                    let (name, v) = hottest(app).unwrap_or_default();
                    ("Temperature", Unit::Celsius.format(v), olo_kit::tr!("Hottest: {}", name), vec![], vec![], None)
                }
            },
        };
        let mut items = legend_items(app, &p, &keys, &names);
        if *s == Section::Gpu {
            items.extend(legend_items(app, &p, &["gpu-power"], &[tr_keyed("Electrical Power", "Power")]));
        }
        if *s == Section::Sensors && sys.battery.is_some() {
            items.extend(legend_items(app, &p, &["battery-power"], &[tr_keyed("Electrical Power", "Power")]));
        }
        let legend = tile.enabled("legend");
        let graph_on = tile.enabled("graph");
        let caption = if tile.enabled("caption") { caption } else { String::new() };
        let lh = if legend { legend_height(card_inner, &items) } else { 0. };
        let fixed = Card::height(if legend { lh + m::TIGHT } else { 0. }, !caption.is_empty());
        let graph_h = if graph_on { (OVERVIEW_CARD - fixed).clamp(20., graph_limit) } else { 0. };
        let go = *me;
        let section = *s;
        let mut card = Card::new(format!("overview-{title}"), title).figure(figure_text).caption_within(caption, card_inner);
        if tile.enabled("navigate") {
            card = card.on_click(move |_, cx| go.update(cx, move |a, cx| a.set_section(section, cx)))
        }
        if app.browser.is_some() {
            card = card.title_icon(if section == Section::Sensors && sys.battery.is_some() { "power" } else { section.icon() });
        }
        if graph_on && !keys.is_empty() {
            card = card.child(graph(app, Some(me), &keys, max, graph_h, cx));
        } else if graph_on && *s == Section::Sensors {
            // No battery: the hottest few sensors' graph.
            let mut temps: Vec<(usize, f64)> = app.sources.iter().enumerate().filter(|(_, s)| s.unit == Unit::Celsius).filter_map(|(i, _)| Some((i, app.history[i].back()?.1))).collect();
            temps.sort_by(|a, b| b.1.total_cmp(&a.1));
            let keys: Vec<&str> = temps.iter().take(3).map(|(i, _)| app.sources[*i].key.as_str()).collect();
            card = card.child(graph(app, None, &keys, None, graph_h, cx));
        }
        if legend {
            card = card.child(div().h(px(m::TIGHT))).child(legend_row(items, lh));
        }
        out.push(div().min_h(px(fixed + graph_h)).flex().flex_col().flex_grow().child(card).into_any_element());
    }
    let mut result = vec![flow(out, area, 250., max_columns)];
    if selection.0.is_none() {
        result.push(busiest(app, me, inner, 6))
    }
    result
}

pub(super) fn reading(app: &Activity, part: &Part, inner: f32, cx: &Cx<Activity>) -> Option<Element> {
    let key = format!("reading-{}", part.key);
    if part.kind == "ResourceValue" {
        let source = part.string("source");
        let metric = &app.sources[app.source(source)?];
        return Some(Card::new(key, metric.display_name(app.route)).figure(value(app, source)).into_any_element());
    }
    let keys: Vec<&str> = part.props.get("sources")?.as_array()?.iter().filter_map(|v| v.as_str()).filter(|k| app.source(k).is_some()).collect();
    let first = &app.sources[app.source(*keys.first()?)?];
    let (items, lines) = resource_lines(app, &theme::palette(), &keys, monitor::enabled(part, "legend"));
    let graph = plot(app, None, &keys, first.max, part.number("height").unwrap_or(GRAPH), lines);
    let mut card = Card::new(key, first.display_name(app.route)).figure(value(app, &first.key)).child(graph);
    if !items.is_empty() {
        card = card.child(div().h(px(m::TIGHT))).child(legend_el(items, inner, cx));
    }
    Some(card.into_any_element())
}

/// A process and its figure: (which, name, figure).
type Busy = (Id, String, String);

/// The busiest processes now, or at the moment chosen on a graph.
fn busiest(app: &Activity, me: &Me, inner: f32, rows: usize) -> Element {
    let moment = app.drill.and_then(|t| app.moments.iter().rev().find(|m| m.at <= t + 0.01).or(app.moments.front()));
    let (title, caption) = match moment {
        Some(m) => {
            let ago = app.t() - m.at;
            (olo_kit::tr!("At {}", clock(wall(app, m.at))), olo_kit::tr!("{} ago · click a graph for another moment", duration(ago)))
        }
        None => (olo_kit::words::tr("Busiest Now").to_owned(), olo_kit::words::tr("Click a graph to see what was busy then").to_owned()),
    };
    let (cpu, other, other_title): (Vec<Busy>, Vec<Busy>, &str) = match moment {
        Some(m) => (
            m.cpu.iter().take(rows).map(|(id, n, v)| (*id, n.clone(), style::percent(*v, 1))).collect(),
            m.disk.iter().take(rows).map(|(id, n, v)| (*id, n.clone(), Unit::Rate.format(*v))).collect(),
            "Disk",
        ),
        None => {
            let mut by_cpu: Vec<&crate::sample::Proc> = app.processes.iter().collect();
            by_cpu.sort_by(|a, b| b.cpu.total_cmp(&a.cpu));
            let mut by_mem: Vec<&crate::sample::Proc> = app.processes.iter().collect();
            by_mem.sort_by_key(|p| std::cmp::Reverse(p.memory));
            (
                by_cpu.iter().take(rows).map(|p| (p.id(), p.name.clone(), style::percent(p.cpu, 1))).collect(),
                by_mem.iter().take(rows).map(|p| (p.id(), p.name.clone(), format_size(p.memory))).collect(),
                "Memory",
            )
        }
    };
    let widths = columns(inner, 2, FACTS_LEAST, 2);
    let lists = flow(vec![process_rows(me, "CPU", cpu, widths[0]), process_rows(me, other_title, other, *widths.last().unwrap())], inner, FACTS_LEAST, 2);
    let card = Card::new("busiest", title).caption_within(caption, inner).child(lists);
    if moment.is_none() {
        return card.into_any_element();
    }
    // Now, at the head's right, back to the present.
    let now = *me;
    div()
        .relative()
        .flex()
        .flex_col()
        .child(card)
        .child(div().absolute().top(px(m::CARD_INSET - 2.0)).right(px(m::CARD_INSET)).child(Button::new("Now").on_click(move |_, cx| {
            now.update(cx, move |a, cx| {
                a.drill = None;
                cx.invalidate();
            })
        })))
        .into_any_element()
}

/// A small list of processes (name and a figure) under a quiet head,
/// each a way to it in Processes. Single-line rows are drawn as one,
/// each `FACT_ROW` from the last as facts are.
fn process_rows(me: &Me, key: &'static str, rows: Vec<Busy>, width: f32) -> Element {
    let head = olo_kit::words::of(key);
    let n = rows.len();
    let button = |id: Id| {
        let me = *me;
        olo_kit::control_canvas(|g, b, state| {
            if state.hovered {
                g.paint_quad(olo_kit::fill(style::snap(g, b), style::card_ink(&theme::palette()).hover).corner_radii(px(3.0)));
            }
        })
        .id(format!("busy-{key}-{}", id.pid))
        .paint_key(0)
        .on_mouse_down(MouseButton::Left, move |_, cx| me.update(cx, move |a, cx| a.run(&format!("select:{id}"), cx)))
        .absolute()
        .left(px(-4.0))
        .right(px(-4.0))
    };
    let font = style::ui_font(FontWeight::NORMAL);
    let fits = |(_, name, fig): &Busy| {
        let measure = |text: &str| f32::from(style::text_width(text.to_owned(), style::PLAIN_SIZE, font.clone())).ceil();
        measure(name) + m::SPACING + measure(fig) <= width
    };
    if !rows.iter().all(fits) {
        let ink = style::card_ink(&theme::palette());
        let mut list = div().flex().flex_col().child(StringView::new(head.clone()).small(true).height(FACT_ROW).color(ink.dim));
        for (id, name, fig) in rows {
            let fig_w = f32::from(style::text_width(fig.clone(), style::PLAIN_SIZE, font.clone())).ceil().min(width / 2.0);
            list = list.child(
                div()
                    .relative()
                    .flex()
                    .flex_row()
                    .items_start()
                    .gap(px(m::SPACING))
                    .min_h(px(FACT_ROW))
                    .child(button(id).top(px(0.0)).bottom(px(0.0)).agent("Button", name.clone()).agent_value(fig.clone()))
                    .child(div().flex_1().min_w_0().child(para(name, ink.text)))
                    .child(div().w(px(fig_w)).flex_shrink_0().child(para(fig, ink.text))),
            );
        }
        return list;
    }
    let row = |b: Bounds<Pixels>, i: usize| Bounds::from_corners(point(b.left(), b.top() + px((i + 1) as f32 * FACT_ROW)), point(b.right(), b.top() + px((i + 2) as f32 * FACT_ROW)));
    let mut out = div().relative().w_full().h(px((n + 1) as f32 * FACT_ROW)).flex_shrink_0();
    // Under each row, what lights it under the pointer and takes its
    // press (it alone is drawn again).
    for (i, (id, _, _)) in rows.iter().enumerate() {
        out = out.child(button(*id).top(px((i + 1) as f32 * FACT_ROW)).h(px(FACT_ROW)));
    }
    let key = style::key((&head, &rows));
    out.child(
        canvas(move |g, b| {
            let p = theme::palette();
            let ink = style::card_ink(&p);
            let font = style::ui_font(FontWeight::NORMAL);
            let h = style::label(g, b.left(), b.top() + px(FACT_ROW / 2.0), style::Align::Left, head.clone(), style::SMALL_SIZE, font.clone(), ink.dim);
            agent::record(g, agent::Node::label(head.clone(), h));
            for (i, (_, name, fig)) in rows.iter().enumerate() {
                let r = row(b, i);
                let mid = r.top() + px(FACT_ROW / 2.0);
                let f = style::label(g, r.right(), mid, style::Align::Right, fig.clone(), style::PLAIN_SIZE, font.clone(), ink.text);
                style::label_fit(g, r.left(), mid, style::Align::Left, name.clone(), style::PLAIN_SIZE, font.clone(), ink.text, (f.left() - px(m::SPACING) - r.left()).max(px(0.0)));
                agent::record(g, agent::Node { value: Some(fig.clone().into()), ..agent::Node::button(name.clone(), r) });
            }
        })
        .paint_key(key)
        .absolute()
        .inset_0(),
    )
    .into_any_element()
}

// ---- CPU -------------------------------------------------------------

fn cpu(app: &Activity, me: &Me, inner: f32, cx: &Cx<Activity>, selection: Selection) -> Vec<Element> {
    let p = theme::palette();
    let sys = &app.system;
    let mut out = Vec::new();
    if selection.wants("ProcessorUse") {
        // Everything.
        let keys = ["cpu", "cpu-user", "cpu-system", "cpu-iowait"];
        let items = legend_items(app, &p, &keys, &[tr("Busy"), tr("User"), tr("System"), tr("I/O wait")]);
        let caption = if sys.cpu_model.is_empty() { count(sys.cores as u64, "1 core", "{n} cores") } else { sys.cpu_model.clone() };
        out.push(
            Card::new("cpu", "CPU")
                .figure(value(app, "cpu"))
                .caption_within(caption, inner)
                .child(graph(app, Some(me), &keys, Some(100.0), GRAPH + 40.0, cx))
                .child(div().h(px(m::TIGHT)))
                .child(legend_el(items, inner, cx))
                .into_any_element(),
        );
    }
    if selection.wants("ProcessorCores") {
        // Each core.
        let cores: Vec<usize> = app.sources.iter().enumerate().filter(|(_, s)| s.group == Group::Cpus).map(|(i, _)| i).collect();
        let cells: Vec<Element> = cores
            .iter()
            .map(|&i| {
                let freq = app.latest(&app.sources[i].key.replace("cpu", "freq")).map(|f| format!(" · {}", ghz(f))).unwrap_or_default();
                mini(app, &app.sources[i].key, format!("{}{freq}", app.sources[i].display_name(app.route)), Some(100.0), cx)
            })
            .collect();
        out.push(Card::new("cores", "Cores").child(mini_grid(cells, inner)).into_any_element());
    }
    if selection.wants("ProcessorSpeeds") {
        // Clusters: frequencies and governors.
        if !sys.policies.is_empty() {
            let freq_keys: Vec<String> = sys.policies.iter().filter_map(|pol| pol.cores.iter().map(|c| format!("freq{c}")).find(|key| app.sources.iter().any(|s| s.key == *key))).collect();
            let fk: Vec<&str> = freq_keys.iter().map(String::as_str).collect();
            let names: Vec<String> = sys.policies.iter().map(cluster_name).collect();
            let nk: Vec<&str> = names.iter().map(String::as_str).collect();
            let items = legend_items(app, &p, &fk, &nk);
            let mut card = Card::new("frequencies", "Frequencies").caption_within("Each cluster’s cores change speed together; the governor decides how", inner);
            let field_w = 220.0f32.min(inner);
            for (k, pol) in sys.policies.iter().enumerate() {
                let label: SharedString = olo_kit::tr!("{}: {} to {}, now {}", names[k], ghz(pol.min), ghz(pol.max), ghz(pol.now)).into();
                let chosen = pol.governors.iter().position(|g| *g == pol.governor).unwrap_or(0);
                let options: Vec<SharedString> = pol.governors.iter().map(|g| SharedString::from(g.clone())).collect();
                let label_w = f32::from(style::text_width(label.clone(), style::PLAIN_SIZE, style::ui_font(FontWeight::NORMAL))).ceil();
                let mut row = if options.is_empty() || label_w + m::SPACING + field_w > inner {
                    div().flex().flex_col().items_start().gap(px(m::TIGHT)).child(para(label, style::card_ink(&p).text))
                } else {
                    div().flex().flex_row().items_center().justify_between().gap(px(m::SPACING)).child(StringView::new(label).color(style::card_ink(&p).text))
                }
                .mb(px(m::TIGHT));
                if !options.is_empty() {
                    let (policy, governors, act) = (pol.id, pol.governors.clone(), *me);
                    row = row.child(MenuField::new(SharedString::from(format!("governor-{}", pol.id)), options, chosen).label("Governor:").width(field_w).on_change(move |i, cx| {
                        let governor = governors[*i].clone();
                        act.update(cx, move |a, cx| a.act(Action::Governor { policy, governor }, cx));
                    }));
                }
                card = card.child(row);
            }
            card = card.child(div().h(px(m::TIGHT))).child(graph(app, None, &fk, None, GRAPH, cx)).child(div().h(px(m::TIGHT))).child(legend_el(items, inner, cx));
            out.push(card.into_any_element());
        }
    }
    if selection.wants("IdleStates") {
        // Idle states: how deeply the cores sleep when there's nothing to do.
        if !sys.idle_states.is_empty() {
            let busy = app.latest("cpu").unwrap_or(0.0);
            let mut rows: Vec<(String, String)> = vec![(tr("Running").into(), olo_kit::tr!("{}% of the time", style::decimal(busy)))];
            for st in &sys.idle_states {
                let what = if st.what.is_empty() { st.name.clone() } else { format!("{} ({})", st.name, st.what) };
                rows.push((what, olo_kit::tr!("{}% of the time, waking in {} µs", style::decimal(st.share), style::integer(st.latency_us))));
            }
            let hues = [olo_theme::Hue::Blue, olo_theme::Hue::Teal, olo_theme::Hue::Green, olo_theme::Hue::Purple, olo_theme::Hue::Gray];
            let mut parts = vec![(c(p.hue(hues[0])), busy)];
            parts.extend(sys.idle_states.iter().enumerate().map(|(i, st)| (c(p.hue(hues[(i + 1) % hues.len()])), st.share)));
            out.push(
                Card::new("idle", "Idle States")
                    .caption_within("Where the cores' time goes: the deeper a state, the less power and the slower to wake", inner)
                    .child(meter_el(parts, 100.0, 10.0))
                    .child(div().h(px(m::SPACING)))
                    .child(facts(rows, inner))
                    .into_any_element(),
            );
        }
    }
    if selection.wants("SystemLoad") {
        // Load.
        let rows: Vec<(String, String)> = vec![
            (olo_kit::words::tr("Load average").into(), olo_kit::tr!("{} (1, 5 and 15 minutes)", sys.load.map(|v| Unit::Load.format(v)).join(", "))),
            (tr("Processes").into(), value(app, "processes")),
            (tr("Threads").into(), value(app, "threads")),
            (olo_kit::words::tr("Context switches").into(), value(app, "switches")),
            (tr("Interrupts").into(), value(app, "interrupts")),
            (olo_kit::words::tr("Page faults").into(), value(app, "faults")),
        ];
        out.push(Card::new("load", "Load").child(facts_two(rows, inner)).child(div().h(px(m::SPACING))).child(graph(app, None, &["load"], None, GRAPH, cx)).into_any_element());
    }
    out
}

fn cluster_name(pol: &crate::sample::Policy) -> String {
    match (pol.cores.first(), pol.cores.last()) {
        (Some(a), Some(b)) if a != b => olo_kit::tr!("Cores {} to {}", a + 1, b + 1),
        (Some(a), _) => olo_kit::tr!("Core {}", a + 1),
        _ => olo_kit::tr!("Cluster {}", pol.id),
    }
}

// ---- Memory ----------------------------------------------------------

fn memory(app: &Activity, area: f32, inner: f32, cx: &Cx<Activity>, selection: Selection) -> Vec<Element> {
    let p = theme::palette();
    let sys = &app.system;
    let field = |k: &str| sys.memory.iter().find(|(n, _)| n == k).map_or(0, |(_, v)| *v);
    let total = field("MemTotal");
    let mut out = Vec::new();
    if selection.wants("MemoryUse") {
        let keys = ["memory", "cached", "swap"];
        let items = legend_items(app, &p, &keys, &[tr("Used"), tr("Cached"), tr("Swap")]);
        let caption = olo_kit::tr!("of {} · {} available", format_size(total), format_size(field("MemAvailable")));
        let used = app.latest("memory").unwrap_or(0.0);
        let cached = app.latest("cached").unwrap_or(0.0);
        let hue = |k: &str| app.source(k).map_or(olo_kit::opaque_grey(0.5, 1.0), |i| c(source_color(app.route, &p, &app.sources[i])));
        out.push(
            Card::new("memory", "Memory")
                .figure(value(app, "memory"))
                .caption_within(caption, inner)
                .child(graph(app, None, &keys, Some(total as f64), GRAPH + 40.0, cx))
                .child(div().h(px(m::SPACING)))
                .child(meter_el(vec![(hue("memory"), used), (hue("cached"), cached)], total as f64, 10.0))
                .child(div().h(px(m::TIGHT)))
                .child(legend_el(items, inner, cx))
                .into_any_element(),
        );
    }
    let paired = selection.0.is_none();
    let widths = columns(area, if paired { 2 } else { 1 }, 300., 2);
    let mut pair = Vec::new();
    if selection.wants("CompressedSwap") {
        let mut rows: Vec<(String, String)> = sys
            .zram
            .iter()
            .flat_map(|z| {
                let ratio = if z.compressed > 0 { z.original as f64 / z.compressed as f64 } else { 0.0 };
                [
                    (olo_kit::tr!("{} holds", z.name), olo_kit::tr!("{} of {}", format_size(z.original), format_size(z.disk_size))),
                    (olo_kit::words::tr("Compressed to").into(), format!("{} ({} : 1, {})", format_size(z.compressed), style::decimal(ratio), z.algorithm)),
                    (tr("Using").into(), olo_kit::tr!("{} of memory", format_size(z.used))),
                ]
            })
            .collect();
        if rows.is_empty() {
            rows.push((tr("Swap").into(), olo_kit::tr!("{} of {}", value(app, "swap"), format_size(field("SwapTotal")))));
        }
        let zcap = if sys.zram.is_empty() { "No compressed swap" } else { "Swap in memory, compressed" };
        let zram_inner = widths[0] - 2.0 * m::CARD_INSET;
        let zram = Card::new("zram", "Compressed Swap").caption_within(zcap, zram_inner).child(facts(rows, zram_inner)).into_any_element();
        pair.push(zram);
    }
    if selection.wants("MemoryPressure") {
        let prow: Vec<(String, String)> = sys
            .pressure
            .iter()
            .find(|p| p.resource == "memory")
            .map(|pr| {
                let mut v = vec![(olo_kit::words::tr("Some waiting").to_owned(), pressure(pr.some))];
                if let Some(f) = pr.full {
                    v.push((olo_kit::words::tr("All waiting").into(), pressure(f)));
                }
                v
            })
            .unwrap_or_default();
        let pressure_inner = widths.last().unwrap() - 2.0 * m::CARD_INSET;
        let pressure = Card::new("memory-pressure", "Memory Pressure")
            .caption_within("Time tasks waited for memory: 10 s, 1 min, 5 min", pressure_inner)
            .child(facts(prow, pressure_inner))
            .child(div().h(px(m::SPACING)))
            .child(graph(app, None, &["psi-memory", "psi-memory-full"], None, GRAPH * 0.6, cx))
            .into_any_element();
        pair.push(pressure);
    }
    if paired {
        out.push(flow(pair, area, 300., 2))
    } else {
        out.extend(pair)
    }

    if selection.wants("MemoryCounters") {
        // Every counter the kernel keeps.
        let all: Vec<(String, String)> = sys.memory.iter().map(|(k, v)| (k.clone(), if k.starts_with("HugePages_") { style::integer(*v) } else { format_size(*v) })).collect();
        out.push(Card::new("meminfo", "Every Counter").caption("/proc/meminfo").child(facts_two(all, inner)).into_any_element());
    }
    out
}

// ---- Disks -----------------------------------------------------------

fn disks(app: &Activity, me: &Me, inner: f32, cx: &Cx<Activity>, selection: Selection) -> Vec<Element> {
    let p = theme::palette();
    let sys = &app.system;
    let mut out = Vec::new();
    if selection.wants("DriveActivity") {
        for d in &sys.disks {
            let keys = [format!("disk:{}:read", d.name), format!("disk:{}:write", d.name), format!("disk:{}:busy", d.name)];
            let k: Vec<&str> = keys.iter().map(String::as_str).collect();
            let items = legend_items(app, &p, &k[..2], &[tr_keyed("Disk Read", "Read"), tr_keyed("Disk Written", "Written")]);
            // Keep the two plotted rates together. The other readings share
            // a value column even when the legend wraps in a narrow tile.
            let mut rows = vec![
                (tr("Busy").into(), value(app, &keys[2])),
                (tr("Requests").into(), Unit::PerSecond.format(d.iops)),
                (tr("Each takes").into(), olo_kit::tr!("{} ms", style::fixed(d.latency_ms, 2))),
            ];
            // Its own account of its health (NVMe), with full access.
            let ctrl = crate::smart::controller_of(&d.name);
            let health = ctrl.as_ref().and_then(|c| sys.health.iter().find(|(n, _)| n == c)).map(|(_, h)| h.clone());
            let hrows: Vec<(String, String)> = match &health {
                Some(Some(h)) => vec![
                    (tr("Health").into(), olo_kit::tr!("{}, {}% of its life used", tr(h.verdict()), h.used)),
                    (tr("Spare").into(), olo_kit::tr!("{}% left (warns under {}%)", h.spare, h.spare_threshold)),
                    (tr_keyed("Disk Written", "Written").into(), format_size(h.written_bytes.min(u64::MAX as u128) as u64)),
                    (tr_keyed("Disk Read", "Read").into(), format_size(h.read_bytes.min(u64::MAX as u128) as u64)),
                    (olo_kit::words::tr("Powered on").into(), olo_kit::tr!("{} hours, {} times", style::integer(h.power_on_hours), style::integer(h.power_cycles))),
                    (olo_kit::words::tr("Unsafe shutdowns").into(), style::integer(h.unsafe_shutdowns)),
                    (olo_kit::words::tr("Media errors").into(), style::integer(h.media_errors)),
                    (tr("Temperature").into(), Unit::Celsius.format(h.temperature)),
                ],
                Some(None) => vec![(tr("Health").into(), olo_kit::words::tr("Needs full access").into())],
                None => Vec::new(),
            };
            let kind = if d.rotational {
                tr("hard disk")
            } else if d.removable {
                tr("removable")
            } else {
                tr("solid-state")
            };
            let caption = format!("{} · {} {kind}", if d.model.is_empty() { tr("Disk") } else { &d.model }, format_size(d.size));
            let figure_text = Unit::Rate.format(app.latest(&keys[0]).unwrap_or(0.0) + app.latest(&keys[1]).unwrap_or(0.0));
            rows.extend(hrows);
            let card = named_card(format!("disk-{}", d.name), d.name.clone(), "Disk", Some(figure_text), caption, inner)
                .child(graph(app, Some(me), &k[..2], None, GRAPH, cx))
                .child(div().h(px(m::TIGHT)))
                .child(legend_el(items, inner, cx))
                .child(div().h(px(m::SPACING)))
                .child(facts_two(rows, inner));
            out.push(card.into_any_element());
        }
    }
    if selection.wants("VolumeSpace") {
        // Volumes.
        let mut volumes = Card::new("volumes", "Volumes");
        for v in &sys.volumes {
            let title: SharedString = if v.read_only { olo_kit::tr!("{} (read-only)", v.mount) } else { v.mount.clone() }.into();
            let detail: SharedString = match (v.size, v.free) {
                (Some(s), Some(f)) => olo_kit::tr!("{} free of {}", format_size(f), format_size(s)),
                _ => olo_kit::words::tr("On the network").into(),
            }
            .into();
            let sub: SharedString = format!("{} · {}", v.kind, v.device).into();
            let bar = match (v.size, v.free) {
                (Some(s), Some(f)) => {
                    let used = s.saturating_sub(f) as f64;
                    let hue = if used / s.max(1) as f64 > 0.9 { p.hue(olo_theme::Hue::Red) } else { p.hue(olo_theme::Hue::Blue) };
                    Some((vec![(c(hue), used)], s as f64))
                }
                _ => None,
            };
            let measure = |s: &SharedString, size, weight| f32::from(style::text_width(s.clone(), size, style::ui_font(weight))).ceil();
            if measure(&title, style::PLAIN_SIZE, FontWeight::BOLD) + m::SPACING + measure(&detail, style::PLAIN_SIZE, FontWeight::NORMAL) > inner
                || measure(&sub, style::SMALL_SIZE, FontWeight::NORMAL) > inner / 2.0
            {
                let ink = style::card_ink(&p);
                let row = div()
                    .flex()
                    .flex_col()
                    .pb(px(m::SPACING))
                    .agent("Label", title.clone())
                    .agent_value(detail.clone())
                    .child(StringView::new(title).wrap(true).bold(true).color(ink.text))
                    .child(para(detail, ink.text))
                    .child(StringView::new(sub).wrap(true).small(true).color(ink.dim));
                volumes = volumes.child(row.children(bar.map(|(parts, total)| div().pt(px(m::TIGHT)).child(meter_el(parts, total, 6.0)))));
                continue;
            }
            volumes = volumes.child(
                canvas(move |g, r| {
                    let p = theme::palette();
                    let ink = style::card_ink(&p);
                    let (plain, bold) = (style::ui_font(FontWeight::NORMAL), style::ui_font(FontWeight::BOLD));
                    let d = style::label(g, r.right(), r.top() + px(9.0), style::Align::Right, detail.clone(), style::PLAIN_SIZE, plain.clone(), ink.text);
                    let t = style::label_fit(g, r.left(), r.top() + px(9.0), style::Align::Left, title.clone(), style::PLAIN_SIZE, bold, ink.text, (d.left() - px(m::SPACING) - r.left()).max(px(0.0)));
                    let s = style::label_fit(g, r.left(), r.top() + px(24.0), style::Align::Left, sub.clone(), style::SMALL_SIZE, plain, ink.dim, r.size.width * 0.5);
                    agent::record(g, agent::Node { value: Some(detail.clone()), ..agent::Node::label(title.clone(), t) });
                    agent::record(g, agent::Node::label(sub.clone(), s));
                    if let Some((parts, total)) = &bar {
                        let b = olo_kit::Bounds::from_corners(olo_kit::point(r.left() + r.size.width * 0.5, r.top() + px(21.0)), olo_kit::point(r.right(), r.top() + px(27.0)));
                        meter(g, b, parts, *total);
                    }
                })
                .w_full()
                .h(px(40.0))
                .flex_shrink_0(),
            );
        }
        out.push(volumes.into_any_element());
    }
    if selection.wants("StoragePressure") {
        let items = legend_items(app, &p, &["psi-io", "psi-io-full"], &[tr("Some waiting"), tr("All waiting")]);
        out.push(
            Card::new("io-pressure", "I/O Pressure")
                .caption("Time tasks waited for disks")
                .child(graph(app, None, &["psi-io", "psi-io-full"], None, GRAPH * 0.7, cx))
                .child(div().h(px(m::TIGHT)))
                .child(legend_el(items, inner, cx))
                .into_any_element(),
        );
    }
    out
}

// ---- Network ---------------------------------------------------------

fn network(app: &Activity, me: &Me, inner: f32, cx: &Cx<Activity>, selection: Selection) -> Vec<Element> {
    let p = theme::palette();
    let mut out = Vec::new();
    if selection.wants("NetworkLinks") {
        for n in &app.system.interfaces {
            let keys = [format!("net:{}:rx", n.name), format!("net:{}:tx", n.name)];
            let k: Vec<&str> = keys.iter().map(String::as_str).collect();
            let mut items = legend_items(app, &p, &k, &[tr_keyed("Network In", "In"), tr_keyed("Network Out", "Out")]);
            items.push(figure("Total received", format_size(n.received)));
            items.push(figure("Total sent", format_size(n.sent)));
            if n.errors + n.drops > 0 {
                items.push(figure("Errors", style::integer(n.errors)));
                items.push(figure("Dropped", style::integer(n.drops)));
            }
            let mut cap = vec![if n.up { tr("Connected").to_owned() } else { olo_kit::words::tr("Not connected").to_owned() }];
            cap.extend(n.addresses.iter().filter(|a| !a.starts_with("fe80")).cloned());
            if !n.mac.is_empty() && n.mac != "00:00:00:00:00:00" {
                cap.push(n.mac.clone());
            }
            cap.push(format!("MTU {}", n.mtu));
            let figure_text = Unit::Rate.format(app.latest(&keys[0]).unwrap_or(0.0) + app.latest(&keys[1]).unwrap_or(0.0));
            out.push(
                named_card(format!("net-{}", n.name), n.name.clone(), "Network Interface", Some(figure_text), cap.join(" · "), inner)
                    .child(graph(app, Some(me), &k, None, GRAPH * 0.8, cx))
                    .child(div().h(px(m::TIGHT)))
                    .child(legend_el(items, inner, cx))
                    .into_any_element(),
            );
        }
    }
    if selection.wants("NetworkPrograms") {
        // Who uses it most (TCP's bytes, `netdiag`).
        let mut busy: Vec<&crate::sample::Proc> = app.processes.iter().filter(|pr| pr.sent.unwrap_or(0.0) + pr.received.unwrap_or(0.0) > 0.0).collect();
        busy.sort_by(|a, b| (b.sent.unwrap_or(0.0) + b.received.unwrap_or(0.0)).total_cmp(&(a.sent.unwrap_or(0.0) + a.received.unwrap_or(0.0))));
        let rows: Vec<Busy> = busy
            .iter()
            .take(8)
            .map(|pr| (pr.id(), format!("{} ({})", pr.name, pr.pid), olo_kit::tr!("{} in · {} out", Unit::Rate.format(pr.received.unwrap_or(0.0)), Unit::Rate.format(pr.sent.unwrap_or(0.0)))))
            .collect();
        let caption = if app.access == Access::Full { "TCP’s bytes, each second" } else { "TCP’s bytes, each second (other users' need full access)" };
        let mut card = Card::new("net-programs", "Programs Using the Network").caption_within(caption, inner);
        card =
            if rows.is_empty() { card.child(StringView::new("None just now").height(FACT_ROW).color(style::card_ink(&p).dim)) } else { card.child(process_rows(me, "Received and sent", rows, inner)) };
        out.push(card.into_any_element());
    }
    if selection.wants("NetworkConnections") {
        // Connections: who talks to whom.
        let full = app.access == Access::Full;
        let caption = if full { "Every program’s" } else { "Programs of other users show no name without full access" };
        let needle = olo_kit::search::Needle::new(app.connections_search.read(cx).text().trim());
        let mut rows: Vec<&crate::sample::Connection> =
            app.connections.iter().filter(|cn| needle.is_empty() || [cn.local.as_str(), &cn.remote, &cn.state, &cn.process, cn.proto.as_str()].iter().any(|f| needle.in_text(f))).collect();
        let (col, asc) = app.connections_list.state().sort.or(app.settings.connections_sort).unwrap_or((4, true));
        rows.sort_by(|a, b| {
            let o = match col {
                0 => a.proto.cmp(&b.proto),
                1 => a.local.cmp(&b.local),
                2 => a.remote.cmp(&b.remote),
                3 => a.state.cmp(&b.state),
                _ => a.process.to_lowercase().cmp(&b.process.to_lowercase()),
            };
            let o = o.then(a.local.cmp(&b.local));
            if asc { o } else { o.reverse() }
        });
        let cells: Rc<Vec<[String; 5]>> = Rc::new(
            rows.iter()
                .map(|cn| {
                    let prog = match cn.pid {
                        Some(pid) => format!("{} ({pid})", cn.process),
                        None => "—".into(),
                    };
                    // Not connected to anything (listening, or UDP unconnected).
                    let remote = if cn.remote.ends_with(":0") && (cn.remote.starts_with("0.0.0.0") || cn.remote.starts_with("[::]")) { "—".into() } else { cn.remote.clone() };
                    [cn.proto.clone(), cn.local.clone(), remote, cn.state.clone(), prog]
                })
                .collect(),
        );
        let pids: Vec<Option<i32>> = rows.iter().map(|cn| cn.pid).collect();
        let columns = vec![Column::new("Protocol", 64.0), Column::new("Local", 170.0), Column::new("Remote", 170.0), Column::new("State", 90.0), Column::new("Program", 150.0)];
        let list_cells = cells.clone();
        let (sorted, opened) = (*me, *me);
        let list = ColumnListView::new(cx, "activity-connections", &app.connections_list, columns, cells.len(), move |_: &Activity, cell, g| {
            if let Some(row) = list_cells.get(cell.row) {
                cell.text(g, row[cell.column].clone());
            }
        })
        .empty_text("No connections match.")
        .on_sort(move |_, cx| {
            sorted.update(cx, move |a, cx| {
                a.settings.connections_sort = a.connections_list.state().sort;
                a.store();
                cx.invalidate();
            })
        })
        .on_open(move |row, cx| {
            if let Some(Some(pid)) = pids.get(*row) {
                // (Its row has the number alone: the process this sample lists by it.)
                let command = format!("inspect:{pid}");
                opened.update(cx, move |a, cx| a.run(&command, cx));
            }
        });
        out.push(
            Card::new("connections", "Connections")
                .caption_within(caption, inner)
                .child(div().w(px(320.0f32.min(inner))).child(TextControl::new(cx, &app.connections_search).label("Search:")))
                .child(div().h(px(m::SPACING)))
                .child(div().h(px(CONNECTIONS_HEIGHT)).flex().flex_col().child(div().flex_1().min_h_0().flex().flex_col().child(list)))
                .into_any_element(),
        );
    }
    out
}

// ---- GPU -------------------------------------------------------------

fn gpu(app: &Activity, me: &Me, area: f32, inner: f32, cx: &Cx<Activity>, selection: Selection) -> Vec<Element> {
    let p = theme::palette();
    let sys = &app.system;
    let mut out = Vec::new();
    let clients = sys.gpu_clients.clone().unwrap_or_default();
    // Each GPU in turn, the one the computer started on first: how busy,
    // what it draws and holds, and who uses it.
    for (i, g) in sys.gpus.iter().enumerate() {
        let k = |what: &str| format!("{}-{what}", g.prefix);
        let (busy, media, jobs, power, memory, freq, temp) = (k("busy"), k("media"), k("jobs"), k("power"), k("memory"), k("freq"), k("temp"));
        if selection.wants("GraphicsLoad") {
            let (render, encode, decode) = (k("render"), k("encode"), k("decode"));
            // Its engines apart where it has several (the figure is the
            // busiest of them): Intel's render and media, NVIDIA's graphics,
            // encoder and decoder.
            let mut keys: Vec<&str> = vec![&busy];
            let mut names = vec![tr("Busy")];
            if app.source(&media).is_some() && app.source(&render).is_some() {
                keys = vec![&render, &media];
                names = vec![tr("Render"), tr("Media")];
            } else if app.source(&encode).is_some() {
                keys = vec![&render, &encode, &decode];
                names = vec![tr("Graphics"), tr("Encoder"), tr("Decoder")];
            }
            let mut items = legend_items(app, &p, &keys, &names);
            items.extend(legend_items(app, &p, &[&jobs], &[tr("Jobs")]));
            let caption = if g.unavailable {
                format!("{} · {}", olo_kit::tr!("{} driver", g.driver), tr("Unavailable"))
            } else if g.asleep {
                olo_kit::tr!("{} driver · asleep: nothing is using it", g.driver)
            } else {
                olo_kit::tr!("{} driver", g.driver)
            };
            out.push(
                named_card(format!("gpu-{i}"), g.name.clone(), "GPU", Some(value(app, &busy)), caption, inner)
                    .child(graph(app, if i == 0 { Some(me) } else { None }, &keys, Some(100.0), GRAPH + 40.0, cx))
                    .child(div().h(px(m::TIGHT)))
                    .child(legend_el(items, inner, cx))
                    .into_any_element(),
            );
        }
        if selection.wants("GraphicsReadings") {
            let mut pair = Vec::new();
            if selection.enabled("power") && app.source(&power).is_some() {
                pair.push(
                    Card::new(SharedString::from(power.clone()), tr_keyed("Electrical Power", "Power").to_owned())
                        .figure(value(app, &power))
                        .caption("What it draws")
                        .child(graph(app, None, &[&power], None, GRAPH * 0.8 + 16.0, cx))
                        .into_any_element(),
                );
            }
            if selection.enabled("memory")
                && let Some(index) = app.source(&memory)
            {
                let caption = if g.memory_limit > 0 { olo_kit::tr!("of {} it may use", format_size(g.memory_limit)) } else { String::new() };
                let mut card = Card::new(SharedString::from(memory.clone()), "Memory").figure(value(app, &memory)).caption(caption);
                if g.memory_limit > 0 {
                    let color = if app.browser.is_some() { source_color(app.route, &p, &app.sources[index]) } else { p.hue(olo_theme::Hue::Red) };
                    card = card.child(meter_el(vec![(c(color), g.memory_used as f64)], g.memory_limit as f64, 8.0)).child(div().h(px(m::SPACING)));
                }
                pair.push(card.child(graph(app, None, &[&memory], None, GRAPH * 0.8, cx)).into_any_element());
            }
            if selection.enabled("clock") && app.source(&freq).is_some() {
                pair.push(
                    Card::new(SharedString::from(freq.clone()), tr_keyed("GPU Clock", "Clock").to_owned())
                        .figure(value(app, &freq))
                        .caption("How fast it runs now")
                        .child(graph(app, None, &[&freq], None, GRAPH * 0.8 + 16.0, cx))
                        .into_any_element(),
                );
            }
            if selection.enabled("temperature") && app.source(&temp).is_some() {
                pair.push(
                    Card::new(SharedString::from(temp.clone()), "Temperature")
                        .figure(value(app, &temp))
                        .caption("Its own sensor")
                        .child(graph(app, None, &[&temp], None, GRAPH * 0.8 + 16.0, cx))
                        .into_any_element(),
                );
            }
            if !pair.is_empty() {
                out.push(flow(pair, area, 300.0, 2));
            }
        }
        if selection.wants("GraphicsPrograms") {
            // Who uses it.
            let rows: Vec<Busy> = clients
                .iter()
                .filter(|cl| cl.gpu == i)
                .map(|cl| {
                    let busy = cl.busy.map(|b| format!(" · {}", style::percent(b, 0))).unwrap_or_default();
                    (Id { pid: cl.pid, start: None }, format!("{} ({})", cl.name, cl.pid), format!("{}{busy}", format_size(cl.memory)))
                })
                .collect();
            let caption = match (g.asleep, app.access == Access::Full) {
                (true, _) => "Nothing: it’s asleep",
                (false, true) => "Its memory each holds",
                (false, false) => "Its memory each holds (other users' need full access)",
            };
            out.push(
                named_card(format!("gpu-programs-{i}"), olo_kit::tr!("Programs Using the {}", g.name), "Programs", None, caption, inner)
                    .child(process_rows(me, "Memory on the GPU", rows, inner))
                    .into_any_element(),
            );
        }
    }
    out
}

// ---- Displays --------------------------------------------------------

/// Each display: its frames a second, the ones dropped, what its frames
/// cost app_server and how it paces them (app_server frames.rs), and the
/// switch that has every drop logged with what went into it.
/// A graph of figures kept from app_server's answers
/// (`Activity::frame_history`): each `(key, name, hue)` a line, the first
/// filled, read by `unit`, `GRAPH` tall over the span chosen, with a
/// legend of each line's latest under it.
fn history_graph(app: &Activity, id: &str, lines: &[(&str, &'static str, olo_theme::Hue)], unit: fn(f64) -> String, max: Option<f64>, inner: f32, cx: &Cx<Activity>) -> Vec<Element> {
    let p = theme::palette();
    let series: Vec<Series> =
        lines.iter().enumerate().filter_map(|(i, (key, name, hue))| Some(Series::new(SharedString::from(tr(name)), c(p.hue(*hue)), app.frame_history.get(*key)?.clone()).fill(i == 0))).collect();
    let items: Vec<LegendItem> = lines
        .iter()
        .map(|(key, name, hue)| {
            let latest = app.frame_history.get(*key).and_then(|q| q.back()).filter(|(_, v)| v.is_finite()).map(|(_, v)| unit(*v)).unwrap_or_else(|| "—".into());
            LegendItem { color: c(p.hue(*hue)), name: SharedString::from(tr(name)), value: latest.into() }
        })
        .collect();
    let mut g = Graph::live(SharedString::from(format!("activity-{id}")), series, app.time_clock())
        .span(app.settings.span as f64)
        .grid(grid_for(app.settings.span))
        .unit(unit)
        .smooth(app.settings.smooth)
        .plain();
    if let Some(m) = max {
        g = g.max(m);
    }
    vec![div().h(px(GRAPH)).flex_shrink_0().child(g).into_any_element(), legend_el(items, inner, cx)]
}

fn ms_value(v: f64) -> String {
    if v < 1.0 { olo_kit::tr!("{} µs", style::fixed(v * 1000.0, 0)) } else { olo_kit::tr!("{} ms", style::decimal(v)) }
}

fn whole(v: f64) -> String {
    style::thousands(v.max(0.0).round() as usize)
}

/// app_server sends the same line to Activity and command-line clients.
/// Keep a future or unfamiliar report intact, including all its reasons.
fn scanout(line: &str) -> Option<String> {
    if olo_kit::words::current().code == "en" {
        return None;
    }
    let number = |s: &str| {
        let n = s.parse::<u32>().ok()?;
        (n.to_string() == s).then_some(n)
    };
    let (planes, rest) = line.split_once(" on a plane; ")?;
    let (drawn, rest) = rest.split_once(" drawn (")?;
    let (reasons, tail) = rest.split_once(')')?;
    let (planes, drawn) = (number(planes)?, number(drawn)?);
    let mut total = 0_u32;
    let mut details = Vec::new();
    if !reasons.is_empty() {
        for item in reasons.split(", ") {
            let (count, reason) = item.split_once(' ')?;
            let count = number(count)?;
            total = total.checked_add(count)?;
            let n = style::integer(count);
            details.push(match reason {
                "not tried" => olo_kit::tr!("{} not attempted", n),
                "format" => olo_kit::tr!("{} with an unsupported format", n),
                "the driver refused" => olo_kit::tr!("{} refused by the driver", n),
                "overlaps" => olo_kit::tr!("{} overlapping", n),
                "underlay" => olo_kit::tr!("{} underneath", n),
                "planes taken" => olo_kit::tr!("{} with planes in use", n),
                "no dmabuf" => olo_kit::tr!("{} without a DMA buffer", n),
                "not a candidate" => olo_kit::tr!("{} ineligible", n),
                "no free plane" => olo_kit::tr!("{} without a free plane", n),
                _ => return None,
            });
        }
    }
    if drawn != total {
        return None;
    }
    let mut summary = olo_kit::tr!("{} on a plane, {} drawn", style::integer(planes), style::integer(drawn));
    if !details.is_empty() {
        summary = olo_kit::tr!("{} ({})", summary, details.join(", "));
    }
    if !tail.is_empty() {
        let hidden = number(tail.strip_prefix("; ")?.strip_suffix(" hidden")?)?;
        summary = olo_kit::tr!("{}, {}", summary, olo_kit::tr!("{} hidden", style::integer(hidden)));
    }
    Some(summary)
}

fn displays(app: &Activity, me: &Me, inner: f32, cx: &Cx<Activity>, selection: Selection) -> Vec<Element> {
    let p = theme::palette();
    let ink = style::card_ink(&p);
    let ms = |us: u64| olo_kit::tr!("{} ms", style::decimal(us as f64 / 1000.0));
    let mut out = Vec::new();
    if selection.wants("DisplayFrames") {
        if app.displays.is_empty() {
            out.push(
                Card::new("displays-none", "Displays")
                    .caption("Nothing to show yet")
                    .child(para("app_server hasn’t said yet, or this session has no displays of its own (a headless one).", ink.dim))
                    .into_any_element(),
            );
        }
        for d in &app.displays {
            let hz = d.refresh_mhz as f64 / 1000.0;
            let frame_ms = 1000.0 / hz.max(1.0);
            let rows: Vec<(String, String)> = vec![
                (tr("Refresh").into(), olo_kit::tr!("{} Hz, {} ms a frame", style::fixed(hz, 0), style::decimal(frame_ms))),
                (tr("Now").into(), if d.resting { olo_kit::words::tr("Resting: nothing new on it").into() } else { olo_kit::tr!("{} frames a second", style::fixed(d.fps, 0)) }),
                (tr("Dropped").into(), olo_kit::tr!("{} in the last minute, {} of {} in all", style::integer(d.late_minute), style::integer(d.late), style::integer(d.frames))),
                (tr("Drawing").into(), olo_kit::tr!("{} typically, {} at the 95th percentile, {} to {}", ms(d.render_p50_us), ms(d.render_p95_us), ms(d.render_min_us), ms(d.render_max_us))),
                (tr("Pacing").into(), olo_kit::tr!("{} of each frame kept for drawing: a frame starts {} after the vblank", ms(d.budget_us), ms(d.delay_us))),
                (tr("Pointer").into(), if d.cursor_plane { olo_kit::words::tr("On a plane of its own: moving it draws nothing").into() } else { olo_kit::words::tr("Drawn into each frame").into() }),
                (tr("Scan-out").into(), if d.scanout.is_empty() { "—".into() } else { scanout(&d.scanout).unwrap_or_else(|| d.scanout.clone()) }),
            ];
            let figure = if d.resting { tr("resting").to_owned() } else { olo_kit::tr!("{} fps", style::fixed(d.fps, 0)) };
            let caption = match d.late_minute {
                0 => olo_kit::words::tr("Every frame on time this last minute").to_owned(),
                1 => olo_kit::words::tr("A frame dropped in the last minute").to_owned(),
                n => olo_kit::tr!("{} frames dropped in the last minute", n),
            };
            let mut card = named_card(format!("display-{}", d.output), d.output.clone(), "Display", Some(figure), caption, inner);
            if d.late_minute > 0 {
                card = card.figure_ink(warning_ink(app, &p));
            }
            let (fps, late, p95) = (format!("display.{}.fps", d.output), format!("display.{}.late", d.output), format!("display.{}.p95", d.output));
            let graph = history_graph(
                app,
                &format!("display-{}", d.output),
                &[(&fps, "Frames a second", olo_theme::Hue::Blue), (&late, "Dropped in the last minute", olo_theme::Hue::Red)],
                whole,
                None,
                inner,
                cx,
            );
            let drawing = history_graph(app, &format!("display-draw-{}", d.output), &[(&p95, "Drawing a frame, 95th percentile", olo_theme::Hue::Teal)], ms_value, None, inner, cx);
            out.push(card.child(facts(rows, inner)).children(graph).children(drawing).into_any_element());
        }
    }
    if selection.wants("FrameCapture") {
        let toggle = *me;
        let capture = "Capture debug information whenever a frame drops";
        let label_w = f32::from(style::text_width(olo_kit::words::of(capture), style::PLAIN_SIZE, style::ui_font(FontWeight::NORMAL))).ceil();
        let label = if m::MARK_SIZE + m::MARK_GAP + label_w <= inner { capture } else { "Capture debug information" };
        out.push(
        Card::new("displays-capture", "When a Frame Drops")
            .caption("For finding out why")
            .child(
                CheckBox::new(label, app.frames_capture).id(capture).enabled(!app.example_data())
                    .on_toggle(move |on, cx| {
                        let on = *on;
                        toggle.update(cx, move |a, cx| a.set_frames_capture(on, cx))
                    }),
            )
            .child(div().h(px(m::TIGHT)))
            .child(para(
                "Every dropped frame is then logged with what went into it: how long it took to draw and the parts of that, how far past its vblank it showed, and what else held app_server up meanwhile. Open Logs and filter for \"frames\". It stays on until app_server restarts.",
                ink.dim,
            ))
            .into_any_element(),
    );
    }
    out
}

// ---- AI -------------------------------------------------------------

/// Keep one decimal place between the two ends of the scale.
pub(super) fn percent(v: f64) -> String {
    let p = v * 100.0;
    style::percent(p, usize::from((0.05..99.95).contains(&p)))
}

pub(super) fn us_text(us: u32) -> String {
    match us {
        0 => tr("under 1 µs").into(),
        1..1000 => olo_kit::tr!("{} µs", us),
        _ => olo_kit::tr!("{} ms", style::decimal(us as f64 / 1000.0)),
    }
}

/// Preferences ▸ Terminal, its checkbox lit.
fn terminal_preferences(app: &Activity) -> Button {
    Button::new("Terminal Preferences…").enabled(!app.example_data()).on_click(|_, _| {
        let args = ["olo-preferences", "terminal", "--show", olo_complete::protocol::OPTION].map(std::ffi::OsString::from);
        let _ = olo_xdg::open::spawn_app(&args, "olo.preferences");
    })
}

// olo-complete gives the processor and, in parentheses, its instruction set.
fn backend(name: &str) -> String {
    let Some(kind) = name.strip_prefix("processor (").and_then(|s| s.strip_suffix(')')) else {
        return name.to_owned();
    };
    olo_kit::tr!("{} ({})", tr("Processor"), if kind == "plain" { tr("without SIMD") } else { kind })
}

/// The models on this computer: brush's command suggestions, what they
/// offered and what was taken, how quickly, and how they learn.
fn ai(app: &Activity, inner: f32, cx: &Cx<Activity>, selection: Selection) -> Vec<Element> {
    let p = theme::palette();
    let ink = style::card_ink(&p);
    let Some(s) = app.model.as_deref() else {
        if !selection.wants("CommandSuggestions") {
            return Vec::new();
        }
        let card = Card::new("ai-commands", "Command Suggestions");
        let card = if !app.model_known {
            card.caption_within("Checking…", inner)
        } else if app.model_on {
            card.figure(tr("On")).caption_within("Not running", inner).child(para("On, but olo-complete isn’t running: brush starts it as you next type in it.", ink.dim))
        } else {
            card.figure(tr("Off")).child(para(
                "brush’s gray hint after what you type can come from a tiny model of your own commands, here on this computer: what’s typed, the folder, the commands before it in that shell, the hour and the day. It’s turned on in Preferences ▸ Terminal.",
                ink.dim,
            ))
        };
        let card = card.child(div().h(px(m::SPACING))).child(buttons(vec![terminal_preferences(app)]));
        return vec![card.into_any_element()];
    };
    let mut out = Vec::new();
    if selection.wants("CommandSuggestions") {
        let share = |n: u64| {
            if s.offered > 0 { format!(" ({})", percent(n as f64 / s.offered as f64)) } else { String::new() }
        };
        let rows: Vec<(String, String)> = vec![
            (tr("Offered").into(), olo_kit::tr!("{} suggestions since it started", style::integer(s.offered))),
            (tr("Taken").into(), olo_kit::tr!("{} whole{}, and {} a word at a time", style::integer(s.accepted), share(s.accepted), style::integer(s.accepted_words))),
            (tr("Knows").into(), olo_kit::tr!("{} different commands, of {} run", style::thousands(s.known), style::integer(s.seen))),
            (olo_kit::words::tr("Computes with").into(), backend(&s.backend)),
        ];
        let figure = if s.offered > 0 { olo_kit::tr!("{} taken", percent(s.accepted as f64 / s.offered as f64)) } else { olo_kit::words::tr("nothing yet").into() };
        out.push(
            Card::new("ai-commands", "Command Suggestions")
                .figure(figure)
                .caption_within("brush’s gray hints, from a tiny model of your own commands", inner)
                .child(facts(rows, inner))
                .child(div().h(px(m::SPACING)))
                .child(buttons(vec![terminal_preferences(app)]))
                .into_any_element(),
        );
    }
    if selection.wants("SuggestionLatency") {
        // How quickly: olo-complete's own time for each (brush waits 8 ms at
        // most, then shows its own hint).
        let none = s.latency_count == 0;
        let rows: Vec<(String, String)> = if none {
            vec![(tr("Suggestions").into(), olo_kit::words::tr("None asked for yet: type in brush").into())]
        } else {
            vec![
                (tr("Typically").into(), us_text(s.latency_p50_us)),
                (olo_kit::words::tr("95th percentile").into(), us_text(s.latency_p95_us)),
                (tr("Slowest").into(), olo_kit::tr!("{} (of the last {})", us_text(s.latency_worst_us), style::thousands(s.latency_count))),
            ]
        };
        let slow = s.latency_p95_us > 8_000;
        let mut card = Card::new("ai-latency", "Latency")
            .figure(if none { "—".into() } else { us_text(s.latency_p50_us) })
            .caption_within(if slow { "Slower than brush waits: some hints are brush’s own" } else { "Each suggestion, from the question to the answer sent" }, inner);
        if slow {
            card = card.figure_ink(c(p.failure));
        }
        let graph = history_graph(app, "ai-latency", &[("ai.p50", tr("Typically"), olo_theme::Hue::Green), ("ai.p95", tr("95th percentile"), olo_theme::Hue::Orange)], ms_value, None, inner, cx);
        out.push(card.child(facts(rows, inner)).children(graph).into_any_element());
    }
    if selection.wants("SuggestionTraining") {
        // How it learns.
        let mut rows: Vec<(String, String)> = vec![(
            tr("Weights").into(),
            match (s.tuned, s.fine_tunes) {
                (false, _) => olo_kit::words::tr("The hand-written ones: not fine-tuned yet").into(),
                (true, 0) => olo_kit::words::tr("Yours, as last learned").into(),
                (true, 1) => olo_kit::words::tr("Yours: fine-tuned once since it started").into(),
                (true, n) => olo_kit::tr!("Yours: fine-tuned {} times since it started", style::integer(n)),
            },
        )];
        let mut figure = "—".to_owned();
        if let Some(t) = &s.last_tune {
            let when = jiff::Timestamp::from_second(s.last_tune_at)
                .ok()
                .map(|w| {
                    let t = w.to_zoned(jiff::tz::TimeZone::system());
                    let day = olo_kit::clock::written_date(t.year() as i32, t.month() as u8, t.day() as u8, false, false);
                    let at = olo_kit::clock::time(t.hour() as u32, t.minute() as u32, None, olo_kit::clock::twenty_four_hour());
                    olo_kit::tr!("{} at {}", day, at)
                })
                .unwrap_or_default();
            let ms = t.micros as f64 / 1000.0;
            rows.push((
                tr("Last").into(),
                olo_kit::tr!("{}: {} examples, {} steps, {} ms on the {}", when, style::thousands(t.examples), style::thousands(t.steps), style::decimal(ms), backend(&t.backend)),
            ));
            // (What's in use: the new weights if kept, else those before.)
            let in_use = if t.kept { t.after.top1 } else { t.before.top1 } as f64;
            rows.push((olo_kit::words::tr("Right first").into(), olo_kit::tr!("{} of your newest commands, kept back to test it ({} hand-written)", percent(in_use), percent(t.baseline.top1 as f64))));
            rows.push((
                tr("Kept").into(),
                if t.kept {
                    olo_kit::tr!("Yes ({} before)", percent(t.before.top1 as f64))
                } else {
                    olo_kit::tr!("No: it did no better ({}), so the weights before stay", percent(t.after.top1 as f64))
                },
            ));
            figure = olo_kit::tr!("{} right first", percent(in_use));
        }
        rows.push((
            tr("Waiting").into(),
            if s.pending > 0 { olo_kit::tr!("{} new examples, learned within a second", style::thousands(s.pending)) } else { olo_kit::words::tr("Nothing new to learn").into() },
        ));
        out.push(
            Card::new("ai-learning", "Learning").figure(figure).caption_within("Fine-tuned on your newest commands a minute after you type them", inner).child(facts(rows, inner)).into_any_element(),
        );
    }
    out
}

// ---- Inputs -----------------------------------------------------------

/// The pointer's and the touchpad's reports as app_server gets them, and
/// what's done with each kind of input, over time.
fn inputs(app: &Activity, inner: f32, cx: &Cx<Activity>, selection: Selection) -> Vec<Element> {
    let p = theme::palette();
    let ink = style::card_ink(&p);
    let mut out = Vec::new();
    if selection.wants("PointerReports") {
        // The pointer's reports, as app_server gets them: the mouse and its
        // link, which no frame can make up for.
        {
            let h = &app.pointer_health;
            let rate = if h.interval_us > 0 { olo_kit::tr!("{} Hz", style::integer((1_000_000 / h.interval_us.max(1)).min(8000))) } else { "—".to_owned() };
            let ms = |us: u64| olo_kit::tr!("{} ms", style::fixed(us as f64 / 1000.0, 0));
            let rows: Vec<(String, String)> = vec![
                (tr("Reports").into(), olo_kit::tr!("{} in the last second, at {}", style::integer(h.reports_second), rate)),
                (
                    tr("Gaps").into(),
                    if h.gaps_minute == 0 {
                        olo_kit::words::tr("None in the last minute").into()
                    } else {
                        olo_kit::tr!("{} over 5 ms in the last minute, the longest {}", style::integer(h.gaps_minute), ms(h.longest_gap_us))
                    },
                ),
            ];
            let figure = if h.reports_second > 0 { rate.clone() } else { tr("still").to_owned() };
            let caption = if h.gaps_minute > 0 {
                "Reports going missing while the mouse moves: a receiver asleep (USB autosuspend; Olo’s udev rule keeps it awake) or a 2.4 GHz link dropping packets (move the receiver nearer)"
            } else {
                "The mouse’s reports arrive as they should"
            };
            let mut card = Card::new("inputs-pointer", "Pointer").figure(figure).caption_within(caption, inner);
            if h.gaps_minute > 0 {
                card = card.figure_ink(warning_ink(app, &p));
            }
            let graph = history_graph(app, "pointer", &[("pointer.hz", "Reports a second", olo_theme::Hue::Blue)], whole, None, inner, cx);
            out.push(card.child(facts(rows, inner)).children(graph).into_any_element());
        }
    }
    if selection.wants("TouchpadReports") {
        // The touchpad's reports, through Olo's touch filter and the palm
        // model: judged as each frame comes, on app_server's main thread,
        // so as quick as that thread is free (it draws frames too).
        let t = &app.touch_health;
        if t.filter || t.reports_minute > 0 {
            let us = |us: u64| {
                if us < 1000 { olo_kit::tr!("{} µs", us) } else { olo_kit::tr!("{} ms", style::decimal(us as f64 / 1000.0)) }
            };
            let palms = if t.model && t.trained == 0 {
                olo_kit::tr!("Olo’s own palm model, made from {} touches of real hands (Preferences ▸ Touchpad & Mouse ▸ Touch trains one of yours)", style::integer(t.contacts))
            } else if t.model {
                let when = jiff::Timestamp::from_second(t.trained as i64)
                    .ok()
                    .map(|w| {
                        let t = w.to_zoned(jiff::tz::TimeZone::system());
                        olo_kit::clock::written_date(t.year() as i32, t.month() as u8, t.day() as u8, false, true)
                    })
                    .unwrap_or_default();
                olo_kit::tr!("Your palm model, trained {} on {} touches", when, style::integer(t.contacts))
            } else if t.filter {
                olo_kit::words::tr("By their size alone: the palm model is off (Preferences ▸ Touchpad & Mouse ▸ Touch)").into()
            } else {
                olo_kit::words::tr("libinput’s own: Olo’s touch filter is off").into()
            };
            let core = match t.util_min {
                1024.. => olo_kit::words::tr("on a fast core at a high clock").to_owned(),
                1.. => olo_kit::tr!("taken as at least {}% busy", t.util_min * 100 / 1024),
                0 => olo_kit::words::tr("where the scheduler puts it").to_owned(),
            };
            let mut rows: Vec<(String, String)> = vec![
                (
                    tr("Reports").into(),
                    if t.reports_second > 0 { olo_kit::tr!("{} in the last second", style::integer(t.reports_second)) } else { olo_kit::words::tr("None in the last second").into() },
                ),
                (
                    tr("Latency").into(),
                    if t.reports_minute > 0 {
                        olo_kit::tr!(
                            "{} typically, {} at the 99th percentile, the longest {} ({})",
                            us(t.latency_p50_us),
                            us(t.latency_p99_us),
                            us(t.latency_max_us),
                            count(u64::from(t.reports_minute), "1 report in the last minute", "{n} reports in the last minute")
                        )
                    } else {
                        "—".into()
                    },
                ),
                (tr("Palms").into(), palms),
            ];
            if t.model {
                rows.push((
                    tr("Tested").into(),
                    olo_kit::tr!(
                        "{}% of palms caught, {}% of fingers taken for palms, on touches kept back",
                        style::fixed(f64::from(t.palms_caught * 100.0), 0),
                        style::decimal(f64::from(t.fingers_lost * 100.0))
                    ),
                ));
            }
            // What the model makes of the touches now (judged here as the
            // filter judges them, while this section shows).
            if let Some(s) = &app.palm_stats {
                let judged = if s.touches == 0 {
                    olo_kit::words::tr("No touches in the last minute").to_owned()
                } else {
                    let size = if s.by_size > 0 { format!(" {}", olo_kit::tr!("({} by size)", style::integer(s.by_size))) } else { String::new() };
                    let touches = count(s.touches, "1 touch in the last minute, {}{}", "{n} touches in the last minute, {}{}");
                    let palms = count(s.palms, "1 taken for a palm", "{n} taken for palms");
                    olo_kit::words::fill(&touches, &[&palms, &size])
                };
                rows.push((tr("Judged").into(), judged));
                if s.model && s.us_p50 > 0 {
                    rows.push((olo_kit::words::tr("The model").into(), olo_kit::tr!("{} µs a report typically, the longest {} µs", style::integer(s.us_p50), style::integer(s.us_max))));
                }
            }
            rows.push((
                olo_kit::words::tr("Runs on").into(),
                olo_kit::tr!("app_server’s main thread: nice {}{}, {}", t.nice, if t.realtime { format!(", {}", tr("realtime")) } else { String::new() }, core),
            ));
            // (Half a frame at 120 Hz: a touch waiting that long shows.)
            let slow = t.reports_minute > 0 && t.latency_p99_us > 4_000;
            let figure = if t.reports_minute > 0 { us(t.latency_p50_us) } else { tr("still").to_owned() };
            let caption = if slow {
                "Some touches wait for app_server: the pad’s reports are judged on the thread that draws, and it was busy"
            } else if t.reports_minute > 0 {
                "Touches reach app_server as they come"
            } else {
                "Touch the pad to see how quickly its reports arrive"
            };
            let mut card = Card::new("inputs-touch", "Touchpad").figure(figure).caption_within(caption, inner);
            if slow {
                card = card.figure_ink(c(p.hue(olo_theme::Hue::Red)));
            }
            let graph = history_graph(
                app,
                "touch",
                &[("touch.p50", "Reaching app_server, typically", olo_theme::Hue::Green), ("touch.p99", "At the 99th percentile", olo_theme::Hue::Orange)],
                ms_value,
                None,
                inner,
                cx,
            );
            out.push(card.child(facts(rows, inner)).children(graph).into_any_element());
        }
    }
    if selection.wants("InputCounts") {
        // What's done with each kind of input, a minute back (how many,
        // never which key).
        {
            let a = &app.inputs;
            let rows: Vec<(String, String)> = vec![
                (tr("Clicks").into(), olo_kit::tr!("{} in the last minute", style::integer(a.clicks_minute))),
                (
                    tr("Scrolling").into(),
                    count(u64::from(a.scrolls_minute), "1 step in the last minute (a wheel’s notches, a touchpad’s moves)", "{n} steps in the last minute (a wheel’s notches, a touchpad’s moves)"),
                ),
                (tr("Gestures").into(), count(u64::from(a.gestures_minute), "1 begun in the last minute (swipes, pinches, holds)", "{n} begun in the last minute (swipes, pinches, holds)")),
                (tr("Keys").into(), count(u64::from(a.keys_minute), "1 pressed in the last minute", "{n} pressed in the last minute")),
            ];
            let busy = a.clicks_minute + a.scrolls_minute + a.gestures_minute + a.keys_minute;
            let card = Card::new("inputs-activity", "What You Did")
                .figure(if busy > 0 { olo_kit::tr!("{} a minute", style::integer(busy)) } else { tr("Nothing").into() })
                .caption_within("Each kind of input in the last minute: how many, never which keys", inner);
            let graph = history_graph(
                app,
                "inputs",
                &[
                    ("inputs.keys", "Keys", olo_theme::Hue::Purple),
                    ("inputs.scrolls", "Scrolling", olo_theme::Hue::Blue),
                    ("inputs.clicks", "Clicks", olo_theme::Hue::Orange),
                    ("inputs.gestures", "Gestures", olo_theme::Hue::Green),
                ],
                whole,
                None,
                inner,
                cx,
            );
            out.push(card.child(facts(rows, inner)).children(graph).into_any_element());
        }
    }
    let _ = ink;
    out
}

// ---- Sensors ---------------------------------------------------------

fn sensors(app: &Activity, inner: f32, cx: &Cx<Activity>, selection: Selection) -> Vec<Element> {
    let p = theme::palette();
    let sys = &app.system;
    let mut out = Vec::new();
    if selection.wants("BatteryLevel") {
        if let Some(b) = &sys.battery {
            let mut rows: Vec<(String, String)> = vec![(tr("Status").into(), battery_status(&b.status).to_owned())];
            if !b.health.is_empty() {
                rows.push((tr("Health").into(), olo_kit::words::of_text(&b.health).to_string()));
            }
            if b.design > 0.0 {
                rows.push((
                    tr_keyed("Capacity", "Holds").into(),
                    olo_kit::tr!("{} Wh of {} Wh new ({}%)", style::decimal(b.full), style::decimal(b.design), style::fixed(b.full / b.design * 100.0, 0)),
                ));
            }
            rows.push((tr("Now").into(), format!("{} Wh", style::decimal(b.energy))));
            rows.push((tr("Cycles").into(), style::integer(b.cycles)));
            rows.push((tr_keyed("Electrical Power", "Power").into(), Unit::Watts.format(b.watts.abs())));
            rows.push((tr("Voltage").into(), olo_kit::tr!("{} V", style::fixed(b.volts, 2))));
            if b.watts.abs() > 0.5 {
                let hours = if b.status == "Charging" { (b.full - b.energy) / b.watts.abs() } else { b.energy / b.watts.abs() };
                let label = if b.status == "Charging" { "Full in" } else { "Lasts" };
                rows.push((tr(label).into(), duration(hours * 3600.0)));
            }
            let color = if b.capacity < 15.0 {
                p.hue(olo_theme::Hue::Red)
            } else if app.browser.is_some()
                && let Some(index) = app.source("battery")
            {
                source_color(app.route, &p, &app.sources[index])
            } else {
                p.hue(olo_theme::Hue::Green)
            };
            out.push(
                Card::new("battery", "Battery")
                    .figure(value(app, "battery"))
                    .caption_within(b.model.clone(), inner)
                    .child(meter_el(vec![(c(color), b.capacity)], 100.0, 10.0))
                    .child(div().h(px(m::SPACING)))
                    .child(facts_two(rows, inner))
                    .child(div().h(px(m::SPACING)))
                    .child(graph(app, None, &["battery"], Some(100.0), GRAPH, cx))
                    .into_any_element(),
            );
        }
    }
    // The fans against what they cool, in place of a graph each.
    let fans = if selection.wants("FanSpeeds") { fans_card(app, inner, cx) } else { None };
    let has_fans = fans.is_some() || selection.0.is_some();
    out.extend(fans);
    if selection.wants("SensorReadings") {
        for (unit, title, caption) in [(Unit::Celsius, "Temperatures", "Every thermal sensor"), (Unit::Watts, "Power", "What each part draws"), (Unit::Rpm, "Fans", "")] {
            if unit == Unit::Rpm && has_fans {
                continue;
            }
            let cells: Vec<Element> = app
                .sources
                .iter()
                .filter(|s| s.group == Group::Sensors && s.unit == unit)
                .map(|s| {
                    let name = if app.route == crate::Route::Example { s.display_name(app.route) } else { s.sensor_label(true) };
                    mini(app, &s.key, name, None, cx)
                })
                .collect();
            if cells.is_empty() {
                continue;
            }
            let heading = if unit == Unit::Watts { tr_keyed("Electrical Power", title) } else { tr(title) };
            out.push(Card::new(format!("sensors-{title}"), heading.to_owned()).caption_within(caption, inner).child(mini_grid(cells, inner)).into_any_element());
        }
    }
    out
}

fn times(n: u64) -> String {
    count(n, "1 time", "{n} times")
}

/// A failed reset may outlive the service and even the driver.
fn warning(why: &str) -> String {
    use olo_system::fans::CurveFault;
    match CurveFault::parse(why) {
        Some(CurveFault::Others) => olo_kit::words::tr("Another program set the fans’ curves").to_owned(),
        fault => curve_fault(&fault.unwrap_or(CurveFault::Unknown)),
    }
}

fn curve_fault(fault: &olo_system::fans::CurveFault) -> String {
    use olo_system::fans::CurveFault;
    let list = |fans: &[u8]| fans.iter().map(u8::to_string).collect::<Vec<_>>().join(", ");
    match fault {
        CurveFault::Others => olo_kit::words::tr("another program set the fans’ curves").to_owned(),
        CurveFault::Kernel => olo_kit::words::tr("this kernel can’t give the fans back to the firmware").to_owned(),
        CurveFault::Failed(f) if f.len() == 1 => {
            olo_kit::tr!("fan {} refused Olo’s curve", list(f))
        }
        CurveFault::Failed(f) => olo_kit::tr!("fans {} refused Olo’s curve", list(f)),
        CurveFault::NotBack(f) => olo_kit::tr!("Fan reset pending ({})", list(f)),
        CurveFault::Deferred(f) => {
            olo_kit::tr!("Fan reset paused to protect other curves ({})", list(f))
        }
        CurveFault::Record => olo_kit::words::tr("Olo can’t verify the fan record").to_owned(),
        CurveFault::Unknown => olo_kit::words::tr("Fan control unknown").to_owned(),
    }
}

/// What the fan profile and the service's level say, for people: the
/// card's caption, and the Profile and Level facts.
fn fan_words(cool: &crate::sample::Cooling) -> (String, Option<&'static str>, Option<String>) {
    use olo_system::fans::Profile;
    // (One of Olo's own curves, by its name: Cool, Cooler, Coolest.)
    let ours = Profile::parse(&cool.profile).filter(|p| p.ours());
    let fact = |p: Profile| match p {
        Profile::Cool => "Cool: a little ahead of the heat",
        Profile::Cooler => "Cooler: well ahead of the heat, and louder",
        _ => "Coolest: at the first sign of work, the loudest",
    };
    match (ours, cool.profile.as_str()) {
        (_, _) if cool.level == olo_system::fans::STUCK => {
            let still = if cool.amiss.is_empty() { warning(&cool.why) } else { olo_kit::tr!("{} · the fan service is stopped", warning(&cool.why)) };
            (still, ours.map(fact).or(Some("Auto")), None)
        }
        // Chosen and not what the fans are doing: said, with why.
        (Some(p), _) if !cool.amiss.is_empty() => (olo_kit::tr!("{} profile · not in force: {}", tr(p.label()), cool.amiss), Some(fact(p)), Some(olo_kit::tr!("Not in force: {}", cool.amiss))),
        (Some(p), _) => {
            let (short, level) = match cool.level.as_str() {
                "auto" if let Some(fault) = olo_system::fans::CurveFault::parse(&cool.why) => {
                    (olo_kit::tr!("left to the firmware: {}", curve_fault(&fault)), olo_kit::words::tr("Left to the firmware for now").to_owned())
                }
                "" | "auto" => (olo_kit::words::tr("left to the firmware for now").to_owned(), olo_kit::words::tr("Left to the firmware for now").to_owned()),
                "curve" => (olo_kit::words::tr("on Olo’s fan curve").to_owned(), olo_kit::words::tr("Olo’s fan curve").to_owned()),
                "full-speed" => (olo_kit::words::tr("full speed").to_owned(), olo_kit::words::tr("Full speed").to_owned()),
                n => (olo_kit::tr!("level {} of 7", n), olo_kit::tr!("{} of {}", n, 7)),
            };
            (olo_kit::tr!("{} profile · {}", tr(p.label()), short), Some(fact(p)), Some(level))
        }
        (None, "") => (String::new(), None, None),
        (None, _) => (olo_kit::words::tr("Auto profile · the firmware’s own curve").to_owned(), Some("Auto: the firmware’s own curve"), None),
    }
}

/// The fans against what they cool: each fan's speed, the processor's
/// temperature and how often it was throttled for heat, over time (each
/// to its own scale, the fans to one); the fan profile in use, the
/// level Olo's fan service (`olo-fans`) holds and what asked for it;
/// and the throttling counted, so a curve can be seen to work. None
/// where there are no fans to read.
fn fans_card(app: &Activity, inner: f32, cx: &Cx<Activity>) -> Option<Element> {
    let p = theme::palette();
    let fans: Vec<usize> = app.sources.iter().enumerate().filter(|(_, s)| s.group == Group::Sensors && s.unit == Unit::Rpm).map(|(i, _)| i).collect();
    if fans.is_empty() {
        let cool = &app.system.cooling;
        return (cool.level == olo_system::fans::STUCK).then(|| Card::new("fans", "Fans").caption_within(fan_words(cool).0, inner).into_any_element());
    }
    // (One that has never turned isn't a fan to watch, beside ones
    // that do: ACPI's `fan1` on a ThinkPad, whose own two say.)
    let turned = |i: &usize| app.history[*i].iter().any(|(_, v)| *v > 0.0);
    let fans: Vec<usize> = if fans.iter().any(turned) { fans.into_iter().filter(turned).collect() } else { fans };
    let cool = &app.system.cooling;
    let (span, now) = (app.settings.span as f64, app.now());
    let seen = |h: &std::collections::VecDeque<(f64, f64)>| h.iter().filter(|(t, _)| *t >= now - span).map(|(_, v)| *v).filter(|v| v.is_finite()).fold(0.0, f64::max);
    let latest = |h: &std::collections::VecDeque<(f64, f64)>| h.back().map(|(_, v)| *v).filter(|v| v.is_finite());
    let (mut series, mut items) = (Vec::new(), Vec::new());
    // The fans to one scale, so one is seen against another.
    let top = nice_ceiling(fans.iter().map(|&i| seen(&app.history[i])).fold(1000.0, f64::max));
    let hues = [olo_theme::Hue::Blue, olo_theme::Hue::Teal, olo_theme::Hue::Purple, olo_theme::Hue::Green];
    let mut fastest: Option<f64> = None;
    for (k, &i) in fans.iter().enumerate() {
        let (name, color) = (SharedString::from(app.sources[i].display_name(app.route)), c(p.hue(hues[k % hues.len()])));
        let v = latest(&app.history[i]);
        if let Some(rpm) = v {
            fastest = Some(fastest.map_or(rpm, |speed| speed.max(rpm)));
        }
        series.push(Series::new(name.clone(), color, app.history[i].clone()).top(top).format(|v| Unit::Rpm.format(v)).fill(k == 0));
        items.push(LegendItem { color, name, value: v.map_or_else(|| "–".into(), |v| Unit::Rpm.format(v)).into() });
    }
    // The processor's package where it's read (what throttles), else
    // the hottest sensor now.
    let package = app.sources.iter().position(|s| s.group == Group::Sensors && s.unit == Unit::Celsius && s.name.contains("Package"));
    let hottest_now = || {
        app.sources
            .iter()
            .enumerate()
            .filter(|(_, s)| s.group == Group::Sensors && s.unit == Unit::Celsius)
            .filter_map(|(i, _)| Some((i, latest(&app.history[i])?)))
            .max_by(|a, b| a.1.total_cmp(&b.1))
            .map(|(i, _)| i)
    };
    if let Some(i) = package.or_else(hottest_now) {
        let (name, color) = (SharedString::from(app.sources[i].display_name(app.route)), c(p.hue(olo_theme::Hue::Red)));
        series.push(Series::new(name.clone(), color, app.history[i].clone()).top(100.0).format(|v| Unit::Celsius.format(v)));
        items.push(LegendItem { color, name, value: latest(&app.history[i]).map_or_else(|| "–".into(), |v| Unit::Celsius.format(v)).into() });
    }
    if let Some(h) = app.frame_history.get("cooling.throttled") {
        let color = c(p.hue(olo_theme::Hue::Orange));
        series.push(Series::new(tr("Throttled"), color, h.clone()).top(nice_ceiling(seen(h)).max(1.0)).format(|v| Unit::PerSecond.format(v)));
        items.push(LegendItem { color, name: tr("Throttled").into(), value: latest(h).map_or_else(|| "–".into(), |v| Unit::PerSecond.format(v)).into() });
    }
    let g = Graph::live("activity-fans", series, app.graph_clock()).span(span).grid(grid_for(app.settings.span)).smooth(app.settings.smooth).plain();

    let (caption, profile, level) = fan_words(cool);
    let mut rows: Vec<(String, String)> = Vec::new();
    if let Some(profile) = profile {
        rows.push((tr("Profile").into(), tr(profile).into()));
    }
    if let Some(level) = level {
        rows.push((tr("Level").into(), level));
    }
    if cool.level != olo_system::fans::STUCK && olo_system::fans::Profile::parse(&cool.profile).is_some_and(|p| p.ours()) && !cool.why.is_empty() {
        // (An ASUS laptop's: why its curve isn't in force, said in words;
        // the curve's own points are the service's log's.)
        match (cool.level.as_str(), olo_system::fans::CurveFault::parse(&cool.why)) {
            ("curve", _) => {}
            (_, Some(fault)) => rows.push((tr("Because").into(), curve_fault(&fault))),
            _ => rows.push((tr("Because").into(), cool.why.clone())),
        }
    }
    if let Some(n) = cool.throttled {
        let long = cool.throttled_ms.filter(|ms| *ms >= 1000).map(|ms| format!(", {}", olo_kit::tr!("{} in all", duration(ms as f64 / 1000.0)))).unwrap_or_default();
        rows.push((tr("Throttled").into(), if n == 0 { olo_kit::words::tr("Never since the computer started").into() } else { olo_kit::tr!("{} since the computer started{}", times(n), long) }));
        if let Some((minute, open)) = app.throttled_lately() {
            let lately = match (minute, open) {
                (_, 0) => olo_kit::words::tr("Not since this window opened").to_owned(),
                (0, open) => olo_kit::tr!("Not in the last minute; {} since this window opened", times(open)),
                (minute, open) => olo_kit::tr!("{} in the last minute, {} since this window opened", times(minute), times(open)),
            };
            rows.push(("Lately".into(), lately));
        }
    }
    let mut card = Card::new("fans", "Fans").figure(fastest.map_or_else(|| "–".to_owned(), |rpm| Unit::Rpm.format(rpm)));
    if !caption.is_empty() {
        card = card.caption_within(caption, inner);
    }
    card = card.child(div().h(px(GRAPH)).flex_shrink_0().child(g)).child(legend_el(items, inner, cx));
    if !rows.is_empty() {
        card = card.child(div().h(px(m::SPACING))).child(facts(rows, inner));
    }
    Some(card.into_any_element())
}

// ---- System ----------------------------------------------------------

fn system(app: &Activity, me: &Me, inner: f32, cx: &Cx<Activity>, selection: Selection) -> Vec<Element> {
    let p = theme::palette();
    let mut out = Vec::new();
    let sys = &app.system;
    if selection.wants("ComputerInfo") {
        let mem = sys.memory.iter().find(|(k, _)| k == "MemTotal").map_or(0, |(_, v)| *v);
        let access = match app.access {
            Access::Full => tr("Full: every process, every setting"),
            Access::Asking => tr("Asking for the password…"),
            Access::Mine => tr("This account’s processes"),
        };
        let rows: Vec<(String, String)> = vec![
            (tr("Model").into(), sys.model.clone()),
            (tr("Name").into(), sys.host.clone()),
            (tr("Kernel").into(), sys.kernel.clone()),
            (olo_kit::words::tr("Up for").into(), duration(sys.uptime)),
            (tr("Processor").into(), if sys.cpu_model.is_empty() { count(sys.cores as u64, "1 core", "{n} cores") } else { sys.cpu_model.clone() }),
            (tr("Memory").into(), format_size(mem)),
            (
                olo_kit::words::tr("Open files").into(),
                if sys.open_files.1 >= 1 << 62 {
                    olo_kit::tr!("{}, no limit", style::integer(sys.open_files.0))
                } else {
                    olo_kit::tr!("{} of {}", style::integer(sys.open_files.0), style::integer(sys.open_files.1))
                },
            ),
            (tr("Access").into(), access.to_owned()),
        ];
        let mut card = Card::new("this-computer", "This Computer").child(facts_two(rows, inner));
        if app.access == Access::Mine && app.settings.can_ask() {
            let me = *me;
            card = card
                .child(div().h(px(m::SPACING)))
                .child(div().flex().child(Button::new("Get Full Access…").min_width(140.0).on_click(move |_, cx| me.update(cx, move |a, cx| a.get_full_access(cx)))));
        }
        out.push(card.into_any_element());
    }
    if selection.wants("ResourcePressure") {
        // Pressure: how much time went waiting.
        let rows: Vec<(String, String)> = sys
            .pressure
            .iter()
            .map(|pr| {
                let name = match pr.resource.as_str() {
                    "cpu" => tr("CPU"),
                    "memory" => tr("Memory"),
                    "io" => tr("I/O"),
                    "irq" => tr("Interrupts"),
                    other => other,
                };
                let mut times = olo_kit::tr!("some: {}", pressure(pr.some));
                if let Some(full) = pr.full {
                    times.push_str(" · ");
                    times.push_str(&olo_kit::tr!("all: {}", pressure(full)));
                }
                (name.to_owned(), times)
            })
            .collect();
        let keys = ["psi-cpu", "psi-memory", "psi-io"];
        let items = legend_items(app, &p, &keys, &[tr("CPU"), tr("Memory"), tr("I/O")]);
        out.push(
            Card::new("pressure", tr_keyed("Resource Pressure", "Pressure").to_owned())
                .caption_within("Time tasks waited for each, over 10 s, 1 min and 5 min", inner)
                .child(facts(rows, inner))
                .child(div().h(px(m::SPACING)))
                .child(graph(app, None, &keys, None, GRAPH, cx))
                .child(div().h(px(m::TIGHT)))
                .child(legend_el(items, inner, cx))
                .into_any_element(),
        );
    }
    if selection.wants("KernelSettings") {
        // Tuning: the kernel's knobs.
        let tuning = Card::new("tuning", tr_keyed("Kernel Tuning", "Tuning").to_owned());
        if sys.tunables.is_empty() {
            out.push(tuning.child(StringView::new("None just now").height(FACT_ROW).color(style::card_ink(&p).dim)).into_any_element());
            return out;
        }
        let list_h = (sys.tunables.len() as f32 * m::LIST_ROW + HEADER_HEIGHT + 6.0).min(360.0);
        let caption = if app.access == Access::Full { "Double-click one to change it" } else { "Double-click one to change it (with full access)" };
        let cells: Rc<Vec<[String; 3]>> = Rc::new(sys.tunables.iter().map(|(k, v)| [k.clone(), v.clone(), crate::sample::tunable_description(k).to_owned()]).collect());
        let columns = vec![Column::new("Setting", 230.0), Column::new("Value", 100.0), Column::new("What it does", 320.0)];
        let (list_cells, open_cells, menu_cells) = (cells.clone(), cells.clone(), cells.clone());
        let (opened, menued) = (*me, *me);
        let list = ColumnListView::new(cx, "activity-tunables", &app.tunables_list, columns, cells.len(), move |_: &Activity, cell, g| {
            if let Some(row) = list_cells.get(cell.row) {
                cell.text(g, row[cell.column].clone());
            }
        })
        .on_open(move |row, cx| {
            if let Some(cl) = open_cells.get(*row) {
                let name = cl[0].clone();
                opened.update(cx, move |a, cx| a.tune(&name, cx));
            }
        })
        .on_context(move |&(row, at), cx| {
            let Some(cl) = menu_cells.get(row) else {
                return;
            };
            menu::context_menu(cx, Menu::new("").item("Change…", format!("tune:{}", cl[0])), at, crate::runs(menued));
        });
        out.push(tuning.caption_within(caption, inner).child(div().h(px(list_h)).flex().flex_col().child(div().flex_1().min_h_0().flex().flex_col().child(list))).into_any_element());
    }
    out
}

// ---- Graphs ----------------------------------------------------------

// Assign a shared color to the same source even when the user changes
// the order of the lines. Keep the legend and plot in the chosen order.
fn separate_lines(p: &Palette, sources: &[Source], selected: &mut [(usize, olo_theme::Rgba)]) {
    use olo_theme::Hue;

    let mut used = std::collections::HashSet::new();
    if selected.iter().all(|(_, color)| used.insert(*color)) {
        return;
    }
    // Give the overall reading priority over individual devices.
    let mut repeats: Vec<_> = selected.iter_mut().collect();
    repeats.sort_unstable_by_key(|(i, _)| {
        let source = &sources[*i];
        (source.group != Group::Main, source.key.as_str())
    });
    used.clear();
    repeats.retain(|(_, color)| !used.insert(*color));
    let paper = style::card_paper(p).1;
    used.extend([p.warning, p.failure, olo_kit::widgets::WARNING_AMBER]);
    // Try the other resource hues, then stronger shades of them. Repeat
    // that bounded set only when the graph has used every available ink.
    let mut spare = Vec::new();
    for amount in [0., 0.45] {
        for hue in [Hue::Blue, Hue::Teal, Hue::Purple, Hue::Brown, Hue::Pink, Hue::Green] {
            let ink = olo_theme::readable(olo_theme::mix(p.hue(hue), p.document_text, amount), paper, 3.0);
            if used.insert(ink) {
                spare.push(ink);
            }
        }
    }
    for ((_, target), &ink) in repeats.into_iter().zip(spare.iter().cycle()) {
        *target = ink;
    }
}

pub(super) fn line_colors(route: crate::Route, p: &Palette, sources: &[Source], indices: impl Iterator<Item = usize>) -> Vec<(usize, olo_theme::Rgba)> {
    let mut selected: Vec<_> = indices.map(|i| (i, source_color(route, p, &sources[i]))).collect();
    // A theme can give two hues the same color, as Oceanic Next
    // does for Network send and Disk write in the default graph.
    if selected.len() > 1 {
        separate_lines(p, sources, &mut selected);
    }
    selected
}

/// A ResourceGraph uses one scale for all its lines and fills the first.
fn resource_lines(app: &Activity, p: &Palette, keys: &[&str], legend: bool) -> (Vec<LegendItem>, Vec<Series>) {
    let selected = line_colors(app.route, p, &app.sources, keys.iter().filter_map(|key| app.source(key)));
    let mut items = Vec::new();
    let mut lines = Vec::with_capacity(selected.len());
    for (i, ink) in selected {
        let src = &app.sources[i];
        let line = Series::new(src.display_name(app.route), c(ink), app.history[i].clone()).fill(lines.is_empty());
        if legend {
            items.push(LegendItem { color: line.color, name: line.name.clone(), value: value(app, &src.key).into() });
        }
        lines.push(line);
    }
    (items, lines)
}

fn graph_lines(app: &Activity, p: &Palette, keys: &[String], since: f64) -> (Vec<LegendItem>, Vec<Series>) {
    let selected = line_colors(app.route, p, &app.sources, keys.iter().filter_map(|key| app.source(key)));
    // Each source scaled to its own range (its fixed top, or what it
    // shows), so CPU and memory share a graph.
    selected
        .into_iter()
        .map(|(i, ink)| {
            let src = &app.sources[i];
            let unit = src.unit;
            let top = src.max.unwrap_or_else(|| {
                let seen = app.history[i].iter().filter(|(t, _)| *t >= since).map(|(_, v)| *v).filter(|v| v.is_finite()).fold(0.0, f64::max);
                nice_ceiling(seen)
            });
            let line = Series::new(src.display_name(app.route), c(ink), app.history[i].clone()).top(top).format(move |x| unit.format(x));
            let item = LegendItem { color: line.color, name: line.name.clone(), value: value(app, &src.key).into() };
            (item, line)
        })
        .unzip()
}

/// Haiku's ActivityMonitor: graphs of whatever you choose (right-click a
/// graph to choose; add and remove graphs), sharing the window's height
/// (each card's graph as tall as the others'). In a short tile, or with
/// many cards, each keeps a legible plot and the cards scroll.
fn graphs(app: &Activity, width: f32, editable: bool, cx: &mut Cx<Activity>) -> Element {
    let p = theme::palette();
    let span = app.settings.span as f64;
    let now = app.now();
    let bar = if app.scroll.max_offset().height > px(0.5) { SCROLL_BAR } else { 0.0 };
    let inner = width - bar - 2.0 * (GAP + m::CARD_INSET);
    let mut least = 2.0 * GAP + GAP * app.settings.views.len().saturating_sub(1) as f32;
    let mut col = div().flex().flex_col().gap(px(GAP)).p(px(GAP)).size_full();
    for (v, keys) in app.settings.views.iter().enumerate() {
        let (items, s) = graph_lines(app, &p, keys, now - span);
        let lh = legend_height(inner, &items).max(FACT_ROW);
        let g = Graph::live(SharedString::from(format!("activity-view-{v}")), s, app.graph_clock()).span(span).grid(grid_for(app.settings.span)).smooth(app.settings.smooth).plain();
        let card = canvas(|g, b| style::card(g, b, &theme::palette(), false, false)).paint_key(0).absolute().inset_0();
        // (Untitled cards: what isn't graph is the same in each, so the
        // room left is shared evenly between the graphs.)
        let fixed = 2.0 * m::CARD_INSET + m::TIGHT + lh;
        let card_least = fixed + 48.0;
        least += card_least;
        col = col.child(
            div()
                .id(SharedString::from(format!("activity-view-card-{v}")))
                .relative()
                .flex()
                .flex_col()
                .flex_grow()
                .flex_basis(px(fixed))
                .min_h(px(card_least))
                .p(px(m::CARD_INSET))
                .on_mouse_down(
                    MouseButton::Right,
                    cx.listener(move |a: &mut Activity, e: &olo_kit::MouseDownEvent, cx| {
                        if !editable {
                            return;
                        }
                        let (menu, to) = (view_menu(a, v), cx.view_ref());
                        menu::context_menu(cx, menu, e.position, crate::runs(to));
                    }),
                )
                .child(card)
                .child(div().flex_1().min_h_0().child(g))
                .child(div().h(px(m::TIGHT)).flex_shrink_0())
                .child(legend_row(items, lh)),
        );
    }
    ScrollView::new(&app.scroll).border(false).auto_hide(true).background(dashboard::gutter(&p)).child(col.min_h(px(least))).into_any_element()
}

/// The context menu of graph `v`: every source, by what it's about.
fn view_menu(app: &Activity, v: usize) -> Menu {
    let shown = &app.settings.views[v];
    let item = |menu: Menu, s: &crate::sample::Source| menu.item(s.display_name(app.route), format!("toggle:{v}:{}", s.key)).checked(shown.contains(&s.key));
    let mut menu = Menu::new("");
    let groups = [
        (Group::Cpus, "Processors"),
        (Group::Frequencies, "Frequencies"),
        (Group::Disks, "Disks"),
        (Group::Network, "Network Interfaces"),
        (Group::Gpu, "GPU"),
        (Group::Pressure, tr_keyed("Resource Pressure", "Pressure")),
        (Group::Sensors, "Sensors"),
    ];
    for s in app.sources.iter().filter(|s| s.group == Group::Main) {
        menu = item(menu, s);
    }
    menu = menu.separator();
    for (g, name) in groups {
        let mut sub = Menu::new(name);
        for s in app.sources.iter().filter(|s| s.group == g) {
            sub = item(sub, s);
        }
        if !sub.items.is_empty() {
            menu = menu.submenu(sub);
        }
    }
    menu.separator().item("Add Graph", "add-graph").item("Remove Graph", format!("remove-graph:{v}")).enabled(app.settings.views.len() > 1)
}

/// What the supervisor is asked to change (on a worker: its settings
/// file).
pub enum Supervise {
    On(bool),
    Ignore(String),
    /// Lower background work: the supervisor on, and that part of it.
    Lower,
    Preferences,
}

/// Do `change`: Preferences opened, or the settings file changed on a
/// worker (the supervisor follows it).
pub fn supervise(change: Supervise) {
    if let Supervise::Preferences = change {
        if let Err(e) = olo_xdg::spawn_detached("olo-preferences performance") {
            tracing::warn!("activity: can't open Preferences: {e}");
        }
        return;
    }
    std::thread::spawn(move || {
        let edit = |s: &mut PerformanceSettings| match change {
            Supervise::On(on) => s.enabled = on,
            Supervise::Ignore(name) if !s.ignored.contains(&name) => s.ignored.push(name),
            Supervise::Lower => (s.enabled, s.priorities) = (true, true),
            Supervise::Ignore(_) | Supervise::Preferences => {}
        };
        if let Err(e) = PerformanceSettings::change(edit) {
            crate::tell(crate::Msg::Alert(crate::processes::save_error(&PerformanceSettings::path(), &e)));
        }
    });
}

/// The processors background programs are limited to (`Limited::to`), by the
/// numbers this window has for them: "CPU 5", "CPUs 12-31, 44-63".
pub fn cpus_text(to: &str) -> String {
    use olo_system::cores::{activity_numbers, format_list, parse_list};
    let numbers = activity_numbers(&parse_list(to));
    match numbers.as_slice() {
        [one] => olo_kit::tr!("CPU {}", one),
        _ => olo_kit::tr!("CPUs {}", format_list(&numbers).replace(',', ", ")),
    }
}

/// Why the supervisor lowered it, in the person's language.
pub fn why(l: &Lowered) -> String {
    match &l.started_by {
        Some(by) => olo_kit::tr!("background work started by {}", by),
        None if l.why == "a terminal's job, busy for a minute and more" => olo_kit::words::tr("a terminal’s job, busy for a minute and more").into(),
        None => of_text(&l.why).to_string(),
    }
}

/// A process the supervisor treats as background work, in a line: what was
/// done to it, and why. (The core limit is one for them all, so the card
/// above has it. The one the active window's app started has that alone.)
fn lowered_text(l: &Lowered) -> String {
    if !l.is_lowered()
        && let Some(limit) = &l.cores
    {
        return olo_kit::tr!("{} ({}): {}, as {}", l.name, l.pid, cpus_text(&limit.to), why(l)).to_string();
    }
    let unit = l.unit.as_ref().map(|u| format!(", {}", olo_kit::tr!("{} idle", u))).unwrap_or_default();
    olo_kit::tr!("{} ({}): nice {} → {}, {} scheduling, {} I/O{}, as {}", l.name, l.pid, l.nice_before, l.nice, l.policy, l.io, unit, why(l)).to_string()
}

/// Buttons in a row that wraps (`button_flow`'s).
fn buttons(row: Vec<Button>) -> Element {
    div().flex().flex_row().flex_wrap().gap(px(m::SPACING)).children(row).into_any_element()
}

/// The supervisor (Preferences ▸ Performance): whether it's on and what
/// it favours; each finding with how sure it is, why, and what can be
/// done; what it lowered; what it did lately.
fn supervisor(app: &Activity, me: &Me, inner: f32, _: &Cx<Activity>, selection: Selection) -> Vec<Element> {
    let p = theme::palette();
    let ink = style::card_ink(&p);
    let st = app.supervisor.clone();
    let mut out = Vec::new();

    if selection.wants("SupervisorStatus") {
        // On or off, and what it favours.
        let urgent = st.urgent();
        let favoured = st.favoured.as_ref().map_or_else(|| "—".to_owned(), |(pid, app_id)| format!("{app_id} ({pid})"));
        let mut rows: Vec<(String, String)> = if st.running {
            vec![
                (tr("Favored").into(), favoured),
                (
                    olo_kit::words::tr("Olo’s own").into(),
                    match st.raised.len() {
                        0 => olo_kit::words::tr("Each above everything else, as it started (rtkit)").to_owned(),
                        _ => st.raised.iter().map(|r| olo_kit::tr!("{} to nice {}", r.name, r.nice)).collect::<Vec<_>>().join(", "),
                    },
                ),
                (
                    tr("Lowered").into(),
                    match st.lowered.len() {
                        0 => tr("Nothing").to_owned(),
                        n => count(n as u64, "1 process", "{n} processes"),
                    },
                ),
                (olo_kit::words::tr("Memory free").into(), style::percent(f64::from(st.memory_available), 0)),
                (olo_kit::words::tr("Memory stalls").into(), style::percent(f64::from(st.memory_stall), 0)),
            ]
        } else {
            Vec::new()
        };
        if let Some(to) = st.limited_to.as_ref().filter(|_| st.running) {
            let after = 1 + rows.iter().position(|(name, _)| name == tr("Lowered")).unwrap_or_default();
            rows.insert(after, (tr("Core limit").into(), cpus_text(to)));
        }
        let about = if st.running {
            "Builds and other background work are lowered so the active window’s app and Olo itself stay quick; stuck processes, leaks and memory hogs are watched for."
        } else {
            "Off. Turned on, it lowers builds and other background work so the active window’s app and Olo itself stay quick, and watches for stuck processes, leaks and memory hogs."
        };
        let figure_text = if st.running { tr("On") } else { tr("Off") };
        let caption = match (st.running, urgent, st.findings.len()) {
            (false, ..) => String::new(),
            (true, 0, 0) => olo_kit::words::tr("Nothing found").to_owned(),
            (true, 0, n) => count(n as u64, "1 finding", "{n} findings"),
            (true, u, n) => format!("{}, {}", count(n as u64, "1 finding", "{n} findings"), olo_kit::tr!("{} urgent", style::thousands(u))),
        };
        let mut card = Card::new("supervisor", "Supervisor").figure(figure_text).caption_within(caption, inner).child(para(about, ink.dim)).child(div().h(px(m::SPACING)));
        if !rows.is_empty() {
            card = card.child(facts_two(rows, inner)).child(div().h(px(m::SPACING)));
        }
        let on = st.running;
        card = card.child(buttons(vec![
            Button::new(if st.running { "Turn Off" } else { "Turn On" }).enabled(!app.example_data()).on_click(move |_, _| supervise(Supervise::On(!on))),
            Button::new("Performance Preferences…").enabled(!app.example_data()).on_click(|_, _| supervise(Supervise::Preferences)),
        ]));
        out.push(card.into_any_element());
    }
    if selection.wants("SupervisorFindings") {
        // Each finding: why, how sure, and what to do.
        for f in &st.findings {
            let title = format!("{}: {}", tr(f.kind.title()), f.name);
            let since = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(f.since);
            let ago = std::time::SystemTime::now().duration_since(since).map(|d| d.as_secs_f64()).unwrap_or(0.0);
            let caption = olo_kit::tr!("{}pid {} · found {} ago", if f.urgent { format!("{} · ", tr("Urgent")) } else { String::new() }, f.pid, duration(ago));
            let alarm = c(if f.urgent { p.failure } else { p.warning });
            let mut card =
                named_card(format!("finding-{}-{}", f.pid, f.kind as u8), title, "Finding", Some(olo_kit::tr!("{}% sure", style::fixed(f64::from(f.confidence * 100.0), 0))), caption, inner)
                    .figure_ink(alarm)
                    .child(para(f.summary.clone(), ink.text))
                    .child(div().h(px(m::TIGHT)));
            for e in &f.evidence {
                card = card.child(para(format!("•  {e}"), ink.dim));
            }
            let (process, name) = (Id { pid: f.pid, start: f.start }, f.name.clone());
            let pid = f.pid;
            let (inspect, stop) = (*me, *me);
            card = card.child(div().h(px(m::SPACING))).child(buttons(vec![
                Button::new("Inspect").id(format!("finding-inspect-{pid}")).on_click(move |_, cx| inspect.update(cx, move |a, cx| a.inspect_at(process, crate::inspector::SUPERVISOR_TAB, cx))),
                Button::new("Stop Process")
                    .id(format!("finding-stop-{pid}"))
                    .enabled(!app.example_data())
                    .on_click(move |_, cx| stop.update(cx, move |a, cx| a.act(Action::Signal { process, signal: libc::SIGTERM }, cx))),
                Button::new("Ignore This Process").id(format!("finding-ignore-{pid}")).enabled(!app.example_data()).on_click(move |_, _| supervise(Supervise::Ignore(name.clone()))),
            ]));
            out.push(card.into_any_element());
        }
    }
    if selection.wants("BackgroundJobs") {
        // What it lowered.
        if st.running && !st.lowered.is_empty() {
            const SHOWN: usize = 12;
            // Each wrapped: what it is, then what was done and why.
            let mut card = Card::new("lowered", "Lowered").caption("Background work, so the rest stays quick");
            for l in st.lowered.iter().take(SHOWN) {
                card = card.child(para(lowered_text(l), ink.text));
            }
            let more = st.lowered.len().saturating_sub(SHOWN);
            if more > 0 {
                card = card.child(para(olo_kit::tr!("And {} more", more), ink.text));
            }
            out.push(card.into_any_element());
        }

        // What it did lately, newest first.
        if !st.log.is_empty() {
            const SHOWN: usize = 12;
            let rows: Vec<(String, String)> = st.log.iter().rev().take(SHOWN).map(|e| (clock(e.at as f64), lately::line(&e.text))).collect();
            out.push(Card::new("lately", "Lately").child(facts(rows, inner)).into_any_element());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hosted_charts_follow_the_palette_without_changing_the_standalone_colors() {
        use crate::Route;
        use olo_theme::Hue;

        for p in [Palette::light(), Palette::dark()] {
            let paper = style::card_paper(&p).1;
            let color = |group, key: &str| {
                let source = Source { key: key.into(), name: "Translated name".into(), group, unit: Unit::Percent, color: Hue::Red, max: None };
                let ink = source_color(Route::Example, &p, &source);
                assert_eq!(source_color(Route::Standalone, &p, &source), p.hue(Hue::Red));
                assert_eq!(source_color(Route::Live(1), &p, &source), ink);
                assert!(olo_theme::contrast(ink, paper) >= 3.0, "{key}");
                ink
            };
            for (key, hue) in [("cpu", Hue::Blue), ("memory", Hue::Purple), ("net-rx", Hue::Teal), ("disk-read", Hue::Brown), ("battery", Hue::Green)] {
                assert_eq!(color(Group::Main, key), olo_theme::readable(p.hue(hue), paper, 3.0));
            }
            assert_eq!(color(Group::Gpu, "gpu-busy"), olo_theme::readable(p.hue(Hue::Pink), paper, 3.0));
            assert_eq!(color(Group::Gpu, "gpu1-memory"), color(Group::Main, "memory"));
            assert_eq!(color(Group::Network, "net:wlan0:rx"), color(Group::Main, "net-rx"));
            assert_eq!(color(Group::Disks, "disk:sda:read"), color(Group::Main, "disk-read"));
            assert_ne!(color(Group::Main, "disk-write"), color(Group::Main, "net-tx"));
            assert_ne!(color(Group::Main, "cpu-system"), color(Group::Main, "cpu-iowait"));
        }
    }

    #[test]
    fn the_standalone_traffic_graph_distinguishes_network_send_from_disk_write() {
        let (tx, rx) = std::sync::mpsc::channel();
        Lint::new().tree_after(
            &WindowOptions::new("Activity Monitor", 406., 752.),
            |cx| {
                Page(cx.new_view(|cx| {
                    let mut app = page(Section::Graphs, cx);
                    crate::example::populate(&mut app, cx);
                    app
                }))
            },
            move |page, cx| {
                let app = page.0.read(cx);
                let p = olo_theme::looks::palette("oceanic-next", olo_theme::ThemeMode::Light);
                let keys = &app.settings.views[1];
                let (legend, lines) = graph_lines(app, &p, keys, 0.);
                let inks: Vec<_> = legend.iter().zip(lines).map(|(item, line)| (item.color, line.color)).collect();
                tx.send(inks).unwrap();
            },
        );
        let inks = rx.recv_timeout(olo_kit::lint::HANG_GUARD).unwrap();
        assert_eq!(inks.len(), 4);
        for (i, &(swatch, line)) in inks.iter().enumerate() {
            assert_eq!(swatch, line);
            assert!(!inks[..i].contains(&(swatch, line)), "two lines have the same color");
        }
    }

    #[test]
    fn resource_graph_distinguishes_cpu_from_pressure_on_the_same_scale() {
        let (tx, rx) = std::sync::mpsc::channel();
        let nodes = Lint::new().tree_after(
            &WindowOptions::new("Activity (otalk)", 720., 480.),
            |cx| Page(cx.new_view(Activity::example)),
            move |page, cx| {
                page.0.update(cx, |app, cx| {
                    let cpu = app.sources[app.source("cpu").unwrap()].clone();
                    app.take_sources(vec![Source { key: "psi-cpu".into(), name: "CPU pressure".into(), group: Group::Pressure, ..cpu }], false);
                    let pressure = app.source("psi-cpu").unwrap();
                    app.history[pressure] = app.history[app.source("cpu-iowait").unwrap()].clone();
                    let mut graph = Part { kind: "ResourceGraph".into(), key: "load".into(), ..Default::default() };
                    let keys = ["cpu", "psi-cpu"];
                    graph.props.insert("sources".into(), serde_json::json!(keys));
                    let layout = Part { kind: "MonitorModel".into(), children: vec![graph], ..Default::default() };
                    monitor::validate_monitor(&layout).unwrap();
                    app.set_composition(Some(std::sync::Arc::new(layout)), cx);
                    let p = theme::palette();
                    let (items, lines) = resource_lines(app, &p, &keys, true);
                    let (_, reversed) = resource_lines(app, &p, &["psi-cpu", "cpu"], false);
                    let colors: Vec<_> = items.iter().zip(&lines).map(|(item, line)| (item.color, line.color, line.fill, line.top)).collect();
                    tx.send((colors, reversed.into_iter().rev().map(|line| line.color).collect::<Vec<_>>())).unwrap();
                });
            },
        );
        assert!(nodes.iter().any(|n| n.role == "Heading" && n.name.as_deref() == Some("CPU")));
        let (colors, reversed) = rx.recv_timeout(olo_kit::lint::HANG_GUARD).unwrap();
        assert_eq!(colors.len(), 2);
        assert_ne!(colors[0].1, colors[1].1);
        assert_eq!(colors, [(reversed[0], reversed[0], true, None), (reversed[1], reversed[1], false, None)]);
    }

    #[test]
    fn custom_graph_distinguishes_memory_network_and_drive_sources() {
        let (tx, rx) = std::sync::mpsc::channel();
        let keys =
            ["memory", "gpu-memory", "net-rx", "net:wlan0:rx", "net:eth0:rx", "disk-read", "disk:sda:read", "disk:sdb:read", "cpu", "cpu-system", "cpu-iowait", "cpu-user", "gpu-busy", "battery"];
        Lint::new().tree_after(
            &WindowOptions::new("Activity (otalk)", 900., 620.),
            |cx| Page(cx.new_view(Activity::example)),
            move |page, cx| {
                page.0.update(cx, |app, _| {
                    let extra = [("net:wlan0:rx", "net:eth0:rx"), ("disk:sda:read", "disk:sdb:read")].map(|(old, key)| {
                        let source = app.sources[app.source(old).unwrap()].clone();
                        Source { key: key.into(), name: key.into(), ..source }
                    });
                    app.take_sources(extra.into(), false);
                    for p in [Palette::light(), Palette::dark()] {
                        let preferred = keys.map(|k| c(source_color(app.route, &p, &app.sources[app.source(k).unwrap()])));
                        let (items, lines) = graph_lines(app, &p, &keys.map(str::to_owned), 0.);
                        let colors: Vec<_> = lines.iter().map(|s| s.color).collect();
                        let legend: Vec<_> = items.iter().map(|item| item.color).collect();
                        let reversed: Vec<_> = keys.iter().rev().map(|key| (*key).to_owned()).collect();
                        let (items, lines) = graph_lines(app, &p, &reversed, 0.);
                        let reordered: Vec<_> = items.iter().zip(&lines).rev().map(|(item, line)| (item.color, line.color)).collect();
                        tx.send((preferred, legend, colors, reordered, [p.warning, p.failure, olo_kit::widgets::WARNING_AMBER].map(c))).unwrap();
                    }
                });
            },
        );
        for _ in 0..2 {
            let (preferred, legend, colors, reordered, warnings) = rx.recv_timeout(olo_kit::lint::HANG_GUARD).unwrap();
            assert_eq!(colors.len(), keys.len());
            assert_eq!(legend, colors);
            assert_eq!(reordered.len(), keys.len());
            for (i, &color) in colors.iter().enumerate() {
                assert_eq!(reordered[i], (color, color), "changed color for {}", keys[i]);
                assert!(!colors[..i].contains(&color), "duplicate color for {}", keys[i]);
                if !preferred[..i].contains(&preferred[i]) {
                    assert_eq!(color, preferred[i], "a fallback took the color for {}", keys[i]);
                }
                assert!(!warnings.contains(&color));
            }
        }
    }

    #[test]
    fn the_example_keeps_legend_colors_and_accessible_card_headings_together() {
        let (tx, rx) = std::sync::mpsc::channel();
        let nodes = Lint::new().tree_after(
            &WindowOptions::new("Activity (otalk)", 1080., 680.),
            |cx| Page(cx.new_view(Activity::example)),
            move |page, cx| {
                page.0.update(cx, |app, _| {
                    let p = Palette::dark();
                    let keys = ["cpu", "cpu-system", "memory", "cached", "net-rx", "disk-read", "gpu-busy", "battery"];
                    let items = legend_items(app, &p, &keys, &keys);
                    let matched = items.len() == keys.len() && items.iter().zip(keys).all(|(item, k)| series(app, &p, k, false).is_some_and(|s| s.color == item.color));
                    tx.send(matched).unwrap();
                });
            },
        );
        assert!(rx.recv_timeout(olo_kit::lint::HANG_GUARD).unwrap());
        for name in ["CPU", "Memory", "Network", "Disks", "GPU", "Battery"] {
            let card = nodes.iter().find(|n| n.role == "Button" && n.name.as_deref() == Some(tr(name))).unwrap();
            assert!(card.clickable && card.value.is_some());
            assert!(nodes.iter().any(|n| n.role == "Heading" && n.name == card.name && n.value == card.value));
        }
    }

    #[test]
    fn local_clock_activity_keeps_seconds_at_noon() {
        crate::test_language::in_language("ja", || {
            let moment = 12.0 * 3600.0 + 9.0;
            olo_kit::clock::set_twenty_four_hour(true);
            assert_eq!(clock(moment), "12:00:09");
            olo_kit::clock::set_twenty_four_hour(false);
            assert_eq!(clock(moment), "午後12:00:09");
        });
    }

    #[test]
    fn durations_use_the_language_of_the_window() {
        crate::test_language::in_language("ja", || {
            assert_eq!(olo_kit::tr!("{} ago", duration(0.0)), "0秒前");
            assert_eq!(duration(90_000.0), "1日 1時間");
        });
    }

    #[test]
    fn durations() {
        assert_eq!(duration(42.0), "42 seconds");
        assert_eq!(duration(61.0), "1 minute");
        assert_eq!(duration(3.0 * 3600.0 + 120.0), "3 hours, 2 minutes");
        assert_eq!(duration(2.0 * 86400.0 + 3600.0), "2 days, 1 hour");
        assert_eq!(ghz(2424.0), "2.42 GHz");
        assert_eq!(grid_for(300), 60.0);
    }

    /// What a lowered build and one the active window's app started say of
    /// themselves: the limit by this window's numbers, which are one more
    /// than the kernel's, and nothing of a nice that wasn't changed.
    #[test]
    fn the_supervisors_recent_work_is_in_the_windows_language() {
        crate::test_language::in_language("de", || {
            let nodes = Lint::new().tree_after(
                &WindowOptions::new("Activity Monitor", 1180., 790.),
                |cx| {
                    Page(cx.new_view(|cx| {
                        let mut app = page(Section::Supervisor, cx);
                        app.supervisor.log =
                            ["Lowered Open (42): background work (by its name)", "Background programs are kept to CPUs 2 and 4", "Seems stuck: Import (17), 92% sure", "newer service (33)"]
                                .map(|text| olo_protocol::performance::LogEntry { at: 10, text: text.to_owned() })
                                .into();
                        app
                    }))
                },
                |_, _| {},
            );
            let rows = nodes.iter().filter_map(|line| line.value.as_deref()).collect::<Vec<_>>().join("\n");
            for phrase in ["Priorität von Open (42) gesenkt", "CPUs 2 und 4", "Scheint zu hängen", "Import (17)", "newer service (33)"] {
                assert!(rows.contains(phrase), "missing {phrase} in {rows}");
            }
        });
    }

    #[test]
    fn what_was_done_to_background_work() {
        use olo_protocol::performance::Limited;
        let cores = Some(Limited { to: "11-30,43-62".into(), ..Default::default() });
        let cargo = Lowered { pid: 10, name: "cargo".into(), policy: "normal".into(), io: "normal".into(), why: "background work (by its name)".into(), cores, ..Default::default() };
        assert_eq!(lowered_text(&cargo), "cargo (10): CPUs 12-31, 44-63, as background work (by its name)");
        let lowered = Lowered { policy: "batch".into(), io: "idle".into(), nice: 10, ..cargo };
        assert_eq!(lowered_text(&lowered), "cargo (10): nice 0 → 10, batch scheduling, idle I/O, as background work (by its name)");
        assert_eq!(cpus_text("4"), "CPU 5");
    }

    #[test]
    fn columns_fit() {
        let w = columns(800.0, 6, 250.0, 3);
        assert_eq!(w.len(), 3);
        assert_eq!(w.iter().sum::<f32>() + 2.0 * GAP, 800.0);
        assert_eq!(columns(400.0, 6, 250.0, 3).len(), 1);
        assert_eq!(columns(800.0, 2, 250.0, 3).len(), 2);
    }

    use olo_kit::{Child, View, WindowOptions, lint::Lint};

    // Keep Activity and the inspector in child views so closing a test
    // window neither saves settings nor tells the hub to quit.
    struct Page<V: View>(Child<V>);
    impl<V: View> View for Page<V> {
        type Message = ();

        fn body(&mut self, _: &mut Cx<Self>) -> Element {
            self.0.element()
        }
    }

    fn shared(section: Section) -> crate::Shared {
        let settings = crate::Settings { section, ..Default::default() };
        crate::Shared::new(settings, crate::Route::Standalone)
    }

    fn page(section: Section, cx: &mut Cx<Activity>) -> Activity {
        let pollers = crate::Pollers { frames: std::sync::mpsc::channel().0, model_ask: std::sync::mpsc::channel().0 };
        let cpu = crate::Source { key: "cpu".into(), name: "CPU".into(), unit: Unit::Percent, color: olo_theme::Hue::Blue, max: Some(100.0), group: Group::Main };
        Activity::new(shared(section), crate::sample::Control::new(1000), [vec![cpu], vec![]], pollers, cx)
    }

    #[test]
    fn command_suggestions_waits_for_the_first_report_and_shows_off_once() {
        use olo_kit::lint;

        let _lint = Lint::new();
        let window = olo_kit::open_window(WindowOptions::new("Activity Monitor", 406., 752.), |cx| Page(cx.new_view(|cx| page(Section::Ai, cx))));
        for enabled in [None, Some(true), Some(false)] {
            if let Some(on) = enabled {
                window.update(move |v, cx| v.0.update(cx, |app, cx| app.message(crate::Msg::Model(on, None), cx)));
            }
            lint::settle(&window);
            let nodes = lint::nodes(&window);
            let status = nodes.iter().find(|n| n.role == "Heading" && n.name.as_deref() == Some(tr("Command Suggestions"))).unwrap();
            assert_eq!(status.value.as_deref(), enabled.map(|on| tr(if on { "On" } else { "Off" })));
            let caption = |text| nodes.iter().any(|n| n.role == "Label" && n.name.as_deref() == Some(tr(text)));
            assert_eq!(caption("Checking…"), enabled.is_none());
            assert_eq!(caption("Not running"), enabled == Some(true));
            assert!(!caption("Off"), "the card repeated the heading's status");
        }
        window.close();
    }

    #[test]
    fn switching_languages_in_open_graphs_matches_the_comparison() {
        use olo_kit::lint;

        crate::test_language::in_language("en", || {
            let _lint = Lint::new();
            let window = olo_kit::open_window(WindowOptions::new("Activity", 1100., 680.), |cx| {
                Page(cx.new_view(|cx| {
                    let mut app = Activity::example(cx);
                    app.configure("Graphs", &[], cx);
                    app
                }))
            });
            lint::settle(&window);
            let custom = ["gpu-busy", "cpu-system", "cpu-user", "cpu-iowait", "cpu"];
            for (language, granular) in [("de", false), ("ja", false), ("ja", true), ("de", true), ("en", true)] {
                olo_kit::words::set(language);
                window.update(move |page, cx| {
                    page.0.update(cx, |app, cx| {
                        if granular && app.layout().is_none() {
                            let mut graph = Part { kind: "ResourceGraph".into(), key: "load".into(), ..Default::default() };
                            graph.props.insert("sources".into(), serde_json::json!(custom));
                            let layout = Part { kind: "MonitorModel".into(), children: vec![graph], ..Default::default() };
                            monitor::validate_monitor(&layout).unwrap();
                            app.set_composition(Some(std::sync::Arc::new(layout)), cx);
                        }
                        cx.invalidate();
                    })
                });
                lint::settle(&window);
                let nodes = lint::nodes(&window);
                let charts: Vec<_> = nodes.iter().filter(|n| n.role == "Figure" && !n.offscreen).collect();
                let text = lint::drawn(&window, olo_kit::review::drawn_text);
                let groups = if granular { vec![Vec::from(custom.map(str::to_owned))] } else { crate::Settings::default().views };
                assert_eq!(charts.len(), groups.len());
                for (chart, keys) in charts.into_iter().zip(groups) {
                    // The comparison uses the same minute and the current catalog.
                    let mut summary = Vec::new();
                    for key in keys {
                        let s = crate::example::example_series(&key).unwrap();
                        let name = tr(s.name);
                        assert!(text.iter().any(|t| t.label == name), "missing {language} legend for {key}");
                        summary.push(format!("{}: {}", name, s.format(s.values[60])));
                    }
                    assert_eq!(chart.value.as_deref(), Some(summary.join(", ").as_str()), "{language}");
                }
            }
            window.close();
        });
    }

    #[test]
    fn graph_menu_and_plot_translate_metrics_but_keep_device_names_and_commands() {
        crate::test_language::in_language("de", || {
            let (tx, rx) = std::sync::mpsc::channel();
            let nodes = Lint::new().tree_after(
                &WindowOptions::new("Activity Monitor", 1140., 640.),
                |cx| {
                    Page(cx.new_view(|cx| {
                        let mut app = page(Section::Graphs, cx);
                        let sources = [
                            ("memory", "Used memory", Group::Main, Unit::Bytes),
                            ("net:Memory:rx", "Memory · In", Group::Network, Unit::Rate),
                            ("disk:Memory:read", "Memory · Read", Group::Disks, Unit::Rate),
                            ("gpu1-render", "Memory · Graphics", Group::Gpu, Unit::Percent),
                            ("hwmon:test:hwmon1:temp1", "Memory", Group::Sensors, Unit::Celsius),
                        ]
                        .map(|(key, name, group, unit)| Source { key: key.into(), name: name.into(), group, unit, max: None, color: olo_theme::Hue::Blue });
                        app.settings.views = vec![sources.iter().map(|s| s.key.clone()).collect()];
                        app.take_sources(sources.into(), true);
                        app
                    }))
                },
                move |page, cx| tx.send(view_menu(page.0.read(cx), 0)).unwrap(),
            );
            let menu = rx.recv_timeout(olo_kit::lint::HANG_GUARD).unwrap();
            let chart = nodes.iter().find(|n| n.role == "Figure").and_then(|n| n.value.as_deref()).unwrap();
            for (key, name) in [
                ("memory", "Belegter Speicher"),
                ("net:Memory:rx", "Memory · Empfangen"),
                ("disk:Memory:read", "Memory · Gelesen"),
                ("gpu1-render", "Memory · Grafik"),
                ("hwmon:test:hwmon1:temp1", "Memory"),
            ] {
                let item = menu.find_action(&format!("toggle:0:{key}")).unwrap();
                assert!(item.checked);
                assert_eq!(item.label.as_str(), name);
                assert!(chart.contains(&format!("{name}: ")), "{chart}");
            }
        });
    }

    #[test]
    fn switching_languages_in_an_open_monitor_updates_both_search_fields() {
        use olo_kit::lint;

        crate::test_language::in_language("en", || {
            let _lint = Lint::new();
            let window = olo_kit::open_window(WindowOptions::new("Activity Monitor", 1280., 760.), |cx| Page(cx.new_view(|cx| page(Section::Processes, cx))));
            lint::settle(&window);
            for (language, section, name, hint) in [
                ("en", Section::Processes, "Search: name, command, user:, state:, kind:", "Search: name"),
                ("de", Section::Processes, "Suche: Name, Befehl, user:, state:, kind:", "Suche: Name"),
                ("de", Section::Network, "Suchen", "Adresse, Port"),
                ("en", Section::Network, "Search", "Address, port"),
            ] {
                window.update(move |v, cx| {
                    // A desktop language change refreshes every view, including existing fields.
                    if olo_kit::words::set(language) {
                        cx.refresh();
                    }
                    v.0.update(cx, |app, cx| {
                        app.settings.section = section;
                        cx.invalidate();
                    })
                });
                lint::until_drawn(&window, name, move |_, cx| olo_kit::agent::tree(cx).nodes.iter().any(|n| n.role == "TextInput" && n.name.as_deref() == Some(name)));
                let (title, text) = lint::drawn(&window, |cx| (cx.window_title(), olo_kit::review::drawn_text(cx)));
                assert_eq!(title.as_str(), if language == "de" { "Aktivitätsanzeige" } else { "Activity Monitor" });
                assert!(text.iter().any(|line| line.label.starts_with(hint)), "missing {hint}");
            }
            window.close();
        });
    }

    #[test]
    fn switching_languages_keeps_the_graphs_readings_and_device_names() {
        use olo_kit::lint;

        crate::test_language::in_language("en", || {
            let _lint = Lint::new();
            let window = olo_kit::open_window(WindowOptions::new("Activity Monitor", 1100., 620.), |cx| {
                Page(cx.new_view(|cx| {
                    let mut app = page(Section::Graphs, cx);
                    let sources = [
                        ("cpu-system", "System time", Group::Main, Unit::Percent),
                        ("disk:Memory:read", "Memory · Read", Group::Disks, Unit::Rate),
                        ("hwmon:test:hwmon0:temp1", "Memory", Group::Sensors, Unit::Celsius),
                        ("hwmon:nvme:hwmon1:temp1", "Composite", Group::Sensors, Unit::Celsius),
                    ];
                    app.settings.views = vec![sources.iter().map(|(key, ..)| (*key).to_owned()).collect()];
                    app.settings.smooth = false;
                    app.take_sources(
                        sources.into_iter().map(|(key, name, group, unit)| Source { key: key.into(), name: name.into(), group, unit, color: olo_theme::Hue::Blue, max: None }).collect(),
                        true,
                    );
                    app.take_sample(crate::sample::Sample { at: 0., values: vec![12.5, 2048., 42., 31.], system: Box::default(), processes: None, connections: None }, true, cx);
                    app
                }))
            });
            for (language, cpu, disk, rate) in
                [("en", "System time", "Memory · Read", "2.0 KB/s"), ("de", "Systemzeit", "Memory · Gelesen", "2,0 KB/s"), ("en", "System time", "Memory · Read", "2.0 KB/s")]
            {
                window.with(move |cx| {
                    olo_kit::words::set(language);
                    cx.refresh();
                });
                let text = lint::drawn(&window, olo_kit::review::drawn_text);
                let ssd = if language == "de" { "SSD-Temperatur" } else { "SSD temperature" };
                for word in [cpu, disk, rate, "Memory", ssd] {
                    assert!(text.iter().any(|line| line.label == word), "missing {word} in {language}");
                }
                let entries = lint::drawn(&window, |cx| cx.update_main_view(|page: &mut Page<Activity>, cx| view_menu(page.0.read(cx), 0).entries("olo.activity").entries).unwrap());
                for (key, name) in [("cpu-system", cpu), ("disk:Memory:read", disk), ("hwmon:test:hwmon0:temp1", "Memory"), ("hwmon:nvme:hwmon1:temp1", ssd)] {
                    let command = format!("toggle:0:{key}");
                    let entry = entries.iter().find(|item| item.command == command).unwrap();
                    assert!(entry.checked);
                    assert_eq!(entry.label, name);
                }
            }
            window.close();
        });
    }

    fn process(id: Id, name: &str, cpu: f64) -> crate::sample::Proc {
        crate::sample::Proc {
            pid: id.pid,
            ppid: 1,
            kernel_thread: Some(false),
            name: name.into(),
            user: "test".into(),
            uid: 1,
            cpu,
            memory: 1024,
            threads: 1206,
            state: 'R',
            nice: 0,
            cpu_time: 0.0,
            started: 0.0,
            start: id.start.unwrap(),
            read: None,
            written: None,
            sent: None,
            received: None,
            gpus: vec![],
            command: String::new(),
            program: Default::default(),
        }
    }

    #[test]
    fn process_kind_filters_use_the_sampled_kernel_flag() {
        let mut lint = Lint::new();
        for (query, programs) in [("kind:program", true), ("kind:kernel", false)] {
            let nodes = lint.tree_after(
                &WindowOptions::new("Activity Monitor", 1000., 620.),
                move |cx| {
                    Page(cx.new_view(move |cx| {
                        let mut app = page(Section::Processes, cx);
                        app.settings.tree = false;
                        app.settings.search = query.into();
                        let parent = process(Id::new(2, 5), "Launcher", 0.);
                        let child = crate::sample::Proc { ppid: 2, ..process(Id::new(230, 7), "PulseTest", 1.) };
                        let kernel = crate::sample::Proc { kernel_thread: Some(true), memory: 0, ..process(Id::new(231, 8), "Worker", 0.) };
                        app.processes = vec![parent, child, kernel];
                        app
                    }))
                },
                |_, _| {},
            );
            let listed = |name: &str| nodes.iter().any(|n| n.role == "Row" && n.name.as_deref().is_some_and(|s| s.contains(name)));
            assert_eq!((listed("Launcher"), listed("PulseTest"), listed("Worker")), (programs, programs, !programs), "{query}");
        }
    }

    #[test]
    fn a_folded_process_copies_only_ids_kept_by_the_search() {
        use olo_kit::{clipboard, lint, menu};

        let home = crate::test_dir::new("activity-copy-");
        if lint::own_program_with("sections::tests::a_folded_process_copies_only_ids_kept_by_the_search", |child| {
            child.env("OLO_HEADLESS", "1").env_remove("WAYLAND_DISPLAY").env_remove(olo_protocol::SOCKET_ENV);
            for name in ["HOME", "XDG_RUNTIME_DIR", "XDG_CONFIG_HOME", "XDG_STATE_HOME", "XDG_DATA_HOME", "XDG_CACHE_HOME"] {
                child.env(name, home.path());
            }
        })
        .is_some()
        {
            return;
        }
        let mut windows = Lint::new();
        let window = olo_kit::open_window(WindowOptions::new("Activity Monitor", 1000., 620.), |cx| {
            Page(cx.new_view(|cx| {
                let mut app = page(Section::Processes, cx);
                let mut child = process(Id::new(43, 2), "Unrelated", 3.);
                let mut branch = process(Id::new(44, 3), "Worker", 2.);
                let mut leaf = process(Id::new(45, 4), "Build", 1.);
                child.ppid = 42;
                branch.ppid = 42;
                leaf.ppid = 44;
                let parent = process(Id::new(42, 1), "Manager", 4.);
                app.settings.tree = true;
                app.collapsed.insert(parent.id());
                app.processes = vec![parent, child, branch, leaf];
                app
            }))
        });
        let copy = |query: &'static str| {
            window.update(move |v, cx| v.0.update(cx, |app, cx| app.search.update(cx, |field, cx| field.choose(query, cx))));
            let at = lint::drawn(&window, |cx| cx.update_main_view(|v: &mut Page<Activity>, cx| v.0.read(cx).list.row_bounds(0).center()).unwrap());
            for down in [true, false] {
                lint::drawn(&window, move |cx| cx.headless_button(at, MouseButton::Right, down)).recv_timeout(lint::HANG_GUARD).unwrap();
            }
            lint::drawn(&window, |cx| {
                let menu = menu::shown(cx).expect("the process menu");
                let copy = menu.items.iter().find_map(|item| match item {
                    menu::MenuItem::Action(a) if a.command.starts_with("copy-pid:") => Some(a.command.as_str()),
                    _ => None,
                });
                assert!(menu::choose_shown(cx, copy.expect("Copy Process IDs")));
            });
            lint::drawn(&window, |_| ());
            let (tx, rx) = std::sync::mpsc::channel();
            clipboard::paste_item(move |item| tx.send(item.and_then(|i| i.text())).unwrap());
            rx.recv_timeout(lint::HANG_GUARD).unwrap().expect("the copied process IDs")
        };
        assert_eq!(copy("pid:45"), "42\n44\n45");
        assert_eq!(copy("Manager"), "42");
        assert_eq!(copy(""), "42\n43\n44\n45");

        // After a reload the table draws before the sampler returns.
        // Only the original parent should still be folded and selected.
        let saved = lint::drawn(&window, |cx| cx.update_main_view(|v: &mut Page<Activity>, cx| v.0.update(cx, |app, cx| app.save_state(cx))).unwrap());
        window.close();
        for (start, same) in [(1, true), (9, false)] {
            let saved = saved.clone();
            let nodes = windows.tree_after(
                &WindowOptions::new("Activity Monitor", 1000., 620.),
                move |cx| {
                    Page(cx.new_view(|cx| {
                        let mut app = page(Section::Processes, cx);
                        app.settings.tree = true;
                        app.saved_processes = saved.clone();
                        app
                    }))
                },
                move |v, cx| {
                    v.0.update(cx, |app, cx| {
                        let parent = process(Id::new(42, start), "Manager", 4.);
                        let mut child = process(Id::new(43, 2), "Worker", 3.);
                        child.ppid = 42;
                        let sample = crate::Sample { processes: Some(vec![parent, child]), ..Default::default() };
                        app.message(crate::Msg::Sample(Box::new(sample), false), cx);
                    })
                },
            );
            let rows: Vec<_> = nodes.iter().filter(|n| n.role == "Row").collect();
            assert_eq!(rows.len(), if same { 1 } else { 2 });
            assert_eq!(rows.iter().any(|row| row.selected == Some(true)), same);
        }
    }

    /// Whether Quit can be pressed.
    fn can_quit(nodes: &[olo_kit::commands::UiNode]) -> bool {
        nodes.iter().find(|n| n.role == "Button" && n.name.as_deref() == Some(tr("Quit"))).unwrap().enabled
    }

    /// A process chosen in the list ends, and the next sample has another by
    /// its number: that one isn't chosen, and Quit isn't for it.
    #[test]
    fn a_choice_does_not_pass_to_the_next_process_with_the_number() {
        for (start, stays) in [(8812, true), (9000, false)] {
            let nodes = Lint::new().tree_after(
                &WindowOptions::new("Activity Monitor", 1000.0, 620.0),
                |cx| {
                    Page(cx.new_view(|cx| {
                        let mut app = page(Section::Processes, cx);
                        app.processes = vec![process(Id::new(1001, 8812), "shown", 1.0)];
                        app.selected = vec![Id::new(1001, 8812)];
                        app
                    }))
                },
                move |view, cx| {
                    view.0.update(cx, |app, cx| {
                        let sample = crate::Sample { processes: Some(vec![process(Id::new(1001, start), "listed", 1.0)]), ..Default::default() };
                        app.message(crate::Msg::Sample(Box::new(sample), false), cx);
                    })
                },
            );
            assert!(nodes.iter().any(|n| { n.role == "Row" && n.name.as_deref().is_some_and(|name| name.contains("listed")) }));
            assert_eq!(can_quit(&nodes), stays, "started at {start}");
        }
    }

    /// The same of an inspector: its process has quit, and what it says and
    /// does isn't about the one that has the number now.
    #[test]
    fn an_inspector_does_not_pass_to_the_next_process_with_the_number() {
        use crate::inspector::{Inspector, Msg, Seen};

        for (start, stays) in [(8812, true), (9000, false)] {
            let id = Id::new(42, 8812);
            let nodes = Lint::new().tree_after(
                &WindowOptions::new("Example", 950.0, 620.0),
                move |cx| Page(cx.new_view(|cx| Inspector::new(id, "Example".into(), 0, shared(Section::Processes), None, cx))),
                move |view, cx| {
                    view.0.update(cx, |v, cx| {
                        let seen = Seen::of(&[process(Id::new(42, start), "listed", 1.0)], &Default::default(), id);
                        v.message(Msg::Seen(Box::new(seen)), cx);
                    })
                },
            );
            assert_eq!(nodes.iter().any(|n| n.name.as_deref() == Some("Process 42 has quit")), !stays, "started at {start}");
            assert_eq!(can_quit(&nodes), stays, "started at {start}");
        }
    }

    /// An inspector for a process that had quit before it opened (from the
    /// supervisor's alert, say) never knew which that was; another's process
    /// quits while it is open. Another process has the number by now. The
    /// Process menu offers nothing to do, and neither what it offered before
    /// nor an agent's words reach that other process. One that is there and
    /// whose details couldn't be read this time hasn't quit.
    #[test]
    fn the_process_menu_of_one_that_has_quit_reaches_no_other() {
        use crate::inspector::{Inspector, Msg, Seen};
        use olo_kit::{Menu, MenuItem, lint, menu};
        use std::{os::unix::process::ExitStatusExt as _, process::Stdio};

        fn offered(menu: &Menu) -> Vec<String> {
            let of = |item: &MenuItem| match item {
                MenuItem::Action(a) if a.enabled => vec![a.command.to_string()],
                MenuItem::Submenu(menu) => offered(menu),
                _ => vec![],
            };
            menu.items.iter().flat_map(of).collect()
        }

        let _lint = Lint::new();
        let mut found = Vec::new();
        for who in ["there", "unread", "never found", "quit"] {
            let mut child = std::process::Command::new("cat").stdin(Stdio::piped()).stdout(Stdio::null()).spawn().unwrap();
            let now = Id::now(child.id() as i32);
            let pid = now.pid;
            let id = match who {
                "there" | "unread" => now,
                "never found" => Id { pid, start: None },
                _ => Id::new(pid, now.start.unwrap() - 1),
            };
            let window =
                olo_kit::open_window(WindowOptions::new("Example", 950.0, 620.0), move |cx| Page(cx.new_view(|cx| Inspector::new(id, "Example".into(), 0, shared(Section::Processes), None, cx))));
            lint::settle(&window);
            window.update(move |view, cx| {
                let seen = Seen::of(&[process(now, "listed", 1.0)], &Default::default(), id);
                view.0.update(cx, |v, cx| {
                    v.message(Msg::Seen(Box::new(seen)), cx);
                    if who == "unread" {
                        v.message(Msg::Details(Err("Too many open files".into())), cx);
                    }
                });
            });
            // (As a click on its title opens it: outside every view.)
            let (tell, told) = std::sync::mpsc::channel();
            window.with(move |cx| {
                assert!(menu::open_bar_menu_titled(cx, tr("Process")), "the bar has no Process menu");
                tell.send(menu::open_menus(cx).first().map(offered)).unwrap();
                menu::put_away(cx);
            });
            let offers = told.recv_timeout(std::time::Duration::from_secs(75)).expect("hang guard waiting for the Process menu").unwrap();
            let mut commands = vec![format!("signal:{pid}:{}", libc::SIGTERM), format!("nice:{pid}:19")];
            if id != now {
                commands.extend(offers.iter().cloned());
                commands.extend([format!("signal:{id}:{}", libc::SIGTERM), "quit-process".into()]);
            }
            window.update(move |view, cx| view.0.update(cx, |v, cx| commands.iter().for_each(|command| assert!(v.command(command, cx)))));
            lint::settle(&window);
            let nodes = lint::nodes(&window);
            window.close();
            let offers = !offers.is_empty();
            drop(child.stdin.take());
            let signalled = child.wait().unwrap().signal().is_some();
            found.push((who, offers, signalled, nodes.iter().any(|n| n.name.as_deref() == Some(&format!("Process {pid} has quit")))));
        }
        assert_eq!(
            found,
            [("there", true, true, false), ("unread", true, true, false), ("never found", false, false, true), ("quit", false, false, true)],
            "(who, its menu offers something, the process with the number was signalled, it is said to have quit)"
        );
    }

    /// An inspector's process has quit, and no sample and no details have
    /// said so yet. What an agent asks of it by the number alone goes to the
    /// app as that process's, with when it started. By the number the app
    /// would take the process that has it now, and end that one.
    #[test]
    fn an_inspector_tells_the_app_which_process_it_means() {
        use crate::inspector::Inspector;
        use olo_kit::lint;
        use std::sync::mpsc;

        if lint::own_program("sections::tests::an_inspector_tells_the_app_which_process_it_means").is_some() {
            return;
        }
        let (tell, told) = mpsc::channel();
        let (opened, opens) = mpsc::channel();
        let _ended = lint::program_that_ends(move |app| {
            olo_kit::message_handler(app, move |message, _| {
                if let Ok(message) = message.downcast::<crate::Msg>()
                    && let crate::Msg::Command(command) = *message
                {
                    tell.send(command).unwrap();
                }
            });
            let window = olo_kit::open_window(WindowOptions::new("Example", 950.0, 620.0), |cx| {
                Page(cx.new_view(|cx| Inspector::new(Id::new(42, 8812), "Example".into(), 0, shared(Section::Processes), None, cx)))
            });
            opened.send(window).unwrap();
        });
        let window = opens.recv_timeout(lint::HANG_GUARD).unwrap();
        let reaches = |command: &'static str| {
            window.update(move |view, cx| view.0.update(cx, |v, cx| assert!(v.command(command, cx))));
            told.recv_timeout(lint::HANG_GUARD).expect("hang guard waiting for the command to reach the app")
        };
        // (Another process is named as it was: the app knows which it lists.)
        let asked = ["quit:42", "force-quit:42,40", "force-quit:40@7,42", "copy-pid:42", "copy-command:42", "show-program:42", "quit:42@9000", "section:cpu"];
        let reached = ["quit:42@8812", "force-quit:42@8812,40", "force-quit:40@7,42@8812", "copy-pid:42@8812", "copy-command:42@8812", "show-program:42@8812", "quit:42@9000", "section:cpu"];
        assert_eq!(asked.map(reaches), reached);
    }

    #[test]
    fn the_sidebar_and_network_totals_fit_in_german() {
        crate::test_language::in_language("de", || {
            let _lint = Lint::new();
            let window = olo_kit::open_window(WindowOptions::new("Activity Monitor", 1000., 620.), |cx| {
                Page(cx.new_view(|cx| {
                    let mut app = page(Section::Network, cx);
                    let source = |key: &str, unit| crate::Source { key: key.into(), name: key.into(), unit, color: olo_theme::Hue::Blue, max: None, group: Group::Main };
                    app.take_sources(vec![source("memory", Unit::Bytes), source("net:eth0:rx", Unit::Rate), source("net:eth0:tx", Unit::Rate)], false);
                    let memory = app.source("memory").unwrap();
                    Rc::make_mut(&mut app.history[memory]).push_back((1., 12.5 * 1024_f64.powi(3)));
                    app.system.interfaces.push(crate::sample::Interface { name: "eth0".into(), received: 8192, sent: 1024, ..Default::default() });
                    app
                }))
            });
            let text = olo_kit::lint::drawn(&window, olo_kit::review::drawn_text);
            window.close();
            let labels: Vec<_> = text.iter().map(|line| line.label.as_str()).collect();
            for label in ["Arbeitsspeicher", "12,5 GB", "Insgesamt empfangen", "Insgesamt gesendet"] {
                assert!(labels.contains(&label), "{label}: {labels:?}");
            }
        });
    }

    #[test]
    fn display_timings_use_the_same_unit_as_the_refresh_interval() {
        crate::test_language::in_language("ru", || {
            let nodes = Lint::new().tree_after(
                &WindowOptions::new("Activity Monitor", 1080., 720.),
                |cx| {
                    Page(cx.new_view(|cx| {
                        let mut app = page(Section::Displays, cx);
                        app.route = crate::Route::Example;
                        app.displays = crate::demo_frames();
                        app
                    }))
                },
                |_, _| {},
            );
            for (name, amount) in [("Refresh", "16,7 мс"), ("Drawing", "4,9 мс"), ("Pacing", "6,9 мс")] {
                let line = nodes.iter().find(|n| n.name.as_deref() == Some(tr(name))).and_then(|n| n.value.as_deref()).unwrap();
                assert!(line.contains(amount) && !line.contains(" ms"), "{line}");
            }
        });
    }

    #[test]
    fn scanout_reasons_follow_the_display_language() {
        crate::test_language::in_language("de", || {
            let nodes = Lint::new().tree_after(
                &WindowOptions::new("Activity Monitor", 1080., 720.),
                |cx| {
                    Page(cx.new_view(|cx| {
                        let mut app = page(Section::Displays, cx);
                        app.route = crate::Route::Example;
                        app.displays = crate::demo_frames();
                        app.displays[1].scanout = "Future driver (42)".into();
                        app
                    }))
                },
                |_, _| {},
            );
            let rows: Vec<_> = nodes.iter().filter(|n| n.name.as_deref() == Some(tr("Scan-out"))).filter_map(|n| n.value.as_deref()).collect();
            assert!(rows.iter().any(|line| line.contains("1 überlappt") && line.contains("6 nicht versucht")), "{rows:?}");
            assert!(rows.contains(&"Future driver (42)"), "{rows:?}");
        });
    }

    #[test]
    fn locale_figures_in_sidebar_graph_and_sorted_process_list() {
        crate::test_language::in_language("de", || {
            let mut lint = Lint::new();
            let nodes = lint.tree_after(
                &WindowOptions::new("Activity Monitor", 1000.0, 620.0),
                |cx| {
                    Page(cx.new_view(|cx| {
                        let mut app = page(Section::Processes, cx);
                        app.settings.tree = false;
                        app.settings.sort = Some((3, true));
                        app.processes = [(1001, "High", 10.5), (1002, "Low", 2.5)].map(|(pid, name, cpu)| process(Id::new(pid, 0), name, cpu)).into();
                        Rc::make_mut(&mut app.history[0]).push_back((1.0, 7.0));
                        assert_eq!(sidebar_value(&app, Section::Cpu), "7 %");
                        assert_eq!(Unit::Load.format(1.5), "1,50");
                        assert_eq!(Unit::Rate.format(1536.0), "1,5 KB/s");
                        app
                    }))
                },
                |_, _| {},
            );
            let rows: Vec<_> = nodes.iter().filter(|n| n.role == "Row").filter_map(|n| n.name.as_deref()).filter(|s| s.contains("High") || s.contains("Low")).collect();
            assert_eq!(rows.len(), 2, "{rows:?}");
            assert!(rows[0].contains("1002") && rows[0].contains("2,5") && rows[0].contains("1.206") && rows[1].contains("10,5"), "{rows:?}");
            let nodes = lint.tree_after(
                &WindowOptions::new("Activity Monitor", 1000.0, 620.0),
                |cx| {
                    Page(cx.new_view(|cx| {
                        let mut app = page(Section::Network, cx);
                        app.system.interfaces.push(crate::sample::Interface { name: "eth0".into(), mtu: 1500, ..Default::default() });
                        app
                    }))
                },
                |_, _| {},
            );
            assert!(nodes.iter().any(|n| n.name.as_deref().is_some_and(|s| s.contains("MTU 1500"))));
            olo_kit::words::set("ja");
            assert_eq!(Unit::Percent.format(7.5), "7.5%");
            assert_eq!(Unit::Bytes.format(0.0), "0バイト");
            assert_eq!(Unit::Count.format(1206.0), "1,206");
        });
    }

    #[test]
    fn german_battery_facts_distinguish_power_from_energy() {
        crate::test_language::in_language("de", || {
            let mut lint = Lint::new();
            let nodes = lint.tree_after(
                &WindowOptions::new("Activity Monitor", 900.0, 620.0),
                |cx| {
                    Page(cx.new_view(|cx| {
                        let mut app = page(Section::Sensors, cx);
                        app.sources.push(crate::Source { key: "battery".into(), name: "Battery".into(), unit: Unit::Percent, color: olo_theme::Hue::Green, max: Some(100.0), group: Group::Sensors });
                        app.system.battery = Some(crate::sample::Battery { status: "Charging".into(), cycles: 13, watts: 5.0, ..Default::default() });
                        app
                    }))
                },
                |_, _| {},
            );
            for name in ["Jetzt", "Zyklen", "Leistung", "Spannung"] {
                assert!(nodes.iter().any(|n| n.name.as_deref() == Some(name)), "{name}");
            }
            assert!(nodes.iter().any(|n| n.value.as_deref() == Some("Wird geladen")));
        });
    }

    #[test]
    fn german_inspector_translates_tabs_and_access_but_keeps_command_text() {
        use crate::inspector::{Inspector, Msg};

        crate::test_language::in_language("de", || {
            let mut lint = Lint::new();
            let nodes = lint.tree_after(
                &WindowOptions::new("Example", 950.0, 620.0),
                |cx| Page(cx.new_view(|cx| Inspector::new(Id::new(42, 8812), "Example".into(), 0, shared(Section::Processes), None, cx))),
                |view, cx| {
                    view.0.update(cx, |v, cx| {
                        let details = crate::Details {
                            command: vec!["Parent".into()],
                            status: vec![("voluntary_ctxt_switches".into(), "31".into()), ("nonvoluntary_ctxt_switches".into(), "7".into())],
                            ..Default::default()
                        };
                        v.message(Msg::Details(Ok(Box::new(details))), cx);
                    })
                },
            );
            for name in ["Offene Dateien", "Ressourcen", "Kontextwechsel"] {
                assert!(nodes.iter().any(|n| n.name.as_deref() == Some(name)), "{name}");
            }
            for value in ["Braucht Vollzugriff", "Parent", "31 freiwillig, 7 erzwungen"] {
                assert!(nodes.iter().any(|n| n.value.as_deref() == Some(value)), "{value}");
            }
        });
    }

    #[test]
    fn narrow_inspector_shows_the_list_below_the_translated_menu() {
        use crate::inspector::{Inspector, Msg};

        crate::test_language::in_language("de", || {
            let mut lint = Lint::new();
            let nodes = lint.tree_after(
                &WindowOptions::new("Example", 460.0, 720.0),
                |cx| Page(cx.new_view(|cx| Inspector::new(Id::new(42, 8812), "Example".into(), 4, shared(Section::Processes), None, cx))),
                |view, cx| {
                    view.0.update(cx, |v, cx| {
                        let details = crate::Details { environment: Some(vec![("LANG".into(), "C".into())]), ..Default::default() };
                        v.message(Msg::Details(Ok(Box::new(details))), cx);
                    })
                },
            );
            let menu = nodes.iter().find(|n| n.role == "ComboBox" && n.value.as_deref() == Some("Umgebung")).unwrap();
            let row = nodes.iter().find(|n| n.role == "Row" && n.name.as_deref().is_some_and(|name| name.contains("LANG"))).unwrap();
            let scroll = nodes.iter().find(|n| n.name.as_deref() == Some(olo_kit::words::tr("Scroll Left"))).unwrap();
            assert!(menu.y + menu.height <= row.y && row.y + row.height <= scroll.y);
        });
    }

    fn resources(width: f32, height: f32) -> Vec<olo_kit::commands::UiNode> {
        use crate::inspector::{Inspector, Msg, Seen};

        Lint::new().tree_after(
            &WindowOptions::new("Example", width, height),
            |cx| Page(cx.new_view(|cx| Inspector::new(Id::new(42, 8812), "Example".into(), 5, shared(Section::Processes), Some(Seen { cores: 64, ..Default::default() }), cx))),
            |view, cx| {
                view.0.update(cx, |v, cx| {
                    let limits = ["seconds", "bytes", "processes", "files", "locks", "signals", "us", "ticks"].map(|units| crate::details::Limit {
                        name: "Max cpu time".into(),
                        units: units.into(),
                        soft: "1024".into(),
                        ..Default::default()
                    });
                    v.message(Msg::Details(Ok(Box::new(crate::Details { limits: limits.into(), oom_score: Some(666), ..Default::default() }))), cx);
                })
            },
        )
    }

    #[test]
    fn resources_translate_known_units_but_keep_byte_values_and_unknown_units() {
        crate::test_language::in_language("de", || {
            let nodes = resources(900.0, 780.0);
            assert!(nodes.iter().any(|n| n.name.as_deref() == Some("Wert 666 von 2.000")));
            let rows: Vec<_> = nodes.iter().filter(|n| n.role == "Row").filter_map(|n| n.name.as_deref()).collect();
            for unit in ["Sekunden", "Prozesse", "Dateien", "Sperren", "Signale", "µs", "ticks"] {
                assert!(rows.iter().any(|row| row.ends_with(unit)), "{unit}: {rows:?}");
            }
            assert!(rows.iter().any(|row| row.contains("1,0 KB") && !row.ends_with("Byte")), "{rows:?}");
        });
    }

    #[test]
    fn resources_separate_memory_from_affinity_and_leave_room_for_limits() {
        // At the default English size all 64 cores fit above Apply.
        let nodes = resources(666.0, 520.0);
        let apply = nodes.iter().find(|n| n.name.as_deref() == Some(tr("Apply"))).unwrap();
        let cores = nodes.iter().filter(|n| n.role == "CheckBox" && n.height >= m::MARK_ROW && n.y + n.height + m::TIGHT <= apply.y);
        assert_eq!(cores.count(), 64);

        for (width, height) in [(740.0, 520.0), (349.0, 720.0), (618.0, 361.0), (1254.0, 225.0)] {
            let nodes = resources(width, height);
            let button = nodes.iter().find(|n| n.name.as_deref() == Some(tr("Apply"))).unwrap();
            let memory = nodes.iter().find(|n| n.role == "ComboBox" && n.name.as_deref() == Some(olo_kit::words::label_name(tr("Out of memory:")))).unwrap();
            let first = nodes.iter().find(|n| n.role == "CheckBox" && n.name.as_deref() == Some("1")).unwrap();
            if memory.x > button.x + button.width {
                assert!((first.y + first.height / 2.0 - memory.y - memory.height / 2.0).abs() < 1.0, "{width} pt");
            } else {
                assert!(memory.y >= button.y + button.height + m::SECTION, "{width} pt");
            }
            assert!(nodes.iter().any(|n| n.role == "Row" && n.y > memory.y && n.y + n.height < height), "{width} pt");
        }
    }

    #[test]
    fn tuning_shows_a_table_only_when_settings_are_readable() {
        let mut lint = Lint::new();
        for width in [407.0, 1000.0] {
            for rows in [0, 3] {
                let nodes = lint.tree_after(
                    &WindowOptions::new("Activity Monitor", width, 750.0),
                    move |cx| {
                        Page(cx.new_view(|cx| {
                            let mut app = page(Section::System, cx);
                            app.system.tunables = crate::sample::TUNABLES.iter().take(rows).map(|(k, _)| (k.to_string(), "60".into())).collect();
                            app
                        }))
                    },
                    |page, cx| page.0.update(cx, |app, cx| app.scroll.scroll_to_bottom(cx)),
                );
                let named = |s| nodes.iter().any(|n| n.name.as_deref() == Some(tr(s)));
                assert!(named("Tuning"), "{width} pt");
                assert_eq!(named("Setting"), rows != 0, "{width} pt, {rows} rows");
                assert_eq!(named("None just now"), rows == 0);
                for &(key, _) in &crate::sample::TUNABLES[..rows] {
                    assert!(nodes.iter().any(|n| n.role == "Row" && n.name.as_deref().is_some_and(|text| text.contains(key))), "{width} pt, {key}");
                }
            }
        }
    }

    #[test]
    fn overview_keeps_one_gutter_around_the_cards_with_or_without_the_sidebar() {
        let mut lint = Lint::new();
        let threshold = crate::SIDEBAR_WIDTH + crate::CONTENT_LEAST;
        for (width, sidebar) in [(crate::MIN_WIDTH, false), (407., false), (threshold - 1., false), (threshold, true), (618., true), (1254., true)] {
            let nodes = lint.tree_after(&WindowOptions::new("Activity", width, 560.), |cx| Page(cx.new_view(Activity::example)), |_, _| {});
            let overview = nodes.iter().find(|n| n.role == "ListItem" && n.name.as_deref() == Some(tr("Overview")));
            let cpu = nodes.iter().find(|n| n.role == "Button" && n.name.as_deref() == Some(tr("CPU"))).unwrap();
            if sidebar {
                assert_eq!(overview.unwrap().x, 0.);
                assert_eq!(cpu.x, crate::SIDEBAR_WIDTH + GAP);
                assert_eq!(cpu.y, m::LABEL_ROW + GAP);
            } else {
                assert!(overview.is_none());
                let menu = nodes.iter().find(|n| n.role == "ComboBox" && n.name.as_deref() == Some(tr("Section"))).unwrap();
                assert!(menu.x >= m::SPACING && menu.y + menu.height < cpu.y);
                assert_eq!(cpu.x, GAP);
            }
            let right = nodes.iter().filter(|n| n.role == "Button" && n.y == cpu.y).map(|n| n.x + n.width).fold(0., f32::max);
            assert_eq!(right + GAP + SCROLL_BAR, width);
        }
    }

    #[test]
    fn overview_keeps_the_first_graph_visible_in_a_short_tile() {
        let mut lint = Lint::new();
        for (width, height) in [(crate::MIN_WIDTH, crate::MIN_HEIGHT), (408.0, crate::MIN_HEIGHT), (360.0, 560.0)] {
            let nodes = lint.tree_after(&WindowOptions::new("Activity", width, height), |cx| Page(cx.new_view(Activity::example)), |_, _| {});
            let graph = nodes.iter().find(|n| n.role == "Figure" && n.name.as_deref() == Some("Graph") && !n.offscreen).unwrap();
            assert!(graph.clickable && graph.height >= MINI_GRAPH);
            // Page leaves out the menu bar that OTalk puts above Activity.
            assert!(graph.y + graph.height + m::TIGHT + m::MENU_BAR_HEIGHT <= height - m::WINDOW_INSET, "{width} by {height}");
            if height > crate::MIN_HEIGHT {
                let cpu = nodes.iter().find(|n| n.role == "Button" && n.name.as_deref() == Some(tr("CPU"))).unwrap();
                assert_eq!(cpu.height, OVERVIEW_CARD);
                assert!(graph.height > MINI_GRAPH);
            }
        }
    }

    #[test]
    fn returning_to_inputs_drops_the_previous_touch_counts() {
        let mut lint = Lint::new();
        for (composed, reopen) in [(false, false), (false, true), (true, false), (true, true)] {
            let nodes = lint.tree_after(
                &WindowOptions::new("Activity Monitor", 1080., 750.),
                move |cx| {
                    Page(cx.new_view(move |cx| {
                        let mut app = Activity::example(cx);
                        app.settings.section = if composed { Section::Processes } else { Section::Inputs };
                        app.touch_health.filter = true;
                        let mut stats = crate::palms::PalmStats::default();
                        (stats.touches, stats.palms, stats.by_size) = (2, 1, 1);
                        app.palm_stats = Some(stats);
                        app
                    }))
                },
                move |page, cx| {
                    page.0.update(cx, |app, cx| {
                        if composed {
                            // Keep the same page and swap only the card above its list.
                            let part = |kind: &str| Part { kind: kind.into(), key: kind.into(), ..Default::default() };
                            let layout = |card: &str| Some(std::sync::Arc::new(Part { children: vec![part(card), part("ProcessList")], ..part("MonitorModel") }));
                            app.set_composition(layout("TouchpadReports"), cx);
                            if reopen {
                                app.set_composition(layout("InputCounts"), cx);
                                app.set_composition(layout("TouchpadReports"), cx);
                            }
                        } else if reopen {
                            app.set_section(Section::Overview, cx);
                            app.set_section(Section::Inputs, cx);
                        }
                    });
                },
            );
            let named = |name| nodes.iter().any(|n| n.name.as_deref() == Some(tr(name)));
            assert!(named("Palms"));
            assert_eq!(named("Judged"), !reopen, "touch counts followed the wrong card, composed={composed}, reopen={reopen}");
        }
    }

    #[test]
    fn a_quiet_touchpad_leaves_a_gap_between_latency_samples() {
        use olo_kit::lint;

        crate::test_language::in_language("en", || {
            let _lint = Lint::new();
            let window = olo_kit::open_window(WindowOptions::new("Activity Monitor", 1170., 735.), |cx| {
                Page(cx.new_view(|cx| {
                    let mut app = Activity::example(cx);
                    app.settings.section = Section::Inputs;
                    app
                }))
            });
            lint::settle(&window);
            for (reports_minute, latency_p50_us, latency_p99_us, typical, high) in [(1, 0, 0, "0 µs", "0 µs"), (0, 0, 0, "–", "–"), (100, 310, 625, "310 µs", "625 µs")] {
                window.update(move |v, cx| {
                    v.0.update(cx, |app, cx| {
                        let touch = olo_protocol::TouchHealth { filter: true, reports_minute, latency_p50_us, latency_p99_us, latency_max_us: latency_p99_us, ..Default::default() };
                        app.message(crate::Msg::Frames(vec![], false, Default::default(), touch, Default::default()), cx);
                    });
                });
                lint::settle(&window);
                let nodes = lint::nodes(&window);
                let graph = nodes.iter().find(|n| n.role == "Figure" && n.value.as_deref().is_some_and(|s| s.contains("Reaching app_server"))).expect("visible touch latency plot");
                let expected = format!("Reaching app_server, typically: {typical}, At the 99th percentile: {high}");
                assert_eq!(graph.value.as_deref(), Some(expected.as_str()));
            }
            window.close();
        });
    }

    #[test]
    fn inputs_counts_reports_in_the_windows_language() {
        use olo_kit::lint;

        crate::test_language::in_language("en", || {
            let _lint = Lint::new();
            let window = olo_kit::open_window(WindowOptions::new("Activity Monitor", 1170., 735.), |cx| Page(cx.new_view(Activity::example)));
            lint::settle(&window);
            for (language, reports_minute, expected) in [
                ("en", 1, "1 report in the last minute"),
                ("de", 1, "1 Meldung in der letzten Minute"),
                ("de", 1234, "1.234 Meldungen in der letzten Minute"),
                ("ru", 21, "21 отчёт за последнюю минуту"),
                ("ru", 22, "22 отчёта за последнюю минуту"),
                ("ru", 11, "11 отчётов за последнюю минуту"),
                ("ja", 1, "直近1分の報告1件"),
            ] {
                olo_kit::words::set(language);
                window.update(move |v, cx| {
                    v.0.update(cx, |app, cx| {
                        app.settings.section = Section::Inputs;
                        let touch = olo_protocol::TouchHealth { reports_minute, ..Default::default() };
                        app.message(crate::Msg::Frames(vec![], false, Default::default(), touch, Default::default()), cx);
                    });
                });
                lint::settle(&window);
                let nodes = lint::nodes(&window);
                let latency = nodes.iter().find(|n| n.name.as_deref() == Some(tr("Latency"))).and_then(|n| n.value.as_deref());
                assert!(latency.is_some_and(|text| text.contains(expected)), "{language}: expected {expected} in {latency:?}");
            }
            window.close();
        });
    }

    #[test]
    fn inputs_count_touches_scroll_steps_gestures_and_keys() {
        crate::test_language::in_language("en", || {
            let mut lint = Lint::new();
            let options = WindowOptions::new("Activity Monitor", 1170., 735.);
            let mut missing = Vec::new();
            for (language, n, expected) in [
                ("en", 1, ["1 touch in the last minute, 1 taken for a palm (1 by size)", "1 step in the last minute", "1 begun in the last minute", "1 pressed in the last minute"]),
                ("es", 1, ["1 toque en el último minuto, 1 tomado por una palma", "1 paso en el último minuto", "1 iniciado en el último minuto", "1 pulsada en el último minuto"]),
                ("ru", 22, ["22 касания за последнюю минуту", "22 шага за последнюю минуту", "Начато жестов за минуту: 22", "Нажатий за минуту: 22"]),
            ] {
                olo_kit::words::set(language);
                // Without a touchpad the activity rows fit without scrolling.
                for pad in [true, false] {
                    let nodes = lint.tree_after(
                        &options,
                        |cx| Page(cx.new_view(Activity::example)),
                        move |v, cx| {
                            v.0.update(cx, |app, cx| {
                                app.settings.section = Section::Inputs;
                                let touch = olo_protocol::TouchHealth { filter: pad, ..Default::default() };
                                if pad {
                                    let mut stats = crate::palms::PalmStats::default();
                                    (stats.touches, stats.palms, stats.by_size) = (u64::from(n), 1, 1);
                                    app.palm_stats = Some(stats);
                                }
                                let activity = olo_protocol::InputActivity { scrolls_minute: n, gestures_minute: n, keys_minute: n, ..Default::default() };
                                app.message(crate::Msg::Frames(vec![], false, Default::default(), touch, activity), cx);
                            });
                        },
                    );
                    for phrase in if pad { &expected[..1] } else { &expected[1..] } {
                        if !nodes.iter().any(|node| !node.offscreen && node.value.as_deref().is_some_and(|s| s.starts_with(*phrase))) {
                            missing.push(*phrase);
                        }
                    }
                }
            }
            assert!(missing.is_empty(), "missing input counts: {missing:?}");
        });
    }

    #[test]
    fn fans_card_distinguishes_unavailable_speed_from_a_stopped_fan() {
        let mut lint = Lint::new();
        for (speeds, expected) in [([f64::NAN, f64::NAN], "–".to_owned()), ([0.0, f64::NAN], Unit::Rpm.format(0.0)), ([f64::NAN, 1300.0], Unit::Rpm.format(1300.0))] {
            let nodes = lint.tree_after(
                &WindowOptions::new("Activity Monitor", 900., 620.),
                move |cx| {
                    Page(cx.new_view(|cx| {
                        let mut app = page(Section::Sensors, cx);
                        let fan = |key: &str| crate::Source { key: key.into(), name: key.into(), group: Group::Sensors, unit: Unit::Rpm, color: olo_theme::Hue::Blue, max: None };
                        app.take_sources(vec![fan("Fan A"), fan("Fan B")], true);
                        for values in [[1600., 900.], speeds] {
                            app.take_sample(crate::sample::Sample { values: values.to_vec(), ..Default::default() }, true, cx);
                        }
                        app
                    }))
                },
                |_, _| {},
            );
            let card = nodes.iter().find(|n| n.role == "Heading" && n.name.as_deref() == Some(tr("Fans")) && !n.offscreen).expect("visible fan card");
            assert_eq!(card.value.as_deref(), Some(expected.as_str()));
        }
    }

    #[test]
    fn gpu_card_distinguishes_missing_readings_from_idle() {
        let mut lint = Lint::new();
        for unavailable in [false, true] {
            let nodes = lint.tree_after(
                &WindowOptions::new("Activity Monitor", 900., 620.),
                move |cx| {
                    Page(cx.new_view(|cx| {
                        let mut app = Activity::example(cx);
                        app.settings.section = Section::Gpu;
                        let gpu = &mut app.system.gpus[0];
                        gpu.name = "Test GPU".into();
                        gpu.driver = "nvidia".into();
                        gpu.memory_used = 0;
                        gpu.memory_limit = 0;
                        gpu.unavailable = unavailable;
                        app.system.gpu_clients = None;
                        for key in ["gpu-busy", "gpu-memory"] {
                            let i = app.source(key).unwrap();
                            Rc::make_mut(&mut app.history[i]).back_mut().unwrap().1 = if unavailable { f64::NAN } else { 0.0 };
                        }
                        app
                    }))
                },
                |_, _| {},
            );
            let card = nodes.iter().find(|n| n.role == "Heading" && n.name.as_deref() == Some("Test GPU") && !n.offscreen).expect("visible GPU card");
            let expected = if unavailable { "–".to_owned() } else { Unit::Percent.format(0.) };
            assert_eq!(card.value.as_deref(), Some(expected.as_str()));
            assert_eq!(nodes.iter().any(|n| !n.offscreen && n.name.as_deref().is_some_and(|s| s.contains(tr("Unavailable")))), unavailable);
        }
    }

    #[test]
    fn cards_and_facts_take_the_row_in_a_vertical_third() {
        // (A vertical third of the smallest screen, 407 points of
        // content; beside Deskbar, 349; and the window's least.)
        for viewport in [407.0, 349.0, crate::MIN_WIDTH] {
            let (_, section) = crate::section_layout(viewport, crate::SIDEBAR_WIDTH);
            let card = section - SCROLL_BAR - 2.0 * GAP;
            let inner = card - 2.0 * m::CARD_INSET;
            assert_eq!(columns(card, 6, 250.0, 3), [card]); // Overview
            assert_eq!(columns(card, 2, 300.0, 2), [card]); // Memory and GPU
            assert_eq!(columns(inner, 2, FACTS_LEAST, 2), [inner]);
            // (Two minis across where they fit, else one.)
            let minis = columns(inner, 8, MINI_MIN_WIDTH, 8);
            assert_eq!(minis.len(), if viewport >= 407.0 { 2 } else { 1 }, "{viewport}");
            assert!(minis.iter().all(|w| *w >= MINI_MIN_WIDTH));
            assert_eq!(minis.iter().sum::<f32>() + GAP * (minis.len() - 1) as f32, inner);
        }
    }
}
