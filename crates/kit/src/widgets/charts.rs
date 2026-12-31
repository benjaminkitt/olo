//! Live graphs, LED cell grids and legends.
//!
//! A [`Graph`] (Haiku's ActivityMonitor, a Mac's Activity Monitor) draws
//! series of timed samples as lines (GPU segments), each over a faint
//! fill if asked, in a sunken document well with a grid in quarters and
//! time lines that move with the samples. Time runs right to left: `now`
//! is the right edge, `span` seconds back the left. A live one
//! ([`Graph::live`]) reads the time from a clock each time it's drawn
//! and draws itself again when its samples have moved a device pixel
//! (`Painter::paint_again_within`: the window's clock, one tick for all
//! that move in it), so it scrolls between samples rather than jumping
//! at each one, and only it is drawn: not the view it's in, nor that
//! view's `body`. Hovering puts a time line under the pointer and says
//! each series' value there; agents read each series' latest value. A
//! [`CellGrid`] is a grid of small lit cells in sunken wells, as Pulse's
//! LED meters on BeOS: a heatmap of things going on. [`legend`] lays out
//! swatches, names and values in rows.

use std::{collections::VecDeque, rc::Rc};

use olo_interface::{
    Bounds, Element, FontWeight, Hsla, InteractiveElement as _, IntoElement, MouseButton, MouseDownEvent, MouseMoveEvent, Painter, Pixels, Point, SharedString, Styled as _, WindowCx, agent, canvas,
    point, px, size,
};
use olo_kit_base::metrics as m;

use crate::{style, theme};

/// One series: its name, colour and samples as (time in seconds, value),
/// oldest first. A NaN value is a gap.
#[derive(Clone)]
pub struct Series {
    pub name: SharedString,
    pub color: Hsla,
    pub samples: Rc<VecDeque<(f64, f64)>>,
    pub fill: bool,
    /// Its own top, for series of different units on one graph (Haiku's
    /// ActivityMonitor scales each source to its own range); else the
    /// graph's.
    pub top: Option<f64>,
    /// How its value reads, when not as the graph's.
    pub format: Option<Rc<dyn Fn(f64) -> String>>,
}

impl Series {
    pub fn new(name: impl Into<SharedString>, color: Hsla, samples: Rc<VecDeque<(f64, f64)>>) -> Series {
        Series { name: name.into(), color, samples, fill: false, top: None, format: None }
    }

    /// Scale it to `top` of its own.
    pub fn top(mut self, top: f64) -> Self {
        self.top = Some(top);
        self
    }

    pub fn format(mut self, f: impl Fn(f64) -> String + 'static) -> Self {
        self.format = Some(Rc::new(f));
        self
    }

    /// A faint fill under the line (one or two series a graph).
    pub fn fill(mut self, on: bool) -> Self {
        self.fill = on;
        self
    }

    /// The value at time `t`: the latest sample at or before it.
    pub fn at(&self, t: f64) -> Option<f64> {
        let i = self.samples.partition_point(|(st, _)| *st <= t);
        i.checked_sub(1).and_then(|i| self.samples.get(i)).map(|(_, v)| *v).filter(|v| v.is_finite())
    }

    pub fn latest(&self) -> Option<f64> {
        self.samples.back().map(|(_, v)| *v).filter(|v| v.is_finite())
    }
}

/// The next "nice" number at or above `v` (1, 2, 5 × 10ⁿ): a graph's top
/// when it scales to what it shows.
pub fn nice_ceiling(v: f64) -> f64 {
    if v <= 0.0 || !v.is_finite() {
        return 1.0;
    }
    let p = 10f64.powf(v.log10().floor());
    [1.0, 2.0, 5.0, 10.0].iter().map(|k| k * p).find(|&n| n >= v * (1.0 - 1e-9)).unwrap_or(10.0 * p)
}

/// How long ago `seconds` was, as a readout says it.
fn ago(seconds: f64, newer: bool) -> String {
    match seconds {
        s if s <= 0.0 || (s < 1.5 && !newer) => crate::tr!("now").into(),
        s if s < 1.0 => crate::tr!("{} s ago", "<1"),
        s if s < 90.0 => crate::tr!("{} s ago", format_args!("{s:.0}")),
        s if s < 5400.0 => crate::tr!("{} min ago", format_args!("{:.0}", s / 60.0)),
        s => crate::tr!("{} h ago", format_args!("{:.1}", s / 3600.0)),
    }
}

/// What a graph keeps from one drawing to the next: the pointer over it,
/// and where and when it was last drawn (what its handlers go by).
#[derive(Default)]
struct GraphState {
    hover: Option<Point<Pixels>>,
    drawn_at: Point<Pixels>,
    shown: Bounds<Pixels>,
    places: bool,
    /// Where its samples are drawn.
    inner: Bounds<Pixels>,
    /// The time at its newest sample's place ([`LINE_END`] in from its
    /// right edge), and the seconds from there to its left edge.
    now: f64,
    span: f64,
    /// How far in from its right edge the newest sample is.
    end: f32,
}

impl GraphState {
    fn hit(&self, position: Point<Pixels>, window: Point<Pixels>) -> Option<Point<Pixels>> {
        // The listener follows a scrolled card. The plot keeps its
        // drawing coordinates until the graph is laid out again.
        let pos = point(position.x - (window.x - self.drawn_at.x), position.y - (window.y - self.drawn_at.y));
        self.inner.contains(&pos).then_some(pos)
    }

    fn time_at(&self, x: Pixels) -> f64 {
        let time = time_at(self.inner, self.end, self.now, self.span, x);
        if self.places { time.round() } else { time }
    }
}

/// The time at `x` on a graph whose samples are drawn in `plot`, the
/// newest (at `now`) `end` points in from its right edge, `span` seconds
/// from there to its left edge: within those times (right of the newest,
/// in the inset, it's `now`, as the readout says: it said 61.2 s of a
/// graph whose newest sample was at 60, Astra's review, 2026-11-29).
fn time_at(plot: Bounds<Pixels>, end: f32, now: f64, span: f64, x: Pixels) -> f64 {
    let t = now - (f32::from(plot.right() - px(end) - x) / (f32::from(plot.size.width) - end).max(1.0)) as f64 * span;
    t.clamp(now - span, now)
}

/// How far in from a graph's right edge its newest sample is drawn, in a
/// well: run to the edge, its line ended mid-segment against the well's
/// frame (Opus's look, 2026-11-28).
const LINE_END: f32 = 4.0;

type TimeFn = Rc<dyn Fn(&f64, &mut WindowCx)>;

/// Format a bare numeric tick label without trailing `.0`.
fn bare_num(v: f64) -> String {
    if (v - v.round()).abs() < 1e-6 || v.abs() >= 10.0 { format!("{v:.0}") } else { format!("{v:.1}") }
}

/// Tight "nice" ceiling for Y-labelled charts: avoids leaving 40%+ empty headroom
/// (e.g. peak 11 -> ceiling 15 with 0/5/10/15 ticks, rather than jumping to 20).
fn nice_axis_ceiling(v: f64) -> (f64, usize) {
    if v <= 0.0 || !v.is_finite() {
        return (1.0, 2);
    }
    let p = 10f64.powf(v.log10().floor());
    let choices: [(f64, usize); 9] = [(1.0, 2), (1.2, 3), (1.5, 3), (2.0, 2), (3.0, 3), (4.0, 2), (5.0, 2), (6.0, 3), (8.0, 2)];
    for &(k, steps) in &choices {
        let n = k * p;
        if n >= v * (1.0 - 1e-9) {
            return (n, steps);
        }
    }
    (10.0 * p, 2)
}

/// How far a sparkline stands in from its well's sides, and its zero over
/// the well's foot less a point (`Graph`).
const SPARK_INSET: f32 = 3.0;

/// A count axis's top and how many steps to it, every tick a whole
/// number (`Graph::counts`): a step of 1, 2 or 5 times a power of ten,
/// two to `most` of them, the lowest top at or over `v` they make ("use
/// whole-number ticks (0, 5, 10, 15)" for counts, not "0 / 7.5 / 15":
/// Opus 5.5's look at Token Manager's charts, 2026-11-28).
fn whole_axis(v: f64, most: usize) -> (f64, usize) {
    let v = if v.is_finite() { v.max(1.0) } else { 1.0 };
    let most = most.max(2);
    let mut p = 1.0;
    loop {
        for k in [1.0, 2.0, 5.0] {
            let step = k * p;
            let steps = ((v / step) - 1e-9).ceil().max(2.0) as usize;
            if steps <= most {
                return (step * steps as f64, steps);
            }
        }
        p *= 10.0;
    }
}

/// How many steps a count axis to a top of its own (`Graph::max` with
/// `counts`) takes, each a whole number: the most up to `most` it divides
/// into whole, else one (its two ends): `.counts().max(15.0)` drew 7.5
/// (Astra's review, 2026-11-28).
fn whole_steps(top: f64, most: usize) -> usize {
    (2..=most.max(2)).rev().find(|&n| ((top / n as f64) - (top / n as f64).round()).abs() < 1e-9).unwrap_or(1)
}

/// A live graph of [`Series`]; it fills the box it's given.
#[derive(Clone)]
pub struct Graph {
    id: SharedString,
    series: Rc<[Series]>,
    now: f64,
    clock: Option<Rc<dyn Fn() -> f64>>,
    span: f64,
    max: Option<f64>,
    unit: Option<Rc<dyn Fn(f64) -> String>>,
    grid_seconds: f64,
    smooth: bool,
    well: bool,
    y_labels: bool,
    x_labels: Option<Rc<dyn Fn(f64) -> String>>,
    readout_time: Option<Rc<dyn Fn(f64) -> String>>,
    on_click: Option<TimeFn>,
    on_hover: Option<TimeFn>,
    /// Its values are counts: whole numbers at every tick (`counts`).
    counts: bool,
    /// Its x is places, not times (`places`).
    places: bool,
}

impl Graph {
    /// A graph of `series` at time `now` (seconds, as their samples'):
    /// still until what holds it says what it shows again.
    pub fn new(id: impl Into<SharedString>, series: impl Into<Rc<[Series]>>, now: f64) -> Graph {
        Graph {
            id: id.into(),
            series: series.into(),
            now,
            clock: None,
            span: 60.0,
            max: None,
            unit: None,
            grid_seconds: 10.0,
            smooth: true,
            well: true,
            y_labels: false,
            x_labels: None,
            readout_time: None,
            on_click: None,
            on_hover: None,
            counts: false,
            places: false,
        }
    }

