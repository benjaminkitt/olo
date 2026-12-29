use std::sync::atomic::Ordering;

use olo_kit::{
    Bounds, CursorStyle, Cx, Element, FontWeight, InteractiveElement as _, KeyDownEvent, Menu, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, Painter, ParentElement as _, Pixels,
    Styled as _, View, WindowCx, agent, canvas, div, icons, metrics as m, palette, point, px, style, theme, tr, undo,
    widgets::{Button, StatusBar, StringView, turning_of},
};

use super::{Activity, Clip, Edit, Workspace, files::Operation};

fn clock(frames: usize, rate: u32) -> String {
    let t = (frames * 1000 + rate as usize / 2) / rate as usize;
    format!("{:02}:{:02}.{:03}", t / 60_000, t / 1000 % 60, t % 1000)
}

impl Workspace {
    pub fn menus(&self, _: &WindowCx) -> Vec<Menu> {
        let idle = self.idle();
        let doc = self.doc.as_ref().filter(|_| idle);
        let file = Menu::new("File")
            .app_items(None)
            .item("New Window", "new-window")
            .keyed_as("new")
            .key("n")
            .item("New Recording", "new-recording")
            .enabled(doc.is_some())
            .item("Open…", "open")
            .key("o")
            .enabled(idle)
            .item("Save As…", "save-as")
            .shift_key("s")
            .enabled(doc.is_some())
            .close_quit();
        let undo = doc.filter(|d| !d.undo.is_empty()).map(|_| "Trim");
        let redo = doc.filter(|d| !d.redo.is_empty()).map(|_| "Trim");
        let edit = undo::edit_items_named(Menu::new("Edit"), undo, redo)
            .separator()
            .item("Select All", "select-all")
            .key("a")
            .enabled(doc.is_some())
            .item("Trim to Selection", "trim")
            .enabled(doc.is_some_and(|d| d.edit.can_trim()));
        let sound = Menu::new("Sound").item("Play", "play").enabled(doc.is_some()).item("Stop", "stop").enabled(!matches!(self.activity, Activity::Idle | Activity::Dialog));
        vec![file, edit, sound]
    }

    fn buttons(&self, width: f32, cx: &Cx<Self>) -> Element {
        let editing = self.idle() && self.doc.is_some();
        let small = width < 520.;
        let gap = if small { m::TIGHT } else { m::SPACING };
        let action = |label, name: &'static str, enabled| {
            let b = Button::new(label).enabled(enabled).on_click(cx.listener(move |w, _, cx| {
                w.command(name, cx);
            }));
            if small { b.small() } else { b }
        };
        let mut row = div().flex().w_full().flex_shrink_0().items_center().gap(px(gap));
        let mut spare = width;
        let first = match &self.activity {
            Activity::File { stop, .. } => action("Cancel", "stop", !stop.load(Ordering::Acquire)),
            Activity::Recording { stop, .. } => action("Stop", "stop", !stop.requested()),
            Activity::Playing(_) => action("Stop", "stop", true),
            _ if self.dirty() => action("New…", "new-recording", editing).tip("New Recording"),
            _ => {
                let b = Button::new("Record").tip("Start recording from the default microphone").enabled(self.idle()).on_click(cx.listener(|w, _, cx| w.record(cx)));
                if small { b.small() } else { b }
            }
        };
        spare -= first.natural_width() + gap;
        row = row.child(first);
        if matches!(self.activity, Activity::File { .. } | Activity::Recording { .. } | Activity::Playing(_)) {
            return row;
        }

