use super::{Activity, Workspace, capture};
use olo_kit::{
    Bounds, Element, Menu, ParentElement as _, Styled as _, WindowCx, canvas, div, icons, metrics as m, palette, point, px, style, theme, tr, undo,
    widgets::{StatusBar, StringView, turning_of},
};

const PROFILE: &str = "olo.sound-recorder";
const HOUR_MS: usize = 3_600_000;

fn milliseconds(frames: usize, rate: u32) -> usize {
    (frames * 1000 + rate as usize / 2) / rate as usize
}

fn timecode(t: usize, hours: bool) -> String {
    if hours { format!("{}:{:02}:{:02}.{:03}", t / HOUR_MS, t / 60_000 % 60, t / 1000 % 60, t % 1000) } else { format!("{:02}:{:02}.{:03}", t / 60_000, t / 1000 % 60, t % 1000) }
}

pub(super) fn clock(frames: usize, rate: u32) -> String {
    let t = milliseconds(frames, rate);
    timecode(t, t >= HOUR_MS)
}

impl Workspace {
    pub fn edit_menu(&self, cx: &WindowCx) -> Menu {
        let mut edit = Menu::new("Edit");
        edit.set_command_profile(PROFILE);
        if self.inspector.caption.is_focused(cx) {
            let caption = self.inspector.caption.read(cx);
            return edit.item("Copy", "copy").key("c").enabled(!caption.selected_text().is_empty()).item("Select All", "select-all").key("a").enabled(!caption.text().is_empty());
        }
        if let Some(field) = self.inspector.focused(cx) {
            let field = field.read(cx);
            let copy = !field.is_composing() && !field.selection().is_empty();
            return undo::edit_items_named(edit, field.can_undo().then_some(""), field.can_redo().then_some(""))
                .separator()
                .item("Cut", "cut")
                .key("x")
                .enabled(copy)
                .item("Copy", "copy")
                .key("c")
                .enabled(copy)
                .item("Paste", "paste")
                .key("v")
                .enabled(!field.is_composing())
                .item("Select All", "select-all")
                .key("a")
                .enabled(!field.text().is_empty());
        }
        let doc = self.doc.as_ref().filter(|_| self.idle());
        let selection = doc.is_some_and(|d| !d.edit.selection().is_empty());
        let undo = doc.and_then(|d| d.undo.last()).map(|s| s.action.as_str());
        let redo = doc.and_then(|d| d.redo.last()).map(|s| s.action.as_str());
        undo::edit_items_named(edit, undo, redo)
            .separator()
            .item("Cut", "cut")
            .key("x")
            .enabled(selection)
            .item("Copy", "copy")
            .key("c")
            .enabled(selection)
            .item("Paste", "paste")
            .key("v")
            .enabled(self.idle())
            .item("Delete", "delete")
            .keys("Del")
            .enabled(selection)
            .item("Select All", "select-all")
            .key("a")
            .enabled(doc.is_some())
            .separator()
            .item("Trim to Selection", "trim")
            .keys("T")
            .enabled(doc.is_some_and(|d| d.edit.can_trim()))
            .item("Split", "split")
            .keys("S")
            .enabled(doc.is_some())
            .item("Join Clips", "join")
            .keys("J")
            .enabled(doc.is_some_and(|d| !d.target().is_empty()))
            .item("Add Marker", "marker")
            .keys("M")
            .enabled(doc.is_some())
            .separator()
            .item("Fade In", "fade-in")
            .enabled(doc.is_some())
            .item("Fade Out", "fade-out")
            .enabled(doc.is_some())
            .item("Normalize", "normalize")
            .enabled(doc.is_some())
            .item("Remove Effects", "reset-fx")
            .enabled(doc.is_some())
    }

    pub(super) fn zoom_menu(&self, title: &'static str) -> Menu {
        let doc = self.doc.as_ref().filter(|d| self.idle() && d.scene.end() > 0);
        let mut zoom = Menu::new(title);
        zoom.set_command_profile(PROFILE);
        zoom.item("Zoom In", "zoom-in")
            .keys("+")
            .enabled(doc.is_some_and(|d| d.view.len() > 1))
            .item("Zoom Out", "zoom-out")
            .keys("−")
            .enabled(doc.is_some_and(|d| d.view != d.edit.frames))
            .item("Zoom to Selection", "zoom-selection")
            .keys("Z")
            .enabled(doc.is_some_and(|d| !d.edit.selection().is_empty()))
            .item("Fit Project", "zoom-fit")
            .keys("0")
            .enabled(doc.is_some())
            .checked(doc.is_some_and(|d| d.view == d.edit.frames))
    }