    /// Its values are counts (requests, failures, files): the Y axis's
    /// ticks whole numbers, its top one of them ([`Graph::y_labels`]).
    pub fn counts(mut self) -> Self {
        self.counts = true;
        self
    }

    /// A graph of `series` that moves as time passes: `clock` says what
    /// time it is (seconds, as their samples') each time it's drawn,
    /// and it draws itself again, alone, when its samples have moved a
    /// device pixel (a minute across 600 pixels: ten times a second),
    /// unless it isn't [`Self::smooth`]. Nothing runs while its window
    /// isn't shown.
    pub fn live(id: impl Into<SharedString>, series: impl Into<Rc<[Series]>>, clock: impl Fn() -> f64 + 'static) -> Graph {
        let clock: Rc<dyn Fn() -> f64> = Rc::new(clock);
        Graph { clock: Some(clock.clone()), ..Graph::new(id, series, clock()) }
    }

    /// How many seconds the graph shows (60 by default).
    pub fn span(mut self, seconds: f64) -> Self {
        self.span = seconds.max(1.0);
        self
    }

    /// A fixed top (100 for a percentage); else it scales to what it shows.
    pub fn max(mut self, max: f64) -> Self {
        self.max = Some(max);
        self
    }

    /// How a value reads (in the hover readout and for agents).
    pub fn unit(mut self, f: impl Fn(f64) -> String + 'static) -> Self {
        self.unit = Some(Rc::new(f));
        self
    }

    /// A time line every this many seconds (10 by default).
    pub fn grid(mut self, seconds: f64) -> Self {
        self.grid_seconds = seconds.max(0.1);
        self
    }

    /// A [live](Self::live) graph scrolls smoothly between samples, a
    /// device pixel at a time (the default), or moves only when what
    /// holds it says what it shows again.
    pub fn smooth(mut self, on: bool) -> Self {
        self.smooth = on;
        self
    }

    /// Without the sunken well: the grid on whatever it is drawn over,
    /// over a base line (a graph in a card).
    pub fn plain(mut self) -> Self {
        self.well = false;
        self
    }

    /// Draw bare numeric Y-axis scale labels (0, mid, top) in a dedicated left gutter
    /// aligned to the horizontal gridlines, with automatic headroom above data peaks.
    pub fn y_labels(mut self, on: bool) -> Self {
        self.y_labels = on;
        self
    }

    /// Its x is places in order (the days of a sprint, the runs of a test), not times: a
    /// sample's `t` is its place, counted from 0, `span` the last place, and a
    /// [`Self::grid`] of one place. No "now" stands at its right edge, and what the pointer
    /// is over is read by its place's name ([`Self::x_labels`]), not by how long ago it
    /// was. (Agent Armada's pins: a burn-down drawn over days said "now" under its last
    /// day, and "4s ago" over its fourth.)
    pub fn places(mut self) -> Self {
        self.places = true;
        self
    }

    /// Draw X-axis tick labels directly aligned beneath the vertical gridlines
    /// (plus `"now"` at the right edge), using `f(timestamp_secs)` to format times.
    pub fn x_labels(mut self, f: impl Fn(f64) -> String + 'static) -> Self {
        self.x_labels = Some(Rc::new(f));
        self
    }

    /// Format the timestamp in seconds under the pointer. A graph of a
    /// past interval can show the date and time without adding axis labels.
    pub fn readout_time(mut self, f: impl Fn(f64) -> String + 'static) -> Self {
        self.readout_time = Some(Rc::new(f));
        self
    }

    /// The time clicked.
    pub fn on_click(mut self, f: impl Fn(&f64, &mut WindowCx) + 'static) -> Self {
        self.on_click = Some(Rc::new(f));
        self
    }

    /// The time under the pointer as it moves over the graph (for a
    /// drill-down).
    pub fn on_hover(mut self, f: impl Fn(&f64, &mut WindowCx) + 'static) -> Self {
        self.on_hover = Some(Rc::new(f));
        self
    }
}