        let play = action("Play", "play", editing).tip("Play the selection or start at the cursor");
        let trim = action("Trim", "trim", editing && self.doc.as_ref().is_some_and(|d| d.edit.can_trim())).tip("Keep only the selected audio");
        let open = action("Open…", "open", self.idle());
        let save = action("Save As…", "save-as", editing);
        let save_width = save.natural_width();
        let open_width = open.natural_width();
        let show_open = !editing || spare >= play.natural_width() + trim.natural_width() + save_width + open_width + 4. * gap;
        spare -= if show_open { open_width + gap } else { 0. };
        let show_save = editing || spare >= play.natural_width() + trim.natural_width() + save_width + 3. * gap;
        spare -= if show_save { save_width + gap } else { 0. };
        for button in [play, trim] {
            if button.natural_width() <= spare {
                spare -= button.natural_width() + gap;
                row = row.child(button);
            }
        }
        row = row.child(div().flex_1().min_w_0());
        if show_open {
            row = row.child(open);
        }
        if show_save {
            row = row.child(save);
        }
        row
    }

    fn info(&self, width: f32) -> Element {
        let mut row = div().flex().items_center().w_full().flex_shrink_0().gap(px(m::TIGHT));
        let line = style::line_row(style::PLAIN_SIZE);
        let cell = |name: String| div().flex_1().min_w_0().child(StringView::new(name).bold(true).cut(true).height(line));
        let time = |text: String| StringView::new(text).mono(true).height(line);
        if let Activity::File { operation, progress, .. } = &self.activity {
            let label = match operation {
                Operation::Save => "Saving…",
                Operation::Open => "Opening…",
                Operation::Restore => "Restoring recording…",
            };
            if let Some(done) = progress {
                return row.child(StringView::new(label)).child(div().flex_1().min_w_0().child(StatusBar::new(*done).bar_height(10.))).child(StringView::new(format!("{:.0}%", 100. * done)));
            }
            return row.child(turning_of(m::LABEL_ROW)).child(StringView::new(label));
        }
        if let Activity::Recording { stop, live } = &self.activity {
            let light = canvas(|g, r| style::recording_light(g, r, &theme::palette(), false)).size(px(m::LABEL_ROW));
            let text = if stop.requested() {
                tr!("Stopping…")
            } else if live.is_some() {
                tr!("Recording")
            } else {
                tr!("Opening microphone…")
            };
            return row.child(light).child(cell(text.to_owned())).child(time(clock(live.as_ref().map_or(0, |clip| clip.waveform.frames), olo_system::recording::RATE)));
        }
        let Some(d) = &self.doc else { return row };
        let spec = d.clip.take.spec;
        let rate = spec.sample_rate;
        let name = if d.dirty() { tr!("{} · Unsaved", d.name()) } else { d.name() };
        row = row.child(cell(name));
        if width >= 540. {
            let channels = if spec.channels == 1 { tr!("Mono") } else { tr!("Stereo") };
            row = row.child(StringView::new(format!("{channels} · {} Hz", rate)).height(line).dim(true)).child(div().w(px(m::SPACING)));
        }
        let frames = &d.edit.frames;
        let status = match &self.activity {
            Activity::Playing(p) => format!("{} / {}", clock(p.head - frames.start, rate), clock(frames.len(), rate)),
            _ if !d.edit.selection().is_empty() => {
                let range = d.edit.selection();
                format!("{}  →  {}", clock(range.start - frames.start, rate), clock(range.end - frames.start, rate))
            }
            _ if d.edit.cursor != frames.start => format!("{} / {}", clock(d.edit.cursor - frames.start, rate), clock(frames.len(), rate)),
            _ => clock(frames.len(), rate),
        };
        row.child(time(status))
    }

    fn welcome(&self, height: f32) -> Element {
        let well = canvas(|g, b| {
            let p = theme::palette();
            style::fill_rect(g, b, style::c(p.document_background));
            style::sunken(g, b, &p, false);
        })
        .absolute()
        .size_full()
        .paint_key(0);
        let mut col = div().relative().flex().flex_col().items_center().justify_center().gap(px(m::TIGHT)).min_h_0().flex_1().w_full().overflow_hidden().child(well);
        if height >= 122. {
            // Center the visible group from the icon to the final line of capitals.
            let (row, size) = if self.idle() { (m::LABEL_ROW, style::SMALL_SIZE) } else { (m::CONTROL_HEIGHT, style::PLAIN_SIZE) };
            col = col.pt(px((row - size * style::CAP_HEIGHT) / 2.));
            col = col.child(
                canvas(|g, b| {
                    icons::paint(g, b, "microphone");
                })
                .size(px(48.))
                .mb(px(m::TIGHT))
                .paint_key(1),
            );
        }
        let p = theme::palette();
        let title = match self.activity {
            Activity::Recording { .. } => "Waiting for audio…",
            Activity::File { .. } => "Reading audio…",
            _ => "Ready to record",
        };
        col = col.child(StringView::new(title).bold(true).centred(true).height(m::CONTROL_HEIGHT).color(style::c(p.document_text)));
        if height >= 62. && self.idle() {
            col = col.child(
                StringView::new("Use the default microphone or open a WAV file.").small(true).height(m::LABEL_ROW).centred(true).cut_words(true).color(style::secondary_on(&p, p.document_background)),
            );
        }
        col
    }

    pub(super) fn controls(&self, cx: &Cx<Self>) -> Element {
        let width = f32::from(self.room.width);
        let height = f32::from(self.room.height);
        let gap = if height < 180. { m::TIGHT } else { m::SPACING };
        let mut col = div().size_full().min_w_0().min_h_0().flex().flex_col().overflow_hidden().gap(px(gap)).on_bounds_changed(cx.listener(|w, b: &Bounds<Pixels>, cx| {
            if w.room != b.size {
                w.room = b.size;
                cx.invalidate();
            }
        }));
        let mut room = height - m::CONTROL_HEIGHT - gap;
        if let Some(why) = &self.error {
            let line = style::line_row(style::PLAIN_SIZE);
            col = col.child(olo_kit::tip::on(div().w_full().child(StringView::new(why.clone()).height(line).color(style::c(theme::palette().failure)).cut(true)), "recorder-error", why.clone()));
            room -= line + gap;
        }
        if room > 58. && (self.doc.is_some() || !self.idle()) {
            col = col.child(self.info(width));
            room -= m::CONTROL_HEIGHT + gap;
        }
        let focused = self.focus.is_focused(cx) && cx.is_window_active();
        let mut well = div()
            .id("waveform")
            .w_full()
            .min_h_0()
            .flex()
            .flex_col()
            .flex_1()
            .overflow_hidden()
            .track_focus(&self.focus)
            .tab_stop()
            .on_focus_changed(|_, cx| cx.invalidate_owner())
            .on_key_down(cx.listener(|w, e: &KeyDownEvent, cx| w.key(e, cx)));
        if self.shown().is_none() {
            well = well.child(self.welcome(room));
        } else if self.shown().is_some_and(|(clip, _)| !clip.waveform.ready()) {
            well = well.items_center().justify_center().child(Button::new("Show Waveform").enabled(self.idle()).on_click(cx.listener(|w, _, cx| w.resume_waveform(cx))));
        } else {
            well = well
                .child(cx.canvas(move |w, g, b| w.paint(g, b, focused)).size_full())
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|w, e: &MouseDownEvent, cx| {
                        if !w.idle() {
                            return;
                        }
                        w.focus.focus(cx);
                        if e.click_count >= 2 {
                            w.command("select-all", cx);
                        } else {
                            w.dragging = true;
                            w.move_tip(e.position.x, !e.modifiers.shift, cx);
                        }
                        cx.stop_propagation();
                    }),
                )
                .on_window_mouse_move(cx.listener(|w, e: &MouseMoveEvent, cx| {
                    if w.dragging && e.pressed_button == Some(MouseButton::Left) {
                        w.move_tip(e.position.x, false, cx);
                    }
                }))
                .on_window_mouse_up(cx.listener(|w, e: &MouseUpEvent, cx| {
                    if w.dragging && e.button == MouseButton::Left {
                        w.move_tip(e.position.x, false, cx);
                        w.dragging = false;
                    }
                }));
        }
        col = col.child(well);
        if room > 146.
            && self.idle()
            && let Some(d) = &self.doc
            && d.clip.waveform.ready()
        {
            let text = if d.edit.can_trim() {
                tr!("{} selected. Trim keeps the selection.", clock(d.edit.selection().len(), d.clip.take.spec.sample_rate))
            } else {
                tr!("Drag to select audio. Shift and the arrow keys adjust the selection.").to_owned()
            };
            col = col.child(StringView::new(text).dim(true).small(true).height(m::LABEL_ROW).cut_words(true));
        }
        col.child(self.buttons(width, cx))
    }

    fn move_tip(&mut self, x: Pixels, anchor: bool, cx: &mut Cx<Self>) {
        let Some(d) = &mut self.doc else { return };
        let b = cx.listener_bounds();
        let rim = px(style::line_pixels(cx.scale_factor()) * 2. / cx.scale_factor());
        let fraction = f32::from(x - b.left() - rim) / f32::from(b.size.width - rim * 2.).max(1.);
        let at = d.edit.frames.start + (d.edit.frames.len() as f64 * fraction.clamp(0., 1.) as f64).round() as usize;
        if anchor || d.edit.cursor != at {
            if anchor {
                d.edit.anchor = at;
            }
            d.edit.cursor = at;
            cx.invalidate();
        }
    }

    fn key(&mut self, e: &KeyDownEvent, cx: &mut Cx<Self>) {
        let key = &e.keystroke;
        let mods = key.modifiers;
        if mods.control || mods.platform || mods.function || mods.alt {
            return;
        }
        match key.key.as_str() {
            "escape" if !self.idle() => self.stop(cx),
            "space" if !e.is_held => {
                if self.idle() {
                    self.play(cx);
                } else if matches!(self.activity, Activity::Recording { .. } | Activity::Playing(_)) {
                    self.stop(cx);
                }
            }
            _ if self.idle() => {
                let Some(doc) = &mut self.doc else { return };
                let edit = &mut doc.edit;
                let step = (doc.clip.take.spec.sample_rate as usize / 100).max(1);
                edit.cursor = match key.key.as_str() {
                    "left" => edit.cursor.saturating_sub(step).max(edit.frames.start),
                    "right" => (edit.cursor + step).min(edit.frames.end),
                    "home" | "escape" => edit.frames.start,
                    "end" => edit.frames.end,
                    _ => return,
                };
                if !mods.shift {
                    edit.anchor = edit.cursor;
                }
                cx.invalidate();
            }
            _ => return,
        }
        cx.stop_propagation();
    }

    fn shown(&self) -> Option<(&Clip, Edit)> {
        if let Activity::Recording { live, .. } = &self.activity {
            return live.as_ref().map(|clip| (clip, Edit::new(0..clip.waveform.frames)));
        }
        self.doc.as_ref().map(|d| (&d.clip, d.edit.clone()))
    }

    fn paint(&self, g: &mut Painter, b: Bounds<Pixels>, focused: bool) {
        let Some((clip, edit)) = self.shown() else { return };
        let p = theme::palette();
        let bg = p.document_background;
        style::fill_rect(g, b, style::c(bg));
        style::sunken(g, b, &p, focused);
        let plot = style::inset(g, b, 2.);
        if plot.is_empty() {
            return;
        }
        let rate = clip.take.spec.sample_rate;
        let frames = &edit.frames;
        let selected = edit.selection();
        let x = |frame| plot.left() + plot.size.width * ((frame - frames.start) as f64 / frames.len() as f64) as f32;
        let width = f32::from(plot.size.width);
        let ruler = plot.size.height >= px(86.);
        let base = if ruler { plot.bottom() - px(m::CONTROL_HEIGHT) } else { plot.bottom() };
        let top = plot.top();
        let grid = style::c(palette::mix(bg, p.document_text, 0.17));
        let accent = palette::readable(p.keyboard_navigation, bg, 3.5);
        let fill = palette::mix(bg, accent, 0.21);
        let wave = style::c(accent);
        if !selected.is_empty() {
            style::fill_rect(g, Bounds::from_corners(point(x(selected.start), top), point(x(selected.end), base)), style::c(fill));
        }
        if ruler {
            let milliseconds = frames.len() * 1000 / rate as usize;
            let count = ((width / 102.).floor() as usize).min(milliseconds).min(frames.len()).max(1);
            style::hline(g, plot.left(), plot.right(), base, grid);
            for i in 0..count {
                let offset = frames.len() * i / count;
                let at = x(frames.start + offset);
                if i > 0 {
                    style::vline(g, at, top, base, grid);
                }
                if width >= 105. {
                    style::label(
                        g,
                        at + px(m::TIGHT),
                        base + px(m::CONTROL_HEIGHT * 0.5),
                        style::Align::Left,
                        clock(offset, rate),
                        style::DETAIL_SIZE,
                        style::mono_font(FontWeight::NORMAL),
                        style::secondary_on(&p, bg),
                    );
                }
            }
        }
        let centre = (top + base) / 2.;
        let radius = (base - top) * 0.46;
        let gain = if self.scale == "auto" {
            let peak = clip.waveform.peak(frames.clone());
            peak.high.max(-peak.low).max(f32::EPSILON).recip()
        } else {
            1.
        };
        let y = |sample: f32| {
            let value = (sample * gain).clamp(-1., 1.);
            let level = if self.scale == "quiet" { value.abs().sqrt().copysign(value) } else { value };
            centre - radius * level
        };
        style::hline(g, plot.left(), plot.right(), centre, grid);
        let scale = g.scale_factor();
        let cols = (width * scale).round().max(1.) as usize;
        let pixel = px(1. / scale);
        let head = match &self.activity {
            Activity::Playing(playing) => Some(playing.head),
            Activity::Recording { .. } => None,
            _ if selected.is_empty() => Some(edit.cursor),
            _ => None,
        };
        // Samples and moving marks can touch a grid line. The review
        // still sees the well, its ruler, the time labels and controls.
        olo_kit::review::unrecorded(g, |g| {
            for i in 0..cols {
                let start = frames.start + frames.len() * i / cols;
                let end = frames.start + frames.len() * (i + 1) / cols;
                let peak = clip.waveform.peak(start..end.max(start + 1));
                let left = plot.left() + px(i as f32 / scale);
                let bounds = Bounds::from_corners(point(left, y(peak.high)), point(left + pixel, (y(peak.low) + pixel).min(base)));
                style::fill_rect(g, bounds, wave);
            }
            let last = plot.right() - style::hairline(g);
            if !selected.is_empty() {
                for frame in [selected.start, selected.end] {
                    style::vline(g, x(frame).min(last), top, base, style::c(p.document_text));
                }
            }
            if let Some(frame) = head {
                style::vline(g, x(frame).min(last), top, base, style::c(p.document_text));
            }
        });
        if self.idle() {
            g.set_cursor_style(CursorStyle::IBeam, plot);
        }
        let value = format!("{} Hz, {} frames, {}..{}", rate, frames.len(), selected.start - frames.start, selected.end - frames.start);
        agent::record(
            g,
            agent::Node { role: "Image", name: Some(tr!("Waveform").into()), value: Some(value.into()), bounds: plot, clickable: true, enabled: self.idle(), focused, ..Default::default() },
        );
    }
}