    pub fn menus(&self, cx: &WindowCx) -> Vec<Menu> {
        let idle = self.idle();
        let doc = self.doc.as_ref().filter(|_| idle);
        let sound = doc.is_some_and(|d| d.scene.end() > 0);
        let mix = self.doc.as_ref().filter(|_| idle || matches!(self.activity, Activity::Playing(_)));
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
            .item("Add Audio Track…", "import")
            .enabled(idle)
            .separator()
            .item("Save", "save")
            .key("s")
            .enabled(doc.is_some())
            .item("Save As…", "save-as")
            .shift_key("s")
            .enabled(doc.is_some())
            .item("Export Audio…", "export")
            .enabled(sound)
            .close_quit();
        let pause = if matches!(&self.activity,Activity::Recording{stop,..} if stop.levels().paused) { "Resume Recording" } else { "Pause Recording" };
        let mut rates = Menu::new("Playback Speed");
        for value in 1..=8 {
            let rate = value as f64 / 4.;
            let label = if value == 4 { format!("1× ({})", tr!("Normal")) } else { format!("{rate}×") };
            rates = rates.item(label, format!("speed-{rate}")).checked((self.speed - rate).abs() < 0.0001);
        }
        let transport = Menu::new("Sound")
            .item("Play", "play")
            .keys("Space")
            .enabled(sound)
            .item("Stop", "stop")
            .keys("Esc")
            .enabled(!matches!(self.activity, Activity::Idle | Activity::Dialog))
            .item(pause, "pause")
            .keys("P")
            .enabled(matches!(self.activity, Activity::Recording { .. }))
            .item("Loop", "loop")
            .keys("L")
            .checked(self.repeat)
            .enabled(self.doc.is_some())
            .submenu(rates)
            .enabled(mix.is_some())
            .separator()
            .item("Previous Marker", "previous-marker")
            .keys("[")
            .enabled(sound)
            .item("Next Marker", "next-marker")
            .keys("]")
            .enabled(sound)
            .separator()
            .item("Add Track", "new-track")
            .enabled(doc.is_some())
            .item("Remove Track", "remove-track")
            .enabled(doc.is_some_and(|d| d.scene.tracks.len() > 1))
            .item("Mute", "mute")
            .checked(mix.is_some_and(|d| d.selected().mute))
            .enabled(mix.is_some())
            .item("Solo", "solo")
            .checked(mix.is_some_and(|d| d.selected().solo))
            .enabled(mix.is_some())
            .separator()
            .item("Transcribe…", "transcribe")
            .enabled(sound);
        let mut view = self.zoom_menu("View");
        if self.supports_inspector() {
            view = view.separator();
            for (key, name) in super::inspector::PANELS.into_iter().zip(["Tracks", "Input", "Mixer", "Effects", "Markers", "Transcript", "Library", "History"]) {
                view = view.item(name, format!("show-{key}")).checked(key == self.panel);
            }
        }
        olo_kit::menu::with_command_profile(vec![file, self.edit_menu(cx), transport, view], PROFILE)
    }

    pub(super) fn zoom_picker(&self) -> (String, f32) {
        let zoom_text = self
            .doc
            .as_ref()
            .filter(|d| d.view != d.edit.frames && !d.view.is_empty())
            .map(|d| format!("{:.0}%", 100. * d.edit.frames.len() as f64 / d.view.len() as f64))
            .unwrap_or_else(|| tr!("Fit Project").to_owned());
        let zoom_width = olo_kit::widgets::MenuField::new("recorder-zoom", vec![tr!("Fit Project").into(), zoom_text.clone().into()], 0).natural_width().max(108.);
        (zoom_text, zoom_width)
    }

    pub(super) fn meter(&self, levels: capture::Levels) -> Element {
        let channels = if self.setup.stereo { 2 } else { 1 };
        let clip = levels.clipped.iter().any(|b| *b);
        let bars = canvas(move |g, b| {
            let p = theme::palette();
            style::fill_rect(g, b, style::c(p.document_background));
            style::sunken(g, b, &p, false);
            let plot = style::inset(g, b, 2.);
            let step = plot.size.height / channels as f32;
            for i in 0..channels {
                let level = ((levels.peak[i].max(0.001).log10() * 20. + 60.) / 60.).clamp(0., 1.);
                let top = plot.top() + step * i as f32;
                let color = if levels.clipped[i] { p.failure } else { palette::mix(p.document_background, p.document_text, 0.65) };
                let bottom = top + step - style::hairline(g);
                style::fill_rect(g, Bounds::from_corners(point(plot.left(), top), point(plot.left() + plot.size.width * level, bottom)), style::c(color));
            }
        })
        .h(px(m::LABEL_ROW))
        .w_full();
        let max = levels.peak.iter().copied().fold(0f32, f32::max);
        let text = if clip {
            tr!("Clip").to_owned()
        } else if max < 0.001 {
            "−∞ dB".into()
        } else {
            format!("{:.0} dB", max.log10() * 20.)
        };
        div().flex().items_center().gap(px(m::TIGHT)).min_w_0().flex_1().child(div().flex_1().min_w_0().child(bars)).child(StringView::new(text).mono(true).small(true).height(m::LABEL_ROW))
    }