impl IntoElement for Graph {
    fn into_element(self) -> Element {
        let Graph { id, series, now, clock, span, max, unit, grid_seconds, smooth, well, y_labels, x_labels, readout_time, on_click, on_hover, counts, places } = self;
        let clickable = on_click.is_some();
        let now_label = crate::tr!("now");
        let mut element = canvas(move |g, b| {
            let p = theme::palette();
            let s = g.scale_factor();
            let now = clock.as_ref().map_or(now, |clock| clock());
            let total = style::snap(g, b);
            // Below 76pt total height (e.g. horizontal-third compact tiles), render a clean
            // sparkline inside the well without cramped axes or clipped tick labels.
            let sparkline = f32::from(total.size.height) < 76.0;
            let rect = total;
            let inner = if well { style::inset(g, rect, 2.0) } else { rect };
            if well {
                style::fill_rect(g, inner, style::c(p.document_background));
            }
            let show_x = !sparkline && x_labels.is_some() && f32::from(inner.size.height) >= 68.0;
            let x_strip_h = if show_x { 16.0 } else { 0.0 };
            let plot_bottom = inner.bottom() - px(x_strip_h);
            let shown = |s: &Series| s.samples.iter().filter(|(t, _)| *t >= now - span).map(|(_, v)| *v).filter(|v| v.is_finite()).fold(0.0f64, f64::max);
            let raw_max = series.iter().filter(|s| s.top.is_none()).map(shown).fold(0.0, f64::max);
            // (A short plot has room for two steps.)
            let most_steps = if f32::from(plot_bottom - inner.top()) < 72.0 { 2 } else { 4 };
            let (top, y_steps) = match max {
                Some(m) if counts => (m, whole_steps(m, most_steps)),
                Some(m) => (m, 2),
                None if y_labels && !sparkline && counts => whole_axis(raw_max * 1.15, most_steps),
                None if y_labels && !sparkline => nice_axis_ceiling((raw_max * 1.15).max(1.0)),
                // A sparkline to a nice number just over its peak: to the
                // 1-2-5 ceiling, its highest peak stood at half its height
                // ("the highest peak reaches only 54% of the plot height":
                // Opus 5.5's look at Token Manager in a quarter, 2026-11-28).
                None if sparkline => (nice_axis_ceiling(raw_max).0.max(if counts { 1.0 } else { 0.0 }), 2),
                None => (nice_ceiling(raw_max), 2),
            };
            let label_font = style::ui_font(FontWeight::NORMAL);
            let label_size = style::SMALL_SIZE - 1.0;
            let show_y = !sparkline && y_labels && f32::from(inner.size.width) >= 120.0;
            let y_ticks: Vec<f64> = if show_y {
                let steps = if counts { y_steps } else { y_steps.min(most_steps) };
                (0..=steps).map(|i| top * (i as f64) / (steps as f64)).collect()
            } else {
                Vec::new()
            };
            let gutter_w = if show_y {
                let max_lbl_w = y_ticks.iter().map(|&v| f32::from(style::text_width(bare_num(v), label_size, label_font.clone()))).fold(0.0f32, f32::max);
                (max_lbl_w + 10.0).clamp(22.0, (f32::from(inner.size.width) * 0.25).max(22.0)).ceil()
            } else {
                0.0
            };
            // (A sparkline a few points in from the well's sides, as its
            // line is from its foot: run to the well's edges, it read as
            // the well's own border ("inset the plotted sparkline about
            // 3–4pt from the bottom (and side) inner bevels of the well":
            // Gemini 4 Neon, 2026-11-28).)
            let side = if sparkline && well { SPARK_INSET } else { 0.0 };
            let plot = Bounds::from_corners(point(inner.left() + px(gutter_w + side), inner.top()), point(inner.right() - px(side), plot_bottom));
            // (A sparkline's is its inset already.)
            let end = if well && !sparkline { LINE_END } else { 0.0 };
            let hover = {
                let state = g.node_state::<GraphState>();
                (state.inner, state.now, state.span, state.end) = (plot, now, span, end);
                state.drawn_at = b.origin;
                state.places = places;
                state.hover.filter(|pos| plot.contains(pos)).map(|pos| (pos, state.time_at(pos.x), plot.intersect(&state.shown)))
            };
            // The next drawing when the samples have moved a device
            // pixel.
            if smooth && clock.is_some() {
                g.paint_again_within(span / (f32::from(plot.size.width) * s).max(1.0) as f64);
            }
            let width = (f32::from(plot.size.width) - end).max(1.0);
            let x_of = move |t: f64| plot.right() - px(end) - px(((now - t) / span) as f32 * width);
            let say = |series: &Series, v: f64| match (&series.format, &unit) {
                (Some(f), _) | (None, Some(f)) => f(v),
                (None, None) => format!("{v:.1}"),
            };
            let h = f32::from(plot.size.height);
            let top_pad = if show_y { 8.0 } else { 4.0 };
            let bot_pad = if show_y {
                7.0
            } else if sparkline {
                SPARK_INSET + 1.0
            } else {
                4.0
            };
            let usable_h = (h - top_pad - bot_pad).max(1.0);
            let grid = style::c(olo_theme::mix(p.document_text, p.document_background, 0.9));
            let tick_ink = style::c(olo_theme::mix(p.document_text, p.document_background, 0.65));
            let axis_ink = style::c(olo_theme::mix(p.document_text, p.document_background, 0.35));
            let axis_bg = style::c(olo_theme::mix(p.document_background, p.panel_background, 0.35));
            if show_y {
                let y_gutter = Bounds::from_corners(inner.origin, point(plot.left(), inner.bottom()));
                style::fill_rect(g, y_gutter, axis_bg);
                style::vline(g, plot.left(), inner.top(), plot_bottom, grid);
                crate::review::own_grid(g, y_gutter);
                for &val in &y_ticks {
                    let frac = (val / top).clamp(0.0, 1.0) as f32;
                    let y = (plot.bottom() - px(bot_pad + frac * usable_h)).clamp(inner.top() + px(7.0), plot.bottom() - px(6.0));
                    style::label(g, plot.left() - px(4.0), y, style::Align::Right, bare_num(val), label_size, label_font.clone(), axis_ink);
                }
            }
            let y_of = |v: f64, top: f64| plot.bottom() - px(bot_pad + (v / top).clamp(0.0, 1.0) as f32 * usable_h);
            let mut grid_times: Vec<(f64, Pixels)> = Vec::new();
            g.with_content_mask(Some(olo_interface::ContentMask { bounds: plot }), |g| {
                // The grid, the fills and the lines in one layer: one
                // place in the scene's order for all of them rather
                // than one each, found among everything drawn before
                // (in a layer, quads go under paths under segments).
                g.paint_layer(plot, |g| {
                    // The grid: horizontal lines aligned to the Y-axis scale,
                    // and time lines every so often that move with the samples.
                    if show_y {
                        for &val in &y_ticks {
                            let frac = (val / top).clamp(0.0, 1.0) as f32;
                            let y = plot.bottom() - px(bot_pad + frac * usable_h);
                            style::hline(g, plot.left(), plot.right(), y, grid);
                        }
                    } else if !sparkline {
                        for k in 1..4 {
                            style::hline(g, plot.left(), plot.right(), plot.top() + plot.size.height * (k as f32 / 4.0), grid);
                        }
                    }
                    if !well {
                        let base = style::c(olo_theme::mix(p.document_text, p.document_background, 0.75));
                        style::hline_above(g, plot.left(), plot.right(), plot.bottom(), base);
                    }
                    if !sparkline {
                        let mut t = (now / grid_seconds).floor() * grid_seconds;
                        while t > now - span {
                            let gx = x_of(t);
                            if gx > plot.left() + px(6.0) && gx < plot.right() - px(6.0) {
                                style::vline(g, gx, plot.top(), plot.bottom(), grid);
                                // (A tick where a time is said under it:
                                // without one, three stubs on the well's
                                // foot that said nothing: Opus's and
                                // Neon's looks, 2026-11-28.)
                                if show_x {
                                    style::vline(g, gx, plot.bottom() - px(3.0), plot.bottom(), tick_ink);
                                }
                                grid_times.push((t, gx));
                            }
                            t -= grid_seconds;
                        }
                    }
                    for line in series.iter() {
                        let top = line.top.unwrap_or(top);
                        // At most a point a device pixel: past that a line
                        // only frays.
                        let mut runs: Vec<Vec<Point<Pixels>>> = vec![Vec::new()];
                        let mut last_col = i64::MIN;
                        let start = line.samples.partition_point(|(t, _)| *t < now - span).saturating_sub(1);
                        for &(t, v) in line.samples.iter().skip(start) {
                            if !v.is_finite() {
                                runs.push(Vec::new());
                                continue;
                            }
                            let x = x_of(t);
                            let col = (f32::from(x) * s) as i64;
                            let pt = point(x, y_of(v, top));
                            let run = runs.last_mut().expect("a run");
                            if col == last_col && !run.is_empty() {
                                // Keep the highest of a column (peaks show).
                                let last = run.last_mut().expect("a point");
                                if pt.y < last.y {
                                    last.y = pt.y;
                                }
                            } else {
                                run.push(pt);
                            }
                            last_col = col;
                        }
                        let runs: Vec<_> = runs.into_iter().filter(|r| r.len() > 1).collect();
                        if line.fill {
                            let under = line.color.opacity(40.0 / 255.0);
                            for run in &runs {
                                for w in run.windows(2) {
                                    g.paint_area(w[0], w[1], plot.bottom() - px(bot_pad), under);
                                }
                            }
                        }
                        for run in &runs {
                            for w in run.windows(2) {
                                g.paint_segment(w[0], w[1], px(1.5), true, line.color);
                            }
                        }
                    }
                });
                // Hovering: the time under the pointer and each value
                // then.
                if let Some((pos, t, visible)) = hover.filter(|(_, _, visible)| !visible.is_empty()) {
                    style::vline(g, pos.x, plot.top(), plot.bottom(), style::c(olo_theme::mix(p.document_text, p.document_background, 0.5)));
                    let lines: Vec<_> = series
                        .iter()
                        .map(|line| {
                            let sample = line.at(t);
                            Reading {
                                color: line.color,
                                y: sample.map_or(px(f32::INFINITY), |v| y_of(v, line.top.unwrap_or(top))),
                                name: line.name.clone(),
                                value: sample.map_or_else(|| "–".into(), |v| say(line, v).into()),
                            }
                        })
                        .collect();
                    let when = if places {
                        x_labels.as_ref().map_or_else(|| t.to_string(), |name| name(t))
                    } else if let Some(format) = &readout_time {
                        format(t)
                    } else {
                        let newer = series.iter().any(|line| line.samples.back().is_some_and(|(time, _)| *time > t));
                        ago(now - t, newer)
                    };
                    readout(g, visible, pos, &lines, when);
                }
            });
            // Aligned X-axis clock band INSIDE the sunken well so the chart is one framed object!
            // Uses deterministic logical-point integer stride so 1×, 1.5×, and 2× render identical ticks.
            if show_x && let Some(fmt_x) = &x_labels {
                let x_strip = Bounds::from_corners(point(plot.left(), plot_bottom), inner.bottom_right());
                style::fill_rect(g, x_strip, axis_bg);
                style::hline(g, inner.left(), inner.right(), plot_bottom, grid);
                if show_y {
                    style::vline(g, plot.left(), plot_bottom, inner.bottom(), grid);
                }
                crate::review::own_grid(g, x_strip);
                let cy = plot_bottom + px(x_strip_h * 0.5);
                let right_edge = plot.right() - px(4.0);
                let right_limit = if places {
                    f32::from(plot.right()) - 2.0
                } else {
                    let now_w = f32::from(style::text_width(now_label, label_size, label_font.clone()));
                    style::label(g, right_edge, cy, style::Align::Right, now_label, label_size, label_font.clone(), axis_ink);
                    f32::from(right_edge) - now_w - 8.0
                };
                let left_limit = f32::from(plot.left()) + 5.0;
                let sample_w = grid_times.first().map(|&(t_val, _)| f32::from(style::text_width(fmt_x(t_val), label_size, label_font.clone()))).unwrap_or(28.0).max(28.0);
                let dx = ((grid_seconds / span) as f32 * width).max(1.0);
                let stride = (((sample_w + 18.0) / dx).ceil() as i64).max(1);
                for &(t_val, gx) in &grid_times {
                    let slot = (t_val / grid_seconds).round() as i64;
                    if slot.rem_euclid(stride) != 0 {
                        continue;
                    }
                    let lbl = fmt_x(t_val);
                    let lw = f32::from(style::text_width(lbl.clone(), label_size, label_font.clone()));
                    let cx = f32::from(gx);
                    if cx + lw * 0.5 <= right_limit && cx - lw * 0.5 >= left_limit {
                        style::label(g, gx, cy, style::Align::Center, lbl, label_size, label_font.clone(), axis_ink);
                    }
                }
            }
            if well {
                style::sunken(g, rect, &p, false);
            }
            // What agents read: each series' latest value.
            let said = series.iter().map(|line| format!("{}: {}", line.name, line.latest().map(|v| say(line, v)).unwrap_or_else(|| "–".into()))).collect::<Vec<_>>().join(", ");
            g.agent(agent::Node { role: "Figure", name: Some("Graph".into()), value: Some(said.into()), bounds: rect, enabled: true, clickable, ..Default::default() });
        })
        .id(id)
        // The pointer over it: the time line and the readout follow it
        // (only the graph is drawn again), and are gone when it leaves.
        .on_mouse_move(move |e: &MouseMoveEvent, cx| {
            let (window, shown) = (cx.listener_bounds().origin, cx.listener_shown());
            let state = cx.node_state::<GraphState>();
            let at = state.hit(e.position, window);
            let time = at.map(|pos| state.time_at(pos.x));
            if state.hover != at || (at.is_some() && state.shown != shown) {
                state.hover = at;
                state.shown = shown;
                cx.repaint();
            }
            if let (Some(time), Some(f)) = (time, &on_hover) {
                f(&time, cx);
            }
        })
        .on_hover(|over, cx| {
            if !over && cx.node_state::<GraphState>().hover.take().is_some() {
                cx.repaint();
            }
        })
        .size_full();
        if let Some(f) = on_click {
            element = element.on_mouse_down(MouseButton::Left, move |e: &MouseDownEvent, cx| {
                let window = cx.listener_bounds().origin;
                let state = cx.node_state::<GraphState>();
                if let Some(pos) = state.hit(e.position, window) {
                    let time = state.time_at(pos.x);
                    f(&time, cx);
                    // (Its own: not the card's it's on too.)
                    cx.stop_propagation();
                }
            });
        }
        element
    }
}

/// One spectrum of a [`Spectrum`]: its name, colour and level in each
/// band (dB), lowest band first.
#[derive(Clone)]
pub struct SpectrumSeries {
    pub name: SharedString,
    pub color: Hsla,
    pub levels: Rc<[f32]>,
    pub fill: bool,
}

impl SpectrumSeries {
    pub fn new(name: impl Into<SharedString>, color: Hsla, levels: impl Into<Rc<[f32]>>) -> SpectrumSeries {
        SpectrumSeries { name: name.into(), color, levels: levels.into(), fill: false }
    }

    /// A faint fill under the line.
    pub fn fill(mut self, on: bool) -> Self {
        self.fill = on;
        self
    }
}

/// Spectra, in a [`Graph`]'s look (a sunken well, a faint grid): each
/// series' level in bands spaced evenly in log frequency from `low` to
/// `high` Hz, as a line (over a faint fill if asked), from `floor` dB at
/// the bottom to 0 at the top; lines at 100 Hz, 1 kHz and 10 kHz, named
/// under the well (it keeps [`SPECTRUM_LABELS`] of its height for them),
/// and every 20 dB. What a sound is doing as it plays: Preferences ▸ Sound
/// ▸ Voice Processing ▸ Try It, the original and the processed. Agents
/// read each series' loudest band.
pub struct Spectrum {
    series: Rc<[SpectrumSeries]>,
    low: f32,
    high: f32,
    floor: f32,
}

/// The height under a [`Spectrum`]'s well for its frequencies.
pub const SPECTRUM_LABELS: f32 = m::LABEL_ROW;

impl Spectrum {
    pub fn new(series: impl Into<Rc<[SpectrumSeries]>>, low: f32, high: f32) -> Spectrum {
        Spectrum { series: series.into(), low, high, floor: -90.0 }
    }

    /// The level at the bottom, dB (−90 unless set).
    pub fn floor(mut self, db: f32) -> Self {
        self.floor = db;
        self
    }
}

/// A frequency as said: "800 Hz", "1.2 kHz".
fn hertz(f: f32) -> String {
    if f >= 1000.0 { format!("{:.1} kHz", f / 1000.0).replace(".0 kHz", " kHz") } else { format!("{f:.0} Hz") }
}

