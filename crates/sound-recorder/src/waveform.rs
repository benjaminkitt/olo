//! Horizontal positions, selection, playback and edits all use project
//! frames. Only the visible tracks and columns are drawn.

use std::{
    cell::{Cell, RefCell},
    ops::Range,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use crate::{
    Activity, Workspace,
    audio::{Envelope, Peak},
    controls::clock,
    mix::Mix,
    timeline::{Channels, Document, Effect},
};
use olo_kit::{
    Bounds, CursorStyle, Cx, Element, FontWeight, InteractiveElement as _, KeyDownEvent, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, Painter, ParentElement as _, Pixels, Point,
    ScrollWheelEvent, Styled as _, View, agent, app_kit::pool, div, menu, metrics as m, palette, point, px, style, theme, tr, widgets::Button,
};

#[derive(Clone, Copy)]
struct Layout {
    plot: Bounds<Pixels>,
    first: usize,
    count: usize,
}

impl Layout {
    fn frame(&self, x: Pixels, view: &Range<usize>) -> usize {
        let pos = f32::from(x - self.plot.left()) / f32::from(self.plot.size.width).max(1.);
        view.start + (view.len() as f64 * pos.clamp(0., 1.) as f64).round() as usize
    }

    fn lane(&self, y: Pixels) -> usize {
        let pos = f32::from(y - self.plot.top()) / f32::from(self.plot.size.height).max(1.);
        self.first + ((pos * self.count as f32) as usize).min(self.count - 1)
    }
}

#[derive(Clone, PartialEq, Eq)]
struct Detail {
    version: u64,
    track: usize,
    span: Range<usize>,
    action: u64,
}

#[derive(Default)]
pub struct Plot {
    layout: Cell<Option<Layout>>,
    labels: RefCell<Vec<(Bounds<Pixels>, usize)>>,
    moving: Option<(usize, usize)>,
    ready: Option<(Detail, Envelope)>,
    fetching: Option<(Detail, Arc<AtomicBool>)>,
}

impl Drop for Plot {
    fn drop(&mut self) {
        if let Some((_, stop)) = &self.fetching {
            stop.store(true, Ordering::Release)
        }
    }
}

impl Workspace {
    /// The overview stays on screen while the selected track is read
    /// at sample resolution. Moving the viewport cancels the old request.
    fn request_detail(&mut self, cx: &mut Cx<Self>) {
        let Some(d) = &self.doc else { return };
        let key = Detail { version: d.version, track: d.track, span: d.view.clone(), action: self.serial };
        if self.plot.ready.as_ref().is_some_and(|(k, _)| *k == key) || self.plot.fetching.as_ref().is_some_and(|(k, _)| *k == key) {
            return;
        }
        if let Some((_, cancel)) = self.plot.fetching.take() {
            cancel.store(true, Ordering::Release)
        }
        self.plot.ready = None;
        if !self.idle() || d.view.is_empty() || d.view.len() > 65536 {
            return;
        }
        if d.assets.iter().all(|a| a.waveform.frames <= 65536 && a.take.spec.sample_rate == d.scene.rate) && d.selected().parts.iter().all(|p| p.fx.is_empty()) {
            return;
        }
        let mix = Mix::isolated(d);
        let cancel = Arc::new(AtomicBool::new(false));
        self.plot.fetching = Some((key.clone(), cancel.clone()));
        let owner = cx.doer();
        pool::run(move || {
            let mut wave = Envelope::new(1);
            let result = mix.walk(key.span.clone(), |_, samples| {
                if cancel.load(Ordering::Acquire) {
                    return Err(String::new());
                }
                for [l, r] in samples {
                    wave.push([*l, *r].map(|x| Peak { low: x.min(0.), high: x.max(0.) }));
                }
                Ok(())
            });
            if result.is_ok() && !cancel.load(Ordering::Acquire) {
                owner.run(move |w, cx| {
                    if w.plot.fetching.as_ref().is_some_and(|(k, _)| *k == key) {
                        w.plot.ready = Some((key, wave));
                        w.plot.fetching = None;
                        cx.invalidate();
                    }
                });
            }
        })
        .detach();
    }

    pub fn timeline(&mut self, part: &olo_kit::parts::Part, cx: &mut Cx<Self>, height: f32) -> Element {
        self.request_detail(cx);
        let focused = self.focus.is_focused(cx) && cx.is_window_active();
        let well = div()
            .id("waveform")
            .relative()
            .w_full()
            .min_h_0()
            .flex()
            .flex_col()
            .flex_1()
            .overflow_hidden()
            .track_focus(&self.focus)
            .tab_stop()
            .on_focus_changed(|_, cx| cx.invalidate_owner())
            .on_key_down(cx.listener(Self::key));
        let recording = matches!(self.activity, Activity::Recording { .. });
        if matches!(self.activity, Activity::Recording { live: None, .. }) || !recording && self.doc.is_none() {
            return well.child(self.welcome(height));
        }
        if !recording && self.doc.as_ref().is_some_and(|d| d.assets.iter().any(|a| !a.waveform.ready())) {
            return well.items_center().justify_center().child(Button::new("Show Waveform").enabled(self.idle()).on_click(cx.listener(|w, _, cx| w.resume_waveform(cx))));
        }
        let document = self.doc.as_ref().map(|d| (d.version, d.track, d.edit.cursor, d.edit.anchor, d.view.clone()));
        let frames = if let Activity::Recording { live: Some(clip), .. } = &self.activity { clip.waveform.frames } else { 0 };
        let flags = ["ruler", "markers", "channels"].map(|name| !part.props.contains_key(name) || part.flag(name));
        let key = style::key((flags, self.serial, self.scale, self.panel, document, self.idle(), self.plot.ready.is_some(), focused, frames));
        let mut well = well
            .child(cx.canvas(move |w, g, b| w.paint_wave(g, b, focused, flags)).size_full().paint_key(key))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::press))
            .on_mouse_down(MouseButton::Right, cx.listener(Self::press))
            .on_window_mouse_move(cx.listener(|w, e: &MouseMoveEvent, cx| {
                if w.dragging && e.pressed_button == Some(MouseButton::Left) {
                    w.drag(e.position, false, cx)
                }
            }))
            .on_window_mouse_up(cx.listener(|w, e: &MouseUpEvent, cx| {
                if w.dragging && e.button == MouseButton::Left {
                    w.drag(e.position, true, cx);
                    w.dragging = false;
                }
            }))
            .on_wheel_turn(cx.listener(Self::wheel));
        if let Activity::Playing(p) = &self.activity
            && let Some(d) = &self.doc
            && d.view.contains(&p.head)
        {
            let fraction = (p.head - d.view.start) as f32 / d.view.len().max(1) as f32;
            well = well.child(
                cx.canvas(move |w, g, _| {
                    if let Some(layout) = w.plot.layout.get() {
                        let plot = layout.plot;
                        let x = plot.left() + plot.size.width * fraction;
                        olo_kit::review::unrecorded(g, |g| style::vline(g, x, plot.top(), plot.bottom(), style::c(theme::palette().document_text)));
                    }
                })
                .absolute()
                .size_full(),
            );
        }
        well
    }

    fn press(&mut self, e: &MouseDownEvent, cx: &mut Cx<Self>) {
        if !self.idle() {
            return;
        }
        let Some(layout) = self.plot.layout.get() else { return };
        self.focus.focus(cx);
        // The ruler and marker band are shared by all tracks.
        if e.position.y >= layout.plot.top() && e.position.y < layout.plot.bottom() {
            self.select_track(layout.lane(e.position.y), cx);
        }
        let Some(d) = &mut self.doc else { return };
        let at = layout.frame(e.position.x, &d.view);
        if e.button == MouseButton::Right {
            let popup = self.edit_menu(cx);
            let choose = cx.listener(|w, cmd: &str, cx| {
                w.command(cmd, cx);
            });
            menu::context_menu(cx, popup, e.position, choose);
        } else if e.position.y < layout.plot.top() - px(2.) && e.position.x >= layout.plot.left() {
            let frame = self
                .plot
                .labels
                .borrow()
                .iter()
                .find(|(bounds, _)| bounds.contains(&e.position))
                .map(|(_, at)| *at)
                .or_else(|| d.scene.markers.iter().rev().find(|m| m.at >= d.view.start && m.at <= at).map(|m| m.at))
                .unwrap_or(at);
            d.seek(frame, e.modifiers.shift);
            self.inspector.sync(d, cx);
        } else if e.position.x < layout.plot.left() - px(3.) {
            self.show("mixer", cx);
        } else if e.click_count >= 2 {
            let selected = d.selected().region(at).unwrap_or_else(|| d.edit.frames.clone());
            d.edit.anchor = selected.start;
            d.edit.cursor = selected.end;
            self.inspector.sync(d, cx);
        } else {
            self.dragging = true;
            self.plot.moving = if e.modifiers.alt { d.selected().region(at).map(|r| (at, at - r.start)) } else { None };
            if self.plot.moving.is_none() {
                d.seek(at, e.modifiers.shift);
                self.inspector.sync(d, cx);
            }
        }
        cx.stop_propagation();
        cx.invalidate();
    }

    fn drag(&mut self, pos: Point<Pixels>, finish: bool, cx: &mut Cx<Self>) {
        let (Some(d), Some(layout)) = (&mut self.doc, self.plot.layout.get()) else { return };
        let at = layout.frame(pos.x, &d.view);
        if let Some((from, grabbed)) = self.plot.moving {
            if finish {
                if !d.move_clip(from, layout.lane(pos.y), at.saturating_sub(grabbed)) && at != from {
                    self.error = Some(tr!("Move the clip to a gap long enough to hold it.").into());
                }
                self.plot.moving = None;
            }
        } else {
            d.edit.cursor = at;
            if finish {
                self.inspector.sync(d, cx);
            }
        }
        cx.invalidate_at_frame();
    }

    fn wheel(&mut self, e: &ScrollWheelEvent, cx: &mut Cx<Self>) {
        if !self.idle() {
            return;
        }
        let (Some(d), Some(layout)) = (&mut self.doc, self.plot.layout.get()) else { return };
        let delta = e.delta.pixel_delta(px(olo_kit::WHEEL_NOTCH / 3.));
        let amount = f32::from(if delta.x.abs() > delta.y.abs() { delta.x } else { delta.y });
        if amount == 0. {
            return;
        }
        if e.modifiers.control || e.modifiers.platform {
            d.zoom(if amount > 0. { 0.75 } else { 1.33333333 }, layout.frame(e.position.x, &d.view));
        } else if e.modifiers.alt || d.view == d.edit.frames && d.scene.tracks.len() > 1 && !e.modifiers.shift {
            let next = d.track.saturating_add_signed(if amount > 0. { -1 } else { 1 });
            self.select_track(next, cx);
        } else {
            let shift = (d.view.len() as f64 / f32::from(layout.plot.size.width).max(1.) as f64 * amount as f64).round() as isize;
            d.pan(d.view.start.saturating_add_signed(-shift));
        }
        cx.stop_propagation();
        cx.invalidate_at_frame();
    }

    fn key(&mut self, e: &KeyDownEvent, cx: &mut Cx<Self>) {
        let key = &e.keystroke;
        let mods = key.modifiers;
        if mods.control || mods.platform || mods.function {
            return;
        }
        let shortcut = match key.key.as_str() {
            "space" if !e.is_held => {
                if self.idle() {
                    "play"
                } else {
                    "stop"
                }
            }
            "escape" if !self.idle() => "stop",
            "p" if matches!(self.activity, Activity::Recording { .. }) && !e.is_held => "pause",
            ">" | "<" | "." | "," if mods.shift && self.doc.is_some() => {
                let step = if matches!(key.key.as_str(), ">" | ".") { 0.25 } else { -0.25 };
                self.set_speed(self.speed + step, cx);
                cx.stop_propagation();
                return;
            }
            "delete" | "backspace" => "delete",
            "s" => "split",
            "j" => "join",
            "t" => "trim",
            "l" if !e.is_held => "loop",
            "m" => "marker",
            "[" => "previous-marker",
            "]" => "next-marker",
            "+" | "=" => "zoom-in",
            "-" => "zoom-out",
            "0" => "zoom-fit",
            "z" => "zoom-selection",
            _ if self.idle() => {
                let Some(d) = &mut self.doc else { return };
                let step = if mods.alt { 1 } else { (d.scene.rate as usize / 100).max(1) };
                let frame = match key.key.as_str() {
                    "left" => d.edit.cursor.saturating_sub(step),
                    "right" => d.edit.cursor + step,
                    "pageup" => d.edit.cursor.saturating_sub(d.view.len()),
                    "pagedown" => d.edit.cursor + d.view.len(),
                    "home" | "escape" => 0,
                    "end" => d.scene.end(),
                    "up" | "down" => {
                        let i = if key.key == "up" { d.track.saturating_sub(1) } else { d.track + 1 };
                        self.select_track(i, cx);
                        cx.stop_propagation();
                        return;
                    }
                    _ => return,
                };
                d.seek(frame, mods.shift);
                self.inspector.sync(d, cx);
                cx.invalidate();
                cx.stop_propagation();
                return;
            }
            _ => return,
        };
        if self.command(shortcut, cx) {
            cx.stop_propagation()
        }
    }

    fn paint_wave(&self, g: &mut Painter, b: Bounds<Pixels>, focused: bool, [ruler, markers, channels]: [bool; 3]) {
        let p = theme::palette();
        let bg = p.document_background;
        style::fill_rect(g, b, style::c(bg));
        style::sunken(g, b, &p, focused);
        let mut plot = style::inset(g, b, 2.);
        if plot.is_empty() {
            return;
        }
        // Track names, markers and ticks follow the timeline's own grid.
        olo_kit::review::own_grid(g, plot);
        let live = if let Activity::Recording { live, .. } = &self.activity { live.as_ref() } else { None };
        let doc = self.doc.as_ref().filter(|_| live.is_none());
        let (rate, view, current, n, range) = match (doc, live) {
            (Some(d), _) => (d.scene.rate, d.view.clone(), d.track, d.scene.tracks.len(), d.edit.selection()),
            (_, Some(c)) => (c.take.spec.sample_rate, 0..c.waveform.frames, 0, 1, 0..0),
            _ => return,
        };
        let muted = style::secondary_on(&p, bg);
        let grid = style::c(palette::mix(bg, p.document_text, 0.17));
        let accent = palette::readable(p.keyboard_navigation, bg, 3.5);
        let hair = style::hairline(g);
        let left = plot.left();
        let labels = n > 1 && plot.size.width >= px(260.);
        let gutter = if labels { style::snap_coord(g, px((f32::from(plot.size.width) * 0.22).clamp(66., 142.))) } else { px(0.) };
        let ticks = ruler && plot.size.height >= px(80.);
        let band = markers && plot.size.height >= px(168.) && doc.is_some_and(|d| d.scene.markers.iter().any(|m| view.contains(&m.at)));
        if band {
            plot.origin.y += px(m::CONTROL_HEIGHT);
            plot.size.height -= px(m::CONTROL_HEIGHT);
        }
        plot.origin.x += gutter;
        plot.size.width -= gutter;
        if ticks {
            plot.size.height -= px(m::CONTROL_HEIGHT);
        }
        let count = n.min((f32::from(plot.size.height) / 62.).floor() as usize).max(1);
        let first = (current / count * count).min(n - count);
        self.plot.layout.set(Some(Layout { plot, first, count }));
        let x = |frame: usize| plot.left() + plot.size.width * (frame.clamp(view.start, view.end).saturating_sub(view.start) as f64 / view.len().max(1) as f64) as f32;
        let bounds = |l, t, r, b| Bounds::from_corners(point(l, t), point(r, b));
        let lane = plot.size.height / count as f32;
        // Use the same device edge for the right of one column and the
        // left of the next. A half-pixel track gutter would otherwise
        // leave periodic holes at fractional scales.
        let scale = g.scale_factor();
        let left_pixel = (f32::from(plot.left()) * scale).round();
        let columns = ((f32::from(plot.right()) * scale).round() - left_pixel).max(1.) as usize;
        let edge = |i: usize| px((left_pixel + i as f32) / scale);
        let pixel = px(1. / scale);
        let solo = doc.is_some_and(|d| d.scene.tracks.iter().any(|t| t.solo));
        for i in first..first + count {
            let top = plot.top() + lane * (i - first) as f32;
            let bottom = top + lane;
            let centre = (top + bottom) / 2.;
            let track = doc.map(|d| &d.scene.tracks[i]);
            let disabled = track.is_some_and(|t| t.mute || solo && !t.solo);
            let selected = i == current;
            if selected && n > 1 {
                style::fill_rect(g, bounds(left, top, plot.right(), bottom), style::c(palette::mix(bg, accent, 0.07)));
            }
            if selected && !range.is_empty() {
                style::fill_rect(g, bounds(x(range.start), top, x(range.end), bottom), style::c(palette::mix(bg, accent, 0.23)));
            }
            if i != first {
                style::hline(g, left, plot.right(), top, grid);
            }
            if labels
                && let Some(t) = track
                && lane > px(m::LABEL_ROW)
            {
                let label = format!("{}  {}", i + 1, t.name);
                let label_at = if lane >= px(48.) { centre - px(m::LABEL_ROW / 2.) } else { centre };
                style::label_fit(
                    g,
                    left + px(m::TIGHT),
                    label_at,
                    style::Align::Left,
                    label,
                    style::DETAIL_SIZE,
                    style::mono_font(if selected { FontWeight::BOLD } else { FontWeight::NORMAL }),
                    style::c(p.document_text),
                    gutter - px(2. * m::TIGHT),
                );
                if lane >= px(48.) {
                    let suffix = if t.mute {
                        tr!("Mute")
                    } else if t.solo {
                        tr!("Solo")
                    } else {
                        ""
                    };
                    style::label_fit(
                        g,
                        left + px(m::TIGHT),
                        centre + px(m::LABEL_ROW / 2.),
                        style::Align::Left,
                        format!("{:+} dB  {suffix}", t.gain),
                        style::DETAIL_SIZE,
                        style::mono_font(FontWeight::NORMAL),
                        muted,
                        gutter - px(2. * m::TIGHT),
                    );
                }
            }
            let stereo = channels
                && lane >= px(86.)
                && (live.is_some_and(|c| c.take.spec.channels == 2) || doc.is_some_and(|d| d.scene.tracks[i].parts.iter().any(|p| d.assets[p.source].take.spec.channels == 2)));
            let channel_height = lane / if stereo { 2. } else { 1. };
            let amplitude = channel_height * 0.46;
            let mut peaks = Vec::with_capacity(columns);
            let mut maximum = f32::EPSILON;
            for column in 0..columns {
                let at = view.start + view.len() * column / columns;
                let end = view.start + view.len() * (column + 1) / columns;
                let span = at..end.max(at + 1);
                let mut pair = if let Some(c) = live {
                    c.waveform.stereo(span)
                } else if let Some(d) = doc {
                    self.plot.peak(d, i, span)
                } else {
                    [Peak::default(); 2]
                };
                let combined = pair[0].merge(pair[1]);
                if !stereo {
                    pair[0] = combined;
                }
                maximum = maximum.max(combined.high.max(-combined.low));
                peaks.push(pair);
            }
            let gain = if self.scale == "auto" { maximum.recip() } else { 1. };
            let y = |centre: Pixels, sample: f32| {
                let level = (sample * gain).clamp(-1., 1.);
                let level = if self.scale == "quiet" { level.abs().sqrt().copysign(level) } else { level };
                centre - amplitude * level
            };
            let ink = if disabled { muted } else { style::c(accent) };
            // The data and the cursor cross the grid. The reviewer still
            // sees labels, ruler ticks and controls.
            olo_kit::review::unrecorded(g, |g| {
                for channel in 0..if stereo { 2 } else { 1 } {
                    let centre = top + channel_height * (channel as f32 + 0.5);
                    style::hline(g, plot.left(), plot.right(), centre, grid);
                    for (column, pair) in peaks.iter().enumerate() {
                        let at = edge(column);
                        let peak = pair[channel];
                        if peak.low == 0. && peak.high == 0. {
                            continue;
                        }
                        style::fill_rect(g, bounds(at, y(centre, peak.high), edge(column + 1), (y(centre, peak.low) + pixel).min(bottom)), ink);
                    }
                }
                if let Some(track) = track {
                    for part in track.parts.iter().filter(|p| p.end() > view.start && p.at < view.end) {
                        let a = x(part.at);
                        let b = x(part.end());
                        style::hline(g, a, b, top + hair, ink);
                        if part.at > view.start {
                            style::vline(g, a, top, bottom, ink);
                        }
                        if part.end() < view.end {
                            style::vline(g, b, top, bottom, ink);
                        }
                    }
                }
            });
        }
        if labels {
            style::vline(g, plot.left() - hair, plot.top(), plot.bottom(), grid);
        }
        if ticks {
            let width = f32::from(plot.size.width);
            let ms = view.len() * 1000 / rate as usize;
            let by_frame = ms < 10;
            let count = ((width / 104.).floor() as usize).max(1);
            let interval = tick_interval((if by_frame { view.len() } else { ms }).div_ceil(count));
            let start = if by_frame { view.start } else { view.start * 1000 / rate as usize };
            let mut unit = start.div_ceil(interval) * interval;
            style::hline(g, plot.left(), plot.right(), plot.bottom(), grid);
            for _ in 0..=count {
                let at = if by_frame { unit } else { (unit * rate as usize + 500) / 1000 };
                if at >= view.end {
                    break;
                }
                unit += interval;
                if at < view.start {
                    continue;
                }
                if x(at) > plot.left() + px(m::TIGHT) && x(at) < plot.right() - px(m::TIGHT) {
                    style::vline(g, x(at), plot.top(), plot.bottom(), grid);
                }
                let text = if by_frame { format!("#{at}") } else { clock(at, rate) };
                let font = style::mono_font(FontWeight::NORMAL);
                let room = plot.right() - x(at) - px(2. * m::TIGHT);
                if style::text_width(text.clone(), style::DETAIL_SIZE, font.clone()) <= room {
                    style::label(g, x(at) + px(m::TIGHT), plot.bottom() + px(m::CONTROL_HEIGHT / 2.), style::Align::Left, text, style::DETAIL_SIZE, font, muted);
                }
            }
        }
        let mut flags = self.plot.labels.borrow_mut();
        flags.clear();
        if band && let Some(d) = doc {
            let middle = plot.top() - px(m::CONTROL_HEIGHT / 2.);
            if labels {
                style::label_fit(g, left + px(m::TIGHT), middle, style::Align::Left, tr!("Markers"), style::DETAIL_SIZE, style::ui_font(FontWeight::BOLD), muted, gutter - px(2. * m::TIGHT));
            }
            style::hline(g, left, plot.right(), plot.top(), grid);
            let mut occupied = plot.left();
            let mut visible = d.scene.markers.iter().filter(|m| view.contains(&m.at)).peekable();
            while let Some(mark) = visible.next() {
                let a = x(mark.at);
                let next = visible.peek().map_or(plot.right(), |m| x(m.at));
                let room = next - a - px(2. * m::TIGHT);
                let font = style::ui_font(FontWeight::NORMAL);
                let needed = style::text_width(mark.text.clone(), style::DETAIL_SIZE, font.clone());
                if needed > room && needed + px(2. * m::TIGHT) < a - occupied {
                    let text = style::label(g, a - px(m::TIGHT), middle, style::Align::Right, mark.text.clone(), style::DETAIL_SIZE, font, style::c(p.document_text));
                    flags.push((text, mark.at));
                    occupied = a;
                } else if room >= px(20.) {
                    let text = style::label_fit(g, a + px(m::TIGHT), middle, style::Align::Left, mark.text.clone(), style::DETAIL_SIZE, font, style::c(p.document_text), room);
                    flags.push((text, mark.at));
                    occupied = text.right();
                } else {
                    occupied = a;
                }
            }
        }
        if let Some(d) = doc {
            let max = plot.right() - hair;
            olo_kit::review::unrecorded(g, |g| {
                for m in &d.scene.markers {
                    if markers && view.contains(&m.at) {
                        let a = x(m.at).min(max);
                        let top = if band { plot.top() - px(m::CONTROL_HEIGHT - m::TIGHT) } else { plot.top() };
                        style::vline(g, a, top, plot.bottom(), muted);
                        let flag = if band { plot.top() - px(5.) } else { plot.top() };
                        style::fill_rect(g, bounds(a, flag, (a + px(6.)).min(plot.right()), flag + px(5.)), muted);
                    }
                }
                for frame in [range.start, range.end] {
                    if frame >= view.start && frame <= view.end {
                        style::vline(g, x(frame).min(max), plot.top(), plot.bottom(), style::c(p.document_text));
                    }
                }
            });
        }
        if self.idle() {
            g.set_cursor_style(CursorStyle::IBeam, plot)
        }
        let value = format!("{} Hz, {} frames, {}..{}, track {} of {}", rate, view.len(), range.start, range.end, current + 1, n);
        agent::record(
            g,
            agent::Node { role: "Image", name: Some(tr!("Waveform").into()), value: Some(value.into()), bounds: plot, clickable: true, enabled: self.idle(), focused, ..Default::default() },
        );
    }
}