    pub(super) fn info(&self, width: f32) -> Element {
        let mut row = div().flex().items_center().w_full().flex_shrink_0().gap(px(m::TIGHT));
        let line = style::line_row(style::PLAIN_SIZE);
        let cell = |name: String| div().flex_1().min_w_0().child(StringView::new(name).bold(true).cut(true).height(line));
        let time = |text: String| StringView::new(text).mono(true).height(line);
        match &self.activity {
            Activity::File { operation, progress, .. } => {
                if let Some(done) = progress {
                    return row
                        .child(cell(olo_kit::words::tr(operation.title()).to_string()))
                        .child(div().flex_1().min_w_0().child(StatusBar::new(*done).bar_height(10.)))
                        .child(StringView::new(format!("{:.0}%", 100. * done)).height(line));
                }
                return row.child(turning_of(m::LABEL_ROW)).child(cell(olo_kit::words::tr(operation.title()).to_string()));
            }
            Activity::Recording { stop, live } => {
                let paused = stop.levels().paused;
                let text = if stop.requested() {
                    tr!("Stopping…")
                } else if paused {
                    tr!("Paused")
                } else if live.is_some() {
                    tr!("Recording")
                } else {
                    tr!("Opening input…")
                };
                if !paused {
                    row = row.child(canvas(|g, r| style::recording_light(g, r, &theme::palette(), false)).size(px(m::LABEL_ROW)));
                }
                return row.child(cell(text.to_owned())).child(time(clock(live.as_ref().map_or(0, |c| c.waveform.frames), olo_system::recording::RATE)));
            }
            _ => {}
        }
        let Some(d) = &self.doc else { return row };
        let rate = d.scene.rate;
        let name = if d.dirty() { tr!("{} · Unsaved", d.name()) } else { d.name() };
        row = row.child(cell(name));
        if width >= 560. {
            let n = d.scene.tracks.len();
            let channels = if n == 1 && d.assets.len() == 1 && d.assets[0].take.spec.channels == 1 {
                tr!("Mono").to_owned()
            } else if n == 1 {
                tr!("Stereo").to_owned()
            } else {
                tr!("{} tracks", n)
            };
            row = row.child(StringView::new(format!("{channels} · {rate} Hz")).height(line).dim(true)).child(div().w(px(m::SPACING)));
        }
        let range = d.edit.selection();
        // A one-sample selection can have two identical millisecond
        // labels. Use the ruler's frame numbers for that level of detail.
        let by_frame = d.view.len() * 1000 < 10 * rate as usize || !range.is_empty() && range.len() * 1000 < rate as usize;
        // Match the two clocks when a selection crosses the hour.
        let end = if !range.is_empty() && !matches!(self.activity, Activity::Playing(_)) { range.end } else { d.scene.end() };
        let hours = milliseconds(end, rate) >= HOUR_MS;
        let position = |at| if by_frame { format!("#{at}") } else { timecode(milliseconds(at, rate), hours) };
        let status = match &self.activity {
            Activity::Playing(p) => format!("{} / {}", position(p.head), position(end)),
            _ if !range.is_empty() => format!("{} → {}", position(range.start), position(end)),
            _ if d.edit.cursor != 0 => format!("{} / {}", position(d.edit.cursor), position(end)),
            _ => position(end),
        };
        row.child(time(status))
    }

    pub fn welcome(&self, height: f32) -> Element {
        let well = canvas(|g, b| {
            let p = theme::palette();
            style::fill_rect(g, b, style::c(p.document_background));
            style::sunken(g, b, &p, false);
        })
        .absolute()
        .size_full()
        .paint_key(0);
        let mut col = div().relative().flex().flex_col().items_center().justify_center().gap(px(m::TIGHT)).min_h_0().flex_1().w_full().overflow_hidden().child(well);
        if height >= 128. {
            // Balance the space below the final line's capitals above
            // the icon, so the visible group is centred in the well.
            let (row, size) = if self.idle() { (m::LABEL_ROW, style::SMALL_SIZE) } else { (m::CONTROL_HEIGHT, style::PLAIN_SIZE) };
            let inset = (row - size * style::CAP_HEIGHT) / 2.;
            col = col.child(
                canvas(|g, b| {
                    icons::paint(g, b, "microphone");
                })
                .size(px(48.))
                .mt(px(inset))
                .mb(px(m::TIGHT))
                .paint_key(1),
            );
        }
        let p = theme::palette();
        let title = match self.activity {
            Activity::Recording { .. } => "Waiting for audio…",
            Activity::File { operation, .. } => operation.title(),
            _ => "Ready to record",
        };
        col = col.child(StringView::new(title).bold(true).centred(true).height(m::CONTROL_HEIGHT).color(style::c(p.document_text)));
        if height >= 62. && self.idle() {
            let source = self.devices.label(&self.setup.source);
            let channels = if self.setup.stereo { tr!("Stereo") } else { tr!("Mono") };
            col = col.child(StringView::new(format!("{source} · {channels} · 48 kHz")).small(true).height(m::LABEL_ROW).centred(true).cut(true).color(style::secondary_on(&p, p.document_background)));
        }
        col
    }
}