impl IntoElement for Spectrum {
    fn into_element(self) -> Element {
        let Spectrum { series, low, high, floor } = self;
        canvas(move |g, b| {
            let p = theme::palette();
            let well = Bounds::new(b.origin, size(b.size.width, (b.size.height - px(SPECTRUM_LABELS)).max(px(0.0))));
            let rect = style::snap(g, well);
            let inner = style::inset(g, rect, 2.0);
            style::fill_rect(g, inner, style::c(p.document_background));
            style::sunken(g, rect, &p, false);
            let (w, h) = (f32::from(inner.size.width), f32::from(inner.size.height));
            let span = (high / low).ln().max(1e-6);
            let x_of = |f: f32| inner.left() + px((f / low).ln() / span * w);
            let y_of = |db: f32| inner.bottom() - px(1.5 + ((db - floor) / -floor).clamp(0.0, 1.0) * (h - 3.0));
            let grid = style::c(olo_theme::mix(p.document_text, p.document_background, 0.9));
            let dim = style::disabled_text(&p);
            let decades: Vec<f32> = [100.0, 1000.0, 10_000.0].into_iter().filter(|f| (low..=high).contains(f)).collect();
            g.with_content_mask(Some(olo_interface::ContentMask { bounds: inner }), |g| {
                g.paint_layer(inner, |g| {
                    let mut db = -20.0;
                    while db > floor {
                        style::hline(g, inner.left(), inner.right(), y_of(db), grid);
                        db -= 20.0;
                    }
                    for f in &decades {
                        style::vline(g, x_of(*f), inner.top(), inner.bottom(), grid);
                    }
                    // (A silent one isn't drawn: no line along the floor.)
                    for line in series.iter().filter(|l| l.levels.iter().any(|v| *v > floor)) {
                        let n = line.levels.len().max(1);
                        let pts: Vec<Point<Pixels>> = line.levels.iter().enumerate().map(|(i, db)| point(inner.left() + px((i as f32 + 0.5) / n as f32 * w), y_of(*db))).collect();
                        if line.fill {
                            for pair in pts.windows(2) {
                                g.paint_area(pair[0], pair[1], inner.bottom(), line.color.opacity(40.0 / 255.0));
                            }
                        }
                        for pair in pts.windows(2) {
                            g.paint_segment(pair[0], pair[1], px(1.5), true, line.color);
                        }
                    }
                });
            });
            // The frequencies under the well, each under its line.
            let baseline = style::baseline_at(g, rect.bottom() + px(SPECTRUM_LABELS / 2.0), style::SMALL_SIZE);
            for f in &decades {
                style::label_on_baseline(g, x_of(*f), baseline, style::Align::Center, hertz(*f), style::SMALL_SIZE, style::ui_font(FontWeight::NORMAL), dim);
            }
            let ratio = (high / low).powf(1.0 / series.first().map_or(1, |s| s.levels.len().max(1)) as f32);
            let said = series
                .iter()
                .map(|s| match s.levels.iter().enumerate().max_by(|a, b| a.1.total_cmp(b.1)) {
                    Some((i, db)) if *db > floor => format!("{}: loudest at {}, {:.0} dB", s.name, hertz(low * ratio.powf(i as f32 + 0.5)), db),
                    _ => format!("{}: silent", s.name),
                })
                .collect::<Vec<_>>()
                .join("; ");
            g.agent(agent::Node { role: "Figure", name: Some("Spectrum".into()), value: Some(said.into()), bounds: rect, enabled: true, ..Default::default() });
        })
        .size_full()
    }
}

pub(super) struct Reading {
    pub color: Hsla,
    pub y: Pixels,
    pub name: SharedString,
    pub value: SharedString,
}

// Prefer the far side of the pointer, then the near side. If neither
// fits, keep the box against the edge instead of losing the swatches.
fn beside(at: Pixels, extent: Pixels, lo: Pixels, hi: Pixels) -> Pixels {
    let last = (hi - extent).max(lo);
    let after = at + px(10.0);
    let before = at - px(10.0) - extent;
    if after <= last {
        after.max(lo)
    } else if before >= lo {
        before.min(last)
    } else {
        last
    }
}

// A 13.5 pt pitch can round down to 16 device pixels at 1.25×.
// Keep at least the kit’s tight gap between successive readings.
const READOUT_ROW: f32 = 14.0;

struct Readout {
    bounds: Bounds<Pixels>,
    pad: f32,
    rows: Vec<(Option<Hsla>, SharedString)>,
}

fn readout_layout(inside: Bounds<Pixels>, at: Point<Pixels>, lines: &[Reading], when: SharedString, scale: f32) -> Option<Readout> {
    // Round the plot edges inward so snapping the box cannot clip a pixel.
    let inside = Bounds::from_corners(inside.origin.map(|v| (v * scale).ceil() / scale), inside.bottom_right().map(|v| (v * scale).floor() / scale));
    let font_size = style::SMALL_SIZE;
    let capacity = ((f32::from(inside.size.height) - 2.0) / READOUT_ROW) as usize;
    // The value starts 17 points in, with five after it. The time
    // uses the swatch's 12 points as well.
    let room = inside.size.width - px(22.0);
    if capacity == 0 || room <= px(0.0) {
        return None;
    }
    let font = style::ui_font(FontWeight::NORMAL);
    let ts = olo_interface::thread_text_system();
    let width = |s: &SharedString| style::text_width(s, font_size, font.clone());
    let fit = |s, w| style::fit_with(&ts, s, font_size, &font, w);
    let ellipsis = width(&"…".into());

    // On a short plot let the pointer choose the nearest values, but
    // keep their order in the legend. A gap has no visible sample.
    let keep = capacity.saturating_sub(1).max(1);
    let mut indices: Vec<_> = (0..lines.len()).collect();
    if keep < indices.len() {
        let distance = |i: usize| f32::from(lines[i].y - at.y).abs();
        indices.select_nth_unstable_by(keep, |&a, &b| distance(a).total_cmp(&distance(b)).then(a.cmp(&b)));
        indices.truncate(keep);
        indices.sort_unstable();
    }

    if room < ellipsis && indices.iter().any(|&i| width(&lines[i].value) > room) {
        return None;
    }
    let single = capacity == 1 && !indices.is_empty();
    let mut rows = Vec::with_capacity(indices.len() + 1);
    if !single {
        let hidden = lines.len() - indices.len();
        let time_room = room + px(12.0);
        let time = if hidden == 0 {
            fit(when.clone(), time_room)
        } else {
            let mut more: SharedString = crate::words::count(hidden as u64, "+1 more", "+{n} more").into();
            if width(&more) > time_room {
                more = crate::words::count(hidden as u64, "+1", "+{n}").into();
            }
            let left = time_room - width(&format!("  {more}").into());
            if left >= ellipsis {
                fit(format!("{}  {more}", fit(when.clone(), left)).into(), time_room)
            } else if width(&more) <= time_room {
                more
            } else {
                fit(when.clone(), time_room)
            }
        };
        rows.push((None, time));
    }
    for i in indices {
        let line = &lines[i];
        let text = if single {
            let value = style::fit_middle_with(&ts, line.value.clone(), font_size, &font, room);
            let left = room - width(&format!("{value}  ").into());
            if left >= ellipsis { fit(format!("{value}  {}", fit(when.clone(), left)).into(), room) } else { value }
        } else {
            let left = room - width(&format!(": {}", line.value).into());
            if left <= px(0.0) {
                style::fit_middle_with(&ts, line.value.clone(), font_size, &font, room)
            } else {
                let name = fit(line.name.clone(), left.min(px(20.0 * font_size)));
                let label: SharedString = format!("{name}: {}", line.value).into();
                if (name == line.name || name.trim_end_matches('…').chars().count() >= 3) && width(&label) <= room { label } else { line.value.clone() }
            }
        };
        rows.push((Some(line.color), text));
    }
    let w = (rows.iter().map(|(_, text)| width(text)).fold(px(0.0), Pixels::max) + px(22.0)).min(inside.size.width);
    let height = READOUT_ROW * rows.len() as f32;
    let pad = ((f32::from(inside.size.height) - height) / 2.0).min(3.0);
    let h = px(height + pad * 2.0);
    let origin = point(beside(at.x, w, inside.left(), inside.right()), beside(at.y, h, inside.top(), inside.bottom()));
    Some(Readout { bounds: Bounds { origin, size: size(w, h) }, pad, rows })
}

/// The values under the pointer, in a tip-coloured box inside the plot.
pub(super) fn readout(g: &mut Painter, inside: Bounds<Pixels>, at: Point<Pixels>, lines: &[Reading], when: String) {
    let Some(tip) = readout_layout(inside, at, lines, when.into(), g.scale_factor()) else { return };
    let p = theme::palette();
    let font = style::ui_font(FontWeight::NORMAL);
    let r = style::snap(g, tip.bounds);
    g.paint_quad(olo_interface::fill(r, style::c(p.tooltip_background)).corner_radii(px(2.0)));
    style::frame_rect(g, r, style::c(p.control_border));
    for (i, (color, text)) in tip.rows.into_iter().enumerate() {
        let y = r.top() + px(tip.pad + i as f32 * READOUT_ROW);
        if let Some(color) = color {
            let swatch = style::snap_centred(g, point(r.left() + px(9.0), y + px(READOUT_ROW / 2.0 - 1.0)), 7.0, 7.0);
            style::fill_rect(g, swatch, color);
        }
        let x = r.left() + px(if color.is_some() { 17.0 } else { 5.0 });
        style::label(g, x, y + px(READOUT_ROW / 2.0), style::Align::Left, text, style::SMALL_SIZE, font.clone(), style::c(p.tooltip_text));
    }
}

/// One cell of a [`CellGrid`].
#[derive(Debug, Clone, Default)]
pub struct GridCell {
    /// Lit in this colour (from the palette); None: an empty well.
    pub color: Option<Hsla>,
    /// A small mark drawn in it when there's room ("✦").
    pub mark: Option<SharedString>,
    /// What it is, for agents.
    pub name: SharedString,
    pub selected: bool,
}

type CellFn = Rc<dyn Fn(&usize, &mut WindowCx)>;

/// A grid of small lit cells in sunken wells, as Pulse's LED meters on
/// BeOS. Its height is fixed (`rows` cells of `cell_size`); with more
/// cells than fit, they shrink and more rows and columns fit in the same
/// space. Each cell can be clicked (and is named for agents).
pub struct CellGrid {
    cells: Rc<[GridCell]>,
    rows: usize,
    cell: f32,
    gap: f32,
    slots: usize,
    fill: bool,
    on_click: Option<CellFn>,
}