impl Plot {
    fn peak(&self, d: &Document, i: usize, span: Range<usize>) -> [Peak; 2] {
        if let Some((key, wave)) = &self.ready
            && key.track == i
            && key.version == d.version
            && key.span == d.view
        {
            return wave.stereo(span.start - d.view.start..span.end - d.view.start);
        }
        let track = &d.scene.tracks[i];
        let skip = track.parts.partition_point(|p| p.end() <= span.start);
        let mut peak = [Peak::default(); 2];
        for part in track.parts[skip..].iter().take_while(|p| p.at < span.end) {
            let source = &d.assets[part.source];
            let start = part.at.max(span.start);
            let end = part.end().min(span.end);
            let mut envelope = source.waveform.stereo(part.source_frames(start..end, d.scene.rate, source.take.spec.sample_rate));
            for fx in &part.fx {
                let gain = match *fx {
                    Effect::Channels(route) => {
                        match route {
                            Channels::Swap => envelope.swap(0, 1),
                            Channels::Left => envelope[1] = envelope[0],
                            Channels::Right => envelope[0] = envelope[1],
                            Channels::Mono => envelope = [envelope[0].merge(envelope[1]); 2],
                            Channels::Stereo => {}
                        }
                        continue;
                    }
                    Effect::Gain(v) => crate::mix::gain(v),
                    Effect::Fade { start: origin, length, rising } => {
                        let offset = (part.offset + start - part.at) as i64 - origin;
                        let fraction = (offset as f32 / length.saturating_sub(1).max(1) as f32).clamp(0., 1.);
                        if rising { fraction } else { 1. - fraction }
                    }
                    _ => continue,
                };
                for p in &mut envelope {
                    p.low *= gain;
                    p.high *= gain;
                }
            }
            for c in 0..2 {
                peak[c] = peak[c].merge(envelope[c]);
            }
        }
        peak
    }
}

// Align a scrolled ruler to the project origin. At longer time scales
// prefer whole quarter minutes and whole minutes over a decimal step.
fn tick_interval(target: usize) -> usize {
    if (10_001..=3_600_000).contains(&target) {
        for seconds in [15, 30, 60, 120, 300, 600, 900, 1800, 3600] {
            if seconds * 1000 >= target {
                return seconds * 1000;
            }
        }
    }
    let mut step = 1;
    while step * 10 < target {
        step *= 10;
    }
    [step, step * 2, step * 5, step * 10].into_iter().find(|&n| n >= target).unwrap_or(1)
}