impl CellGrid {
    pub fn new(cells: impl Into<Rc<[GridCell]>>) -> CellGrid {
        CellGrid { cells: cells.into(), rows: 1, cell: 12.0, gap: 2.0, slots: 0, fill: false, on_click: None }
    }

    /// Rows at full size (the height it takes).
    pub fn rows(mut self, rows: usize) -> Self {
        self.rows = rows.max(1);
        self
    }

    pub fn cell_size(mut self, size: f32) -> Self {
        self.cell = size;
        self
    }

    /// Show at least this many wells, lit or not (a strip of the last 25).
    pub fn slots(mut self, n: usize) -> Self {
        self.slots = n;
        self
    }

    /// Wells across the whole area, however few cells are lit (a meter
    /// of what's going on now).
    pub fn fill(mut self) -> Self {
        self.fill = true;
        self
    }

    pub fn on_click(mut self, f: impl Fn(&usize, &mut WindowCx) + 'static) -> Self {
        self.on_click = Some(Rc::new(f));
        self
    }
}

/// The cell size and columns and rows that fit `n` cells in `width` ×
/// `height`.
fn fit(cell: f32, gap: f32, n: usize, width: f32, height: f32) -> (f32, usize, usize) {
    let mut size = cell;
    loop {
        let cols = (((width + gap) / (size + gap)).floor() as usize).max(1);
        let rows = (((height + gap) / (size + gap)).floor() as usize).max(1);
        if cols * rows >= n || size <= 4.0 {
            return (size, cols, rows);
        }
        size -= 1.0;
    }
}

/// What a grid keeps from one drawing to the next: where its wells
/// were drawn, and which the pointer is over.
#[derive(Default)]
struct GridState {
    wells: Vec<Bounds<Pixels>>,
    hover: Option<usize>,
}

/// A well's size and the gap between two (points) on device pixels at
/// `scale`: the gap a whole number of them, the same between every two
/// wells, and the wells as big as then fit `cols` across `width` and
/// `rows` down `height`. (Each well snapped by itself, 14-point steps
/// at 1.25× were 17 and 18 pixels by turns, the gaps 2 and 3; and a
/// selected well's frame, a pixel of its gap, touched its neighbour
/// where the gap was 2.)
fn on_pixels(size: f32, gap: f32, cols: usize, rows: usize, width: f32, height: f32, scale: f32) -> (f32, f32) {
    let gap_px = (gap * scale).round().max(1.0);
    let room = |length: f32, count: usize| ((length * scale - (count as f32 - 1.0) * gap_px) / count as f32).floor();
    let size_px = (size * scale).round().min(room(width, cols)).min(room(height, rows)).max(1.0);
    (size_px / scale, gap_px / scale)
}

impl IntoElement for CellGrid {
    fn into_element(self) -> Element {
        let height = self.rows as f32 * self.cell + (self.rows as f32 - 1.0) * self.gap;
        let CellGrid { cells, cell, gap, slots, fill, on_click, .. } = self;
        let count = cells.len();
        let clickable = on_click.is_some();
        let mut element = canvas(move |g, b| {
            let p = theme::palette();
            let n = count.max(slots);
            let width = f32::from(b.size.width);
            let (size, cols, rows) = fit(cell, gap, n, width, height);
            let (size, gap) = on_pixels(size, gap, cols, rows, width, height, g.scale_factor());
            let shown = if fill { cols * rows } else { n.min(cols * rows) };
            // Filling: spread the columns to both edges.
            let step_x = if fill && cols > 1 { (width - size) / (cols - 1) as f32 } else { size + gap };
            let wells: Vec<Bounds<Pixels>> = (0..shown)
                .map(|i| {
                    let (row, col) = (i / cols, i % cols);
                    style::snap(g, Bounds { origin: point(b.left() + px(col as f32 * step_x), b.top() + px(row as f32 * (size + gap))), size: size_of(size) })
                })
                .collect();
            let hover = {
                let state = g.node_state::<GridState>();
                state.wells.clone_from(&wells);
                state.hover
            };
            // (Its wells are spaced by the grid, a couple of points apart
            // as LEDs are: not controls crowded together.)
            crate::review::own_grid(g, b);
            for (i, well) in wells.iter().enumerate() {
                // The well: sunken in light mode; quietly recessed without a loud
                // wireframe outline in dark mode.
                if p.mode == olo_theme::ThemeMode::Dark {
                    style::fill_rect(g, *well, style::c(olo_theme::mix(p.panel_background, p.document_text, 0.06)));
                    style::bevel(g, *well, style::c(olo_theme::mix(p.panel_background, olo_theme::BLACK, 0.35)), style::c(olo_theme::mix(p.panel_background, p.document_text, 0.10)));
                } else {
                    style::fill_rect(g, *well, style::shade(&p, p.panel_background, 1.12));
                    style::bevel(g, *well, style::shade(&p, p.panel_background, 1.4), style::c(p.shine));
                }
                let Some(item) = cells.get(i) else { continue };
                let inner = style::inset(g, *well, 1.0);
                if let Some(color) = item.color {
                    let rgb = olo_interface::Rgba::from(color);
                    let scale = |rgb: olo_interface::Rgba, k: f32| -> Hsla { olo_interface::Rgba { r: (rgb.r * k).min(1.0), g: (rgb.g * k).min(1.0), b: (rgb.b * k).min(1.0), a: 1.0 }.into() };
                    let lit = if hover == Some(i) { scale(rgb, 1.15) } else { color };
                    style::vgradient(g, inner, lit, scale(olo_interface::Rgba::from(lit), 0.8));
                    style::hline(g, inner.left(), inner.right(), inner.top(), style::c(p.gloss));
                }
                let side = f32::from(well.size.width);
                if let Some(mark) = item.mark.clone().filter(|_| side >= 11.0) {
                    // Centred on its capitals, kept inside the well.
                    let ink = item.color.map_or(style::c(p.panel_text), |fill| {
                        let c = olo_interface::Rgba::from(fill);
                        style::c(p.ink_on([(c.r * 255.0) as u8, (c.g * 255.0) as u8, (c.b * 255.0) as u8, 255]))
                    });
                    // (Kept from its neighbours' wells; its line is taller
                    // than a small well, its ink isn't: not cut above
                    // or below.)
                    let within = Bounds::from_corners(point(inner.left(), inner.top() - px(side)), point(inner.right(), inner.bottom() + px(side)));
                    g.with_content_mask(Some(olo_interface::ContentMask { bounds: within }), |g| {
                        style::label(g, inner.center().x, inner.center().y, style::Align::Center, mark, (side * 0.64).round(), style::ui_font(FontWeight::NORMAL), ink);
                    });
                }
                // Too small for a plate, and flush with its neighbours:
                // a hairline in the selection's edge colour round it.
                if item.selected {
                    let line = style::hairline(g);
                    let out = Bounds::from_corners(point(well.left() - line, well.top() - line), point(well.right() + line, well.bottom() + line));
                    style::frame_rect(g, out, style::c(p.selection_edge()));
                }
                g.agent(agent::Node { role: "Button", name: Some(item.name.clone()), bounds: *well, enabled: true, clickable, selected: Some(item.selected), ..Default::default() });
            }
        })
        // The lit cell under the pointer is brighter (only the grid is
        // drawn again, and only as the pointer goes from cell to cell).
        .on_mouse_move(move |e: &MouseMoveEvent, cx| {
            let state = cx.node_state::<GridState>();
            let over = state.wells.iter().take(count).position(|well| well.contains(&e.position));
            if state.hover != over {
                state.hover = over;
                cx.repaint();
            }
        })
        .on_hover(|over, cx| {
            if !over && cx.node_state::<GridState>().hover.take().is_some() {
                cx.repaint();
            }
        })
        .w_full()
        .h(px(height))
        .flex_shrink_0();
        if let Some(f) = on_click {
            element = element.on_mouse_down(MouseButton::Left, move |e: &MouseDownEvent, cx| {
                let over = cx.node_state::<GridState>().wells.iter().take(count).position(|well| well.contains(&e.position));
                if let Some(i) = over {
                    f(&i, cx);
                    cx.stop_propagation();
                }
            });
        }
        element
    }
}

fn size_of(side: f32) -> olo_interface::Size<Pixels> {
    size(px(side), px(side))
}

/// A legend's row height.
pub const FACT_ROW: f32 = 18.0;
const SWATCH: f32 = 8.0;

/// One item of a [`legend`]: its colour, what it is and its value now.
/// A transparent colour is a figure with no line: no swatch.
#[derive(Clone, Debug)]
pub struct LegendItem {
    pub color: Hsla,
    pub name: SharedString,
    pub value: SharedString,
}

/// An item's name as shown: in the language chosen, a literal looked up
/// (measured and painted alike).
fn shown_name(it: &LegendItem) -> SharedString {
    crate::words::of(it.name.clone())
}

fn swatch_w(it: &LegendItem) -> f32 {
    if it.color.a == 0.0 { 0.0 } else { SWATCH + 5.0 }
}

/// Each column takes the width of its widest complete pair. The longest
/// name and the widest reading need not belong to the same item.
fn legend_columns(width: f32, items: &[LegendItem]) -> Vec<f32> {
    let (plain, bold) = (style::ui_font(FontWeight::NORMAL), style::ui_font(FontWeight::BOLD));
    let widths: Vec<f32> = items
        .iter()
        .map(|it| {
            let name = style::text_width(shown_name(it), style::DETAIL_SIZE, plain.clone());
            let value = style::text_width(it.value.clone(), style::SMALL_SIZE, bold.clone());
            swatch_w(it) + f32::from(name + value) + m::TIGHT + 2.0 * m::SPACING
        })
        .collect();
    let n = widths.len();
    if n < 2 || widths.iter().sum::<f32>() <= width {
        return widths;
    }
    let columns = |across: usize| -> Vec<f32> { (0..across).map(|c| widths.iter().skip(c).step_by(across).copied().fold(0.0, f32::max)).collect() };
    let across = (2..n).rev().find(|&a| columns(a).iter().sum::<f32>() <= width).unwrap_or(1);
    // Balance the rows when the new grouping still fits. It can move
    // two wide items out of the same column and into adjacent columns.
    let even = n.div_ceil(n.div_ceil(across));
    let balanced = columns(even);
    if even < across && balanced.iter().sum::<f32>() > width { columns(across) } else { balanced }
}

/// How tall a [`legend`] of `items` is in `width`.
pub fn legend_height(width: f32, items: &[LegendItem]) -> f32 {
    items.len().div_ceil(legend_columns(width, items).len().max(1)) as f32 * FACT_ROW
}

/// Swatches, names and values in a row, wrapping, in the document's text
/// colours, drawn in `r`.
pub fn legend(g: &mut Painter, r: Bounds<Pixels>, items: &[LegendItem]) {
    if items.is_empty() || r.size.width <= px(0.) {
        return;
    }
    let p = theme::palette();
    let text = style::c(p.document_text);
    // (Names quieter than their values, but readable, 4.5:1 on the card,
    // as `style::secondary_text` is on a panel: half the text's opacity
    // was paler, Codex's look at kache's.)
    let dark = p.mode == olo_theme::ThemeMode::Dark;
    let dim = style::c(olo_theme::readable(olo_theme::mix(p.document_text, p.document_background, if dark { 0.37 } else { 0.42 }), p.document_background, 4.5));
    let columns = legend_columns(f32::from(r.size.width), items);
    let wrapped = columns.len() < items.len();
    crate::review::own_grid(g, r);
    let (plain, bold) = (style::ui_font(FontWeight::NORMAL), style::ui_font(FontWeight::BOLD));
    g.with_content_mask(Some(olo_interface::ContentMask { bounds: r }), |g| {
        for (row, group) in items.chunks(columns.len()).enumerate() {
            let mid = r.top() + px(row as f32 * FACT_ROW + FACT_ROW / 2.0);
            let baseline = style::baseline_at(g, mid, style::DETAIL_SIZE);
            let mut left = r.left();
            for (it, &width) in group.iter().zip(&columns) {
                if it.color.a > 0.0 {
                    let swatch = style::snap_centred(g, point(left + px(SWATCH / 2.0), mid), SWATCH, SWATCH);
                    g.paint_quad(olo_interface::fill(swatch, it.color).corner_radii(px(2.0)));
                }
                let start = left + px(swatch_w(it));
                let end = left + px(width - 2.0 * m::SPACING);
                left += px(width);
                let name = shown_name(it);
                // A single column may be narrower than one pair. Keep the
                // reading visible and let the kit offer the full name in a tip.
                if end > r.right() {
                    let room = (r.right() - start).max(px(0.));
                    let available = room - px(style::DETAIL_SIZE + m::TIGHT);
                    if it.value.is_empty() || available < px(style::SMALL_SIZE) {
                        style::label_on_baseline_fit(g, start, baseline, style::Align::Left, name, style::DETAIL_SIZE, plain.clone(), dim, room);
                        continue;
                    }
                    let value = style::text_width(it.value.clone(), style::SMALL_SIZE, bold.clone()).min(available);
                    style::label_on_baseline_fit(g, start, baseline, style::Align::Left, name, style::DETAIL_SIZE, plain.clone(), dim, room - value - px(m::TIGHT));
                    style::label_on_baseline_fit(g, r.right(), baseline, style::Align::Right, it.value.clone(), style::SMALL_SIZE, bold.clone(), text, available);
                    continue;
                }
                let label = style::label_on_baseline(g, start, baseline, style::Align::Left, name, style::DETAIL_SIZE, plain.clone(), dim);
                let (x, align) = if wrapped { (end, style::Align::Right) } else { (label.right() + px(m::TIGHT), style::Align::Left) };
                style::label_on_baseline(g, x, baseline, align, it.value.clone(), style::SMALL_SIZE, bold.clone(), text);
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reading(name: &str, value: &str, y: f32) -> Reading {
        Reading { name: name.to_owned().into(), value: value.to_owned().into(), color: olo_interface::red(), y: px(y) }
    }

    #[test]
    fn tray_bars_keep_each_core_and_the_peaks_in_a_dense_strip() {
        use crate::lint;
        use olo_interface::{Cx, View};

        const CORES: [f32; 8] = [0.22, 0.17, 0.44, 0.35, 0.12, 0.28, 0.21, 0.37];
        struct Bars;
        impl View for Bars {
            type Message = ();

            fn body(&mut self, _: &mut Cx<Self>) -> Element {
                canvas(|g, _| {
                    let ink = olo_interface::hsla(0.6, 0.8, 0.5, 1.);
                    for (x, y, width) in [(12., 12., 16.), (39.375, 12.625, 17.)] {
                        let tray = Bounds::new(point(px(x), px(y)), size(px(width), px(16.)));
                        let inner = paint_well(g, tray, &theme::palette());
                        paint_bars(g, inner, &CORES, ink);
                    }
                    let s = g.scale_factor();
                    let strip = |x: f32, width: f32| Bounds::new(point(px(x / s), px(64. / s)), size(px(width / s), px(12. / s)));
                    for width in 8..=15 {
                        paint_bars(g, strip(16. * (width - 8) as f32, width as f32), &CORES, ink);
                    }
                    paint_bars(g, Bounds::new(point(px(5.), px(86.)), size(px(104.), px(12. / s))), &CORES, ink);
                    // The peaks are in different places in the four groups.
                    paint_bars(g, strip(128., 4.), &[0., 1., 0.5, 0., 0., 0., 0.25, f32::NAN, 0.75, 0.], ink);
                })
                .size_full()
            }
        }

        let _lint = lint::Lint::new();
        let window = crate::open_window(crate::WindowOptions::new("Bars", 180., 110.), |_| Bars);
        for (scale, wide_gap) in [(1., 2), (1.25, 2), (1.5, 3), (1.75, 3), (2., 4)] {
            window.with(move |cx| cx.set_headless_scale(scale));
            lint::until_drawn(&window, "bars at the new scale", move |_, cx| cx.scale_factor() == scale);
            let fills = lint::drawn(&window, crate::review::drawn_fills);
            let pixel = |v: f32| (v * scale).round() as i32;
            let bars = |x, bottom, width| {
                fills
                    .iter()
                    .filter(|f| f.color == [0.6, 0.8, 0.5, 1.])
                    .map(|f| f.rect)
                    .filter(|r| pixel(r.bottom()) == bottom && (x..x + width).contains(&pixel(r.left())))
                    .map(|r| (pixel(r.left()) - x, pixel(r.right()) - x, pixel(r.height())))
                    .collect::<Vec<_>>()
            };
            let check = |x, bottom, width, height, gap| {
                let ink = bars(x, bottom, width);
                let levels: Vec<_> = ink.iter().map(|r| r.2).collect();
                assert_eq!(levels, CORES.map(|v| (v * height as f32).round() as i32), "at {scale}× in {width} pixels");
                assert_eq!((ink[0].0, ink[7].1), (0, width));
                assert!(ink.iter().all(|r| r.0 < r.1 && (width >= 15 || r.1 == r.0 + 1)));
                assert!(ink.windows(2).all(|r| r[1].0 - r[0].1 == gap || (width < 15 && r[1].0 == r[0].1)), "at {scale}×: {ink:?}");
            };
            let inset = 2 * scale.floor() as i32;
            let side = pixel(16.) - 2 * inset;
            check(pixel(12.) + inset, pixel(28.) - inset, side, side, 1);
            check(pixel(39.375) + inset, pixel(28.625) - inset, pixel(56.375) - pixel(39.375) - 2 * inset, side, 1);
            check(pixel(5.), pixel(86.) + 12, pixel(109.) - pixel(5.), 12, wide_gap);
            for width in 8..=15 {
                check(16 * (width - 8), 76, width, 12, 1);
            }
            assert_eq!(bars(128, 76, 4), [(0, 1, 12), (1, 2, 6), (2, 3, 3), (3, 4, 9)], "at {scale}×");
        }
        window.close();
    }

    #[test]
    fn a_scrolled_graph_reads_the_visible_point_in_plot_coordinates() {
        let plot = Bounds::new(point(px(38.), px(237.)), size(px(270.), px(48.)));
        let state = GraphState { inner: plot, drawn_at: plot.origin, now: 60., span: 60., ..Default::default() };
        let window = point(px(18.), px(141.));
        let at = state.hit(point(px(153.), px(165.)), window).unwrap();
        assert_eq!(at, plot.center());
        assert_eq!(state.time_at(at.x), 30.);
        assert!(state.hit(point(px(153.), px(190.)), window).is_none());
    }

    #[test]
    fn numbered_places_use_the_same_sample_as_the_label() {
        let plot = Bounds::new(point(px(0.), px(0.)), size(px(100.), px(48.)));
        let mut state = GraphState { inner: plot, now: 1., span: 1., places: true, ..Default::default() };
        let series = Series::new("Runs", olo_interface::red(), Rc::new([(0., 10.), (1., 90.)].into()));
        assert_eq!(series.at(state.time_at(px(75.))), Some(90.));
        state.places = false;
        assert_eq!(series.at(state.time_at(px(75.))), Some(10.));
    }

    #[test]
    fn readout_fits_on_both_axes_across_the_tile_and_the_wide_graph() {
        let lines = [reading("Graphics memory", "241 MB", 162.0), reading("Memory", "4.5 GB", 144.0)];
        for (w, h) in [(270, 48), (636, 482)] {
            let plot = Bounds::new(point(px(43.0), px(138.0)), size(px(w as f32), px(h as f32)));
            for scale in [1.0, 1.25, 1.5, 1.75, 2.0] {
                let tip = readout_layout(plot, plot.center(), &lines, "30 s ago".into(), scale).unwrap();
                assert_eq!(tip.rows[1].1.as_str(), "Graphics memory: 241 MB");
                assert_eq!(tip.rows[2].1.as_str(), "Memory: 4.5 GB");
                if w == 636 {
                    assert_eq!(tip.bounds.origin, plot.center() + point(px(10.0), px(10.0)));
                    assert_eq!(tip.pad, 3.0);
                }
                for (lo, hi, extent) in [(plot.left(), plot.right(), tip.bounds.size.width), (plot.top(), plot.bottom(), tip.bounds.size.height)] {
                    let first = (lo * scale).ceil() / scale;
                    let last = (hi * scale).floor() / scale;
                    for i in 0..(f32::from(last - first) * scale) as usize {
                        let origin = beside(first + px(i as f32 / scale), extent, first, last);
                        assert!((origin * scale).round() / scale >= lo);
                        assert!(((origin + extent) * scale).round() / scale <= hi);
                    }
                }
            }
        }
    }

    #[test]
    fn readout_keeps_the_value_and_unit_before_the_name() {
        let name = "W".repeat(200);
        let value = format!("7{} MB", "4".repeat(59));
        let lines = [reading(&name, "241 MB", 10.0)];
        let width = |text: &str| style::text_width(text.to_owned(), style::SMALL_SIZE, style::ui_font(FontWeight::NORMAL));
        for w in [width("WW…: 241 MB"), px(900.0)] {
            let plot = Bounds::new(point(px(0.0), px(0.0)), size(w + px(22.0), px(60.0)));
            let tip = readout_layout(plot, plot.center(), &lines, "now".into(), 1.0).unwrap();
            let text = tip.rows[1].1.as_str();
            if w == px(900.0) {
                assert!(width(text.strip_suffix(": 241 MB").unwrap()) <= px(20.0 * style::SMALL_SIZE));
            } else {
                assert_eq!(text, "241 MB");
            }
        }
        for (name, value) in [(name.as_str(), "241 MB"), ("Disk", value.as_str()), (name.as_str(), value.as_str())] {
            let plot = Bounds::new(point(px(0.0), px(0.0)), size(px(160.0), px(60.0)));
            let tip = readout_layout(plot, plot.center(), &[reading(name, value, 10.0)], "Wednesday".repeat(10).into(), 1.0).unwrap();
            let text = &tip.rows[1].1;
            assert!(tip.rows[0].1.ends_with('…'));
            assert!(text.contains('…') && text.ends_with(" MB"), "{text}");
            assert!(if value == "241 MB" { text.ends_with("…: 241 MB") } else { text.starts_with('7') });
            assert!(style::text_width(text, style::SMALL_SIZE, style::ui_font(FontWeight::NORMAL)) + px(22.0) <= plot.size.width);
            assert!(tip.bounds.left() >= plot.left() && tip.bounds.right() <= plot.right());
        }
    }

    #[test]
    fn readout_keeps_the_nearest_values_in_series_order_on_a_short_plot() {
        let lines: Vec<_> = (0..12).map(|i| reading("Disk", &i.to_string(), 1.0 + i as f32 * 3.0)).collect();
        let tip = |w, h, y, count| {
            let plot = Bounds::new(point(px(0.0), px(0.0)), size(px(w), px(h)));
            readout_layout(plot, point(px(w / 2.0), px(y)), &lines[..count], "now".into(), 1.0)
        };
        for n in [1, 2, 12] {
            assert!(tip(200.0, 15.0, 1.0, n).is_none());
            assert!(tip(22.0, 100.0, 1.0, n).is_none());
            let one = tip(200.0, 16.0, 1.0, n).unwrap();
            assert_eq!(one.rows.len(), 1);
            assert_eq!(one.rows[0].1.as_str(), "0  now");
            assert!(one.rows[0].0.is_some());
            assert_eq!(tip(200.0, 43.0, 1.0, n).unwrap().rows.len(), 2);
            assert_eq!(tip(200.0, 44.0, 1.0, n).unwrap().rows.len(), (n + 1).min(3));
            assert_eq!(tip(200.0, 184.0, 1.0, n).unwrap().rows.len(), n + 1);
        }
        let compact = tip(36.0, 44.0, 18.0, 12).unwrap();
        assert_eq!(compact.rows[0].1.as_str(), crate::words::count(10, "+1", "+{n}"));
        let middle = tip(200.0, 44.0, 18.0, 12).unwrap();
        assert!(middle.bounds.bottom() <= px(44.0) && middle.pad < 3.0);
        assert!(middle.rows[0].1.ends_with(&crate::words::count(10, "+1 more", "+{n} more")));
        assert_eq!(middle.rows[1].1.as_str(), "Disk: 5");
        assert_eq!(middle.rows[2].1.as_str(), "Disk: 6");
        assert_eq!(tip(200.0, 44.0, 42.0, 12).unwrap().rows[2].1.as_str(), "Disk: 11");
    }

    #[test]
    fn a_wrapped_legend_aligns_readings_without_losing_names() {
        use crate::lint;
        use olo_interface::{Cx, View};

        type Readings = &'static [(&'static str, &'static str)];
        const RATES: Readings = &[("Network receive", "507 KB/s"), ("Network send", "26.4 KB/s"), ("Disk read", "3.1 MB/s"), ("Disk write", "239 KB/s")];
        // The longer name has the shorter reading. Each pair fits in
        // 176 points, but a column made from both maxima would not.
        const NARROW: Readings = &[("Schreiben aufs Laufwerk", "0 B/s"), ("Lesen", "1.024,5 MB/s")];
        // At three across the wide items share a column. At two they do not fit.
        const UNEVEN: Readings = &[("Netzwerkempfang", "9 KB/s"), ("In", "0"), ("Out", "1"), ("Schreiben aufs Laufwerk", "0 B/s")];
        const CASES: &[(f32, f32, usize, Readings)] = &[(8., 640., 4, RATES), (40., 484., 2, RATES), (88., 300., 1, RATES), (172., 176., 1, NARROW), (220., 340., 3, UNEVEN)];

        struct Legends;
        impl View for Legends {
            type Message = ();

            fn body(&mut self, _: &mut Cx<Self>) -> Element {
                canvas(|g, _| {
                    for &(top, width, _, pairs) in CASES {
                        let items: Vec<_> = pairs.iter().map(|&(name, value)| LegendItem { color: olo_interface::red(), name: name.to_owned().into(), value: value.into() }).collect();
                        let band = Bounds::new(point(px(9.), px(top)), size(px(width), px(legend_height(width, &items))));
                        legend(g, band, &items);
                    }
                    let cramped = LegendItem { color: olo_interface::red(), name: NARROW[0].0.into(), value: "8 GB".into() };
                    legend(g, Bounds::new(point(px(9.), px(268.)), size(px(120.), px(FACT_ROW))), &[cramped]);
                })
                .size_full()
            }
        }

        let _lint = lint::Lint::new();
        let window = crate::open_window(crate::WindowOptions::new("Legends", 660., 296.), |_| Legends);
        for scale in [1., 1.25, 1.5, 1.75, 2.] {
            window.with(move |cx| cx.set_headless_scale(scale));
            lint::until_drawn(&window, "legends at the new scale", move |_, cx| cx.scale_factor() == scale);
            let (ink, tips) = lint::drawn(&window, |cx| (crate::review::drawn_text(cx), cx.cut_texts()));
            assert!(ink.iter().any(|t| t.label == "8 GB" && t.rect.right() <= 129.));
            assert!(tips.iter().any(|(b, full)| b.top() >= px(268.) && full.as_str() == NARROW[0].0));
            for &(top, width, across, pairs) in CASES {
                let line = |i: usize, label: &str| {
                    let y = top + (i / across) as f32 * FACT_ROW;
                    ink.iter().find(|t| t.label == label && (y..y + FACT_ROW).contains(&t.middle)).unwrap_or_else(|| panic!("missing {label} at {width} pt, {scale}×"))
                };
                for (i, &(name, value)) in pairs.iter().enumerate() {
                    let (a, b) = (line(i, name), line(i, value));
                    assert_eq!(a.baseline, b.baseline);
                    assert!(a.rect.right() + 4. <= b.rect.left() && b.rect.right() <= 9. + width, "{name}, {value} at {width} pt, {scale}×");
                    if i >= across {
                        let above = i - across;
                        assert_eq!(line(above, pairs[above].0).left, a.left);
                        assert!((line(above, pairs[above].1).rect.right() - b.rect.right()).abs() * scale <= 1.01, "{value} at {width} pt, {scale}×");
                    }
                }
            }
        }
        window.close();
    }

    #[test]
    fn whole_number_axes() {
        // (Peak, room for steps: the top and its steps, each tick whole.)
        assert_eq!(super::whole_axis(12.65, 4), (15.0, 3));
        assert_eq!(super::whole_axis(8.05, 4), (10.0, 2));
        assert_eq!(super::whole_axis(3.45, 4), (4.0, 4));
        assert_eq!(super::whole_axis(3.45, 2), (4.0, 2));
        assert_eq!(super::whole_axis(12.65, 2), (20.0, 2));
        assert_eq!(super::whole_axis(0.0, 4), (2.0, 2));
        assert_eq!(super::whole_axis(f64::NAN, 4), (2.0, 2));
        for v in [0.3, 1.0, 1.15, 2.5, 7.0, 15.0, 33.0, 99.0, 101.0, 1234.0] {
            for most in [2, 3, 4] {
                let (top, steps) = super::whole_axis(v, most);
                assert!(top >= v && steps >= 2 && steps <= most, "{v} {most}: {top} {steps}");
                let step = top / steps as f64;
                assert!((step - step.round()).abs() < 1e-9 && step >= 1.0, "{v} {most}: step {step}");
            }
        }
    }

    /// In a well, the newest sample is [`LINE_END`] in from the right
    /// edge and the oldest on the left one; the pointer's time follows
    /// the same places (Opus's look, 2026-11-28: the line ran into the
    /// frame).
    #[test]
    fn the_newest_sample_stands_inside_the_wells_right_edge() {
        let plot = Bounds { origin: point(px(10.0), px(0.0)), size: size(px(104.0), px(50.0)) };
        let at = |x: f32| time_at(plot, LINE_END, 60.0, 60.0, px(x));
        assert_eq!(at(10.0 + 104.0 - LINE_END), 60.0, "now, inside the edge");
        assert_eq!(at(10.0), 0.0, "a span ago, on the left edge");
        assert_eq!(at(10.0 + 50.0), 30.0);
        // (In the inset right of the newest sample: now, not after it.)
        assert_eq!(at(10.0 + 104.0 - 2.0), 60.0, "inside the inset");
        assert_eq!(at(5.0), 0.0, "left of the plot: a span ago");
        // (Out of a well: on the edge, as before.)
        assert_eq!(time_at(plot, 0.0, 60.0, 60.0, px(114.0)), 60.0);
    }

    /// A count axis to a top of its own has whole-number ticks too: the
    /// most steps up to the room's it divides into whole, else its ends.
    #[test]
    fn a_count_axis_to_a_given_top_has_whole_ticks() {
        assert_eq!((whole_steps(15.0, 4), whole_steps(16.0, 4), whole_steps(10.0, 2), whole_steps(7.0, 4)), (3, 4, 2, 1));
        for (top, most) in [(15.0, 4), (7.0, 4), (100.0, 4), (9.0, 2)] {
            let steps = whole_steps(top, most);
            assert!((0..=steps).all(|i| (top * i as f64 / steps as f64).fract() == 0.0), "{top} in {steps}");
        }
    }

    #[test]
    fn nice_tops() {
        assert_eq!(nice_ceiling(0.0), 1.0);
        assert_eq!(nice_ceiling(3.2), 5.0);
        assert_eq!(nice_ceiling(12_000.0), 20_000.0);
        assert_eq!(nice_ceiling(100.0), 100.0);
    }

    #[test]
    fn values_at_a_time() {
        let samples: VecDeque<(f64, f64)> = [(1.0, 10.0), (2.0, f64::NAN), (3.0, 30.0)].into_iter().collect();
        let s = Series::new("x", olo_interface::red(), Rc::new(samples));
        assert_eq!(s.at(0.5), None);
        assert_eq!(s.at(1.5), Some(10.0));
        // A gap reads as nothing.
        assert_eq!(s.at(2.5), None);
        assert_eq!(s.at(9.0), Some(30.0));
        assert_eq!(s.latest(), Some(30.0));
        assert_eq!(ago(0.4, false), "now");
        assert_eq!(ago(0.4, true), "<1 s ago");
        assert_eq!(ago(1.2, true), "1 s ago");
        assert_eq!(ago(30.0, false), "30 s ago");
    }

    /// Wells and their gaps are whole device pixels: as they were at
    /// 1×, 1.5× and 2×, and at 1.25× three pixels apart, not two and
    /// three by turns.
    #[test]
    fn cells_are_on_device_pixels() {
        // Two rows of 14-point wells, 2 apart, in 30 points.
        for (scale, well, gap) in [(1.0, 14.0, 2.0), (1.25, 17.0, 3.0), (1.5, 21.0, 3.0), (1.75, 24.0, 4.0), (2.0, 28.0, 4.0)] {
            let (size, between) = on_pixels(14.0, 2.0, 39, 2, 628.0, 30.0, scale);
            assert_eq!((size * scale, between * scale), (well, gap), "at {scale}×");
            assert!(2.0 * size + between <= 30.0, "at {scale}×");
        }
        // A strip of 12-point wells.
        assert_eq!(on_pixels(12.0, 2.0, 25, 1, 628.0, 12.0, 1.25), (15.0 / 1.25, 3.0 / 1.25));
    }

    #[test]
    fn cells_fit() {
        // Two rows of 14: 40 cells in 200 points shrink until they fit.
        let (size, cols, rows) = fit(14.0, 2.0, 40, 200.0, 30.0);
        assert!(cols * rows >= 40, "{size} {cols} {rows}");
        assert_eq!(fit(12.0, 2.0, 3, 200.0, 12.0), (12.0, 14, 1));
    }
}

/// Bars rise from the bottom of `bounds`, one per level (0 to 1).
/// Leave a device pixel between them wherever it fits. When there
/// are more levels than pixels, each column shows the peak of a
/// group of adjacent levels.
pub fn paint_bars(g: &mut Painter, bounds: Bounds<Pixels>, levels: &[f32], color: Hsla) {
    let scale = g.scale_factor();
    let edge = |p: Pixels| (f32::from(p) * scale).round();
    let left = edge(bounds.left());
    let width = (edge(bounds.right()) - left) as usize;
    let count = width.min(levels.len());
    if count == 0 {
        return;
    }
    let bottom = edge(bounds.bottom());
    let height = bottom - edge(bounds.top());
    // Give every bar a column before spending pixels on gaps. Divide
    // both totals at shared boundaries to avoid rounding a gap away.
    let gap = (0.15 * width as f32 / count as f32).max(1.).min(2. * scale).round() as usize;
    let gaps = (gap * (count - 1)).min(width - count);
    let ink = width - gaps;
    let boundary = |i: usize, pixels: usize, n: usize| (i * pixels + n / 2) / n;
    let mut start = 0usize;
    for i in 0..count {
        let value = if count == levels.len() {
            levels[i]
        } else {
            let group = &levels[i * levels.len() / count..(i + 1) * levels.len() / count];
            group.iter().copied().filter(|v| v.is_finite()).fold(0., f32::max)
        };
        let level = if value.is_finite() { value.clamp(0., 1.) } else { 0. };
        let top = (bottom - height * level).round();
        let before = if count == 1 { 0 } else { boundary(i, gaps, count - 1) };
        let end = boundary(i + 1, ink, count);
        let x = |column: usize| px((left + (column + before) as f32) / scale);
        style::fill_rect(g, Bounds::from_corners(point(x(start), px(top / scale)), point(x(end), px(bottom / scale))), color);
        start = end;
    }
}

/// Levels (0 to 1) across `bounds`, each a band of its own over the one
/// before (the first fullest): a meter, as a volume's fullness.
pub fn paint_meter(g: &mut Painter, bounds: Bounds<Pixels>, levels: &[f32], color: Hsla) {
    if levels.is_empty() {
        return;
    }
    let h = f32::from(bounds.size.height) / levels.len() as f32;
    for (i, v) in levels.iter().enumerate() {
        let v = if v.is_finite() { v.clamp(0.0, 1.0) } else { 0.0 };
        let top = f32::from(bounds.top()) + h * i as f32;
        let c = if i == 0 { color } else { color.opacity(0.6) };
        let r = style::snap(g, Bounds::from_corners(point(bounds.left(), px(top)), point(bounds.left() + px(f32::from(bounds.size.width) * v), px(top + h))));
        style::fill_rect(g, r, c);
    }
}

/// The sunken well a small graph sits in (the document's ground, its
/// edge sunken), and the inside it leaves.
pub fn paint_well(g: &mut Painter, bounds: Bounds<Pixels>, p: &olo_theme::Palette) -> Bounds<Pixels> {
    let rect = style::snap(g, bounds);
    let inner = style::inset(g, rect, 2.0);
    style::fill_rect(g, inner, style::c(p.document_background));
    style::sunken(g, rect, p, false);
    inner
}

/// Levels (0 to 1) as a heatmap: a grid of cells across `bounds`, one a
/// level, each `ground` mixed toward `hot` as far as its level (a
/// processor's cores, idle to busy), laid out in as many rows as makes
/// the cells biggest, a device pixel apart.
pub fn paint_heatmap(g: &mut Painter, bounds: Bounds<Pixels>, levels: &[f32], ground: olo_theme::Rgba, hot: olo_theme::Rgba) {
    paint_heatmap_by(g, bounds, levels, |v| olo_theme::mix(ground, hot, 0.12 + 0.88 * if v.is_finite() { v.clamp(0.0, 1.0) } else { 0.0 }));
}

/// A level of use as a colour: the palette's green at none, its yellow
/// at half, its red at all (where full is what to watch: a Token Manager
/// quota used up).
pub fn usage_colour(p: &olo_theme::Palette, used: f32) -> olo_theme::Rgba {
    use olo_theme::Hue;
    let u = used.clamp(0.0, 1.0);
    if u < 0.5 { olo_theme::mix(p.hue(Hue::Green), p.hue(Hue::Yellow), u * 2.0) } else { olo_theme::mix(p.hue(Hue::Yellow), p.hue(Hue::Red), (u - 0.5) * 2.0) }
}

/// A heatmap whose cells are coloured by `colour` from their level (as
/// given: NaN for none), laid out as `paint_heatmap`'s.
pub fn paint_heatmap_by(g: &mut Painter, bounds: Bounds<Pixels>, levels: &[f32], colour: impl Fn(f32) -> olo_theme::Rgba) {
    let n = levels.len();
    if n == 0 {
        return;
    }
    let (w, h) = (f32::from(bounds.size.width), f32::from(bounds.size.height));
    let (rows, cols) = heatmap_grid(n, w, h);
    let gap = 1.0 / g.scale_factor();
    let (cw, ch) = ((w - gap * (cols - 1) as f32) / cols as f32, (h - gap * (rows - 1) as f32) / rows as f32);
    for (i, v) in levels.iter().enumerate() {
        let (r, c) = (i / cols, i % cols);
        let x = f32::from(bounds.left()) + c as f32 * (cw + gap);
        let y = f32::from(bounds.top()) + r as f32 * (ch + gap);
        let cell = style::snap(g, Bounds::from_corners(point(px(x), px(y)), point(px(x + cw), px(y + ch))));
        style::fill_rect(g, cell, style::c(colour(*v)));
    }
}

/// The rows and columns `n` cells are laid out in across `w` by `h`: as
/// many rows as make the cells biggest (squarest on a tie).
pub fn heatmap_grid(n: usize, w: f32, h: f32) -> (usize, usize) {
    let n = n.max(1);
    (1..=n)
        .map(|rows| (rows, n.div_ceil(rows)))
        .max_by(|a, b| {
            let size = |(r, c): (usize, usize)| (w / c as f32).min(h / r as f32);
            size(*a).total_cmp(&size(*b))
        })
        .unwrap_or((1, n))
}

#[cfg(test)]
mod heatmap_tests {
    /// Sixteen cores: four by four in a tray icon's square, one row of
    /// sixteen in a row's strip.
    #[test]
    fn a_heatmaps_grid() {
        assert_eq!(super::heatmap_grid(16, 14.0, 14.0), (4, 4));
        assert_eq!(super::heatmap_grid(16, 150.0, 12.0), (1, 16));
        assert_eq!(super::heatmap_grid(16, 150.0, 30.0), (2, 8));
        assert_eq!(super::heatmap_grid(1, 20.0, 20.0), (1, 1));
    }
}

/// A small graph of timed `points` (seconds, level 0 to 1, oldest first),
/// `now` at `bounds`' right edge and `span` seconds back its left, filled
/// under its line if `fill`: it scrolls as time passes, not a step a
/// reading (Deskbar's widgets; ask for the next drawing with
/// `Painter::paint_again_within`). A NaN level is a gap.
pub fn paint_trace(g: &mut Painter, bounds: Bounds<Pixels>, points: &[(f64, f32)], now: f64, span: f64, color: Hsla, fill: bool) {
    if points.len() < 2 || span <= 0.0 {
        return;
    }
    let w = f32::from(bounds.size.width);
    let h = f32::from(bounds.size.height);
    let at = |t: f64, v: f32| point(bounds.right() - px(((now - t) / span) as f32 * w), bounds.bottom() - px(0.75 + v.clamp(0.0, 1.0) * (h - 1.5)));
    let start = points.partition_point(|(t, _)| *t < now - span).saturating_sub(1);
    g.with_content_mask(Some(olo_interface::ContentMask { bounds }), |g| {
        g.paint_layer(bounds, |g| {
            for pair in points[start..].windows(2) {
                let ((t0, v0), (t1, v1)) = (pair[0], pair[1]);
                if !v0.is_finite() || !v1.is_finite() {
                    continue;
                }
                let (a, b) = (at(t0, v0), at(t1, v1));
                if fill {
                    g.paint_area(a, b, bounds.bottom(), color.opacity(0.3));
                }
                g.paint_segment(a, b, px(1.25), true, color);
            }
        });
    });
}
