//! The OTalk toolbar selects a panel. In a narrow tile the panel and
//! waveform take turns. The transport stays available for either one.

use crate::{
    Activity, Workspace, capture,
    controls::clock,
    files::{After, Recording},
    timeline::{Channels, Document, Effect, Scene},
};
use olo_kit::{
    Child, Cx, Element, IntoElement as _, ParentElement as _, ScrollHandle, SharedString, Styled as _, View, WindowCx, div, metrics as m,
    parts::Part,
    px, tr,
    widgets::{
        Button, CheckBox, Column, ColumnListView, ListModel, MenuField, ScrollView, SidePane, Slider, StringView, TextControl, TextField, TextFieldEvent, TextView, heading, text_field, text_view,
    },
};
use std::{
    ops::RangeInclusive,
    path::PathBuf,
    time::{Duration, Instant},
};

pub const PANELS: [&str; 8] = ["tracks", "input", "mixer", "effects", "markers", "transcript", "library", "history"];
const FIELDS: [(&str, &str, usize); 6] =
    [("title", "Title", 200), ("notes", "Notes", 1024), ("name", "Track name", 200), ("cue", "Marker name", 128), ("frame", "Go to frame", 12), ("search", "Find recordings", 128)];

pub struct Inspector {
    pub side: SidePane,
    pub folder: Option<PathBuf>,
    pub library: Vec<Recording>,
    pub list: ListModel,
    pub words: ListModel,
    markers: ListModel,
    history: ListModel,
    preset: [Option<i32>; 8],
    scroll: ScrollHandle,
    fields: Vec<Child<TextField>>,
    pub caption: Child<TextView>,
    details: bool,
    gain: i8,
    bands: [i8; 3],
    threshold: i8,
    ratio: u8,
    pub floor: i8,
    pub silence: usize,
    route: Channels,
}

impl Inspector {
    pub fn new(cx: &mut Cx<Workspace>) -> Self {
        let fields = FIELDS
            .into_iter()
            .map(|(key, name, n)| {
                let field = text_field(cx, |f| {
                    let field = f.name(name).hint(name).no_controls().keeps_enter().max_len(n);
                    if key == "frame" { field } else { field.may_shorten() }
                });
                cx.subscribe(&field, move |w, event: &TextFieldEvent, cx| match event {
                    TextFieldEvent::Entered if key == "frame" => {
                        w.command("go", cx);
                    }
                    TextFieldEvent::Entered if key == "cue" => {
                        w.command("marker", cx);
                    }
                    TextFieldEvent::Changed => w.field_changed(key, cx),
                    _ => {}
                });
                field
            })
            .collect();
        Self {
            side: SidePane::new(276., 230.).restored(None, true),
            folder: None,
            library: vec![],
            list: ListModel::new(false),
            words: ListModel::new(false),
            markers: ListModel::new(false),
            history: ListModel::new(false),
            preset: [None; 8],
            scroll: ScrollHandle::new(),
            fields,
            details: false,
            caption: text_view(cx, |view| view.wrap(true).auto_hide(true)),
            gain: 3,
            bands: [0, 0, 0],
            threshold: -18,
            ratio: 4,
            floor: -48,
            silence: 500,
            route: Channels::Stereo,
        }
    }

    fn reset_lists(&mut self) {
        self.list = ListModel::new(false);
        self.words = ListModel::new(false);
        self.markers = ListModel::new(false);
        self.history = ListModel::new(false);
    }

    fn cues(&self, transcript: bool) -> &ListModel {
        if transcript { &self.words } else { &self.markers }
    }

    fn matching_recordings(&self, cx: &WindowCx) -> Vec<usize> {
        let search = self.text(5, cx).to_lowercase();
        self.library.iter().enumerate().filter_map(|(i, r)| r.search.contains(&search).then_some(i)).collect()
    }

    pub fn selected_recording(&self, cx: &WindowCx) -> Option<usize> {
        let i = self.list.selected_row()?;
        self.matching_recordings(cx).get(i).copied()
    }

    /// A preset initializes the controls. Keep the user's adjustments when
    /// resizing the window or returning from another panel.
    pub fn presets(&mut self, tree: &Part) {
        fn read(tree: &Part, settings: &mut [Option<i32>; 8]) {
            if tree.flag("hidden") || tree.flag("away") {
                return;
            }
            let field = match tree.kind.as_str() {
                "SelectionGain" => Some((0, "db", -36, 24)),
                "EqualizerBand" => ["low", "middle", "high"].iter().position(|s| *s == tree.string("band")).map(|i| (i + 1, "db", -24, 24)),
                "CompressorThreshold" => Some((4, "db", -60, 0)),
                "CompressorRatio" => Some((5, "ratio", 1, 20)),
                "NoiseFloor" => Some((6, "db", -90, -12)),
                "SilenceDuration" => Some((7, "ms", 100, 3000)),
                _ => None,
            };
            if let Some((i, key, min, max)) = field
                && let Some(n) = tree.number(key)
            {
                settings[i] = Some((n.round() as i32).clamp(min, max));
            }
            for part in &tree.children {
                read(part, settings)
            }
        }
        let mut settings = [None; 8];
        read(tree, &mut settings);
        if settings == self.preset || settings == [None; 8] {
            return;
        }
        self.preset = settings;
        if let Some(n) = settings[0] {
            self.gain = n as i8
        }
        for i in 0..3 {
            if let Some(n) = settings[i + 1] {
                self.bands[i] = n as i8
            }
        }
        if let Some(n) = settings[4] {
            self.threshold = n as i8
        }
        if let Some(n) = settings[5] {
            self.ratio = n as u8
        }
        if let Some(n) = settings[6] {
            self.floor = n as i8
        }
        if let Some(n) = settings[7] {
            self.silence = n as usize
        }
    }

    pub fn switch(&mut self, show: bool) {
        self.reset_lists();
        self.scroll = ScrollHandle::new();
        self.details = false;
        if !show {
            self.side.set_collapsed(true);
            self.side.show_rest()
        } else {
            self.side.show_pane()
        }
    }

    fn set(&self, index: usize, value: &str, cx: &mut WindowCx) {
        let field = &self.fields[index];
        if field.read(cx).text() != value {
            field.update(cx, |f, cx| f.set_text(value, cx));
        }
    }

    pub fn clear(&mut self, cx: &mut WindowCx) {
        for i in 0..5 {
            self.set(i, "", cx)
        }
        self.caption.update(cx, |v, cx| v.set_text("", None, cx));
        self.reset_lists();
    }

    pub fn sync(&self, doc: &Document, cx: &mut WindowCx) {
        self.set(0, &doc.scene.title, cx);
        self.set(1, &doc.scene.notes, cx);
        self.set(2, &doc.selected().name, cx);
        self.set(3, doc.scene.markers.iter().find(|m| m.at == doc.edit.cursor).map_or("", |m| m.text.as_str()), cx);
        self.set(4, &doc.edit.cursor.to_string(), cx);
        let words = &doc.scene.words;
        let index = words.partition_point(|c| c.at <= doc.edit.cursor).saturating_sub(1);
        let caption = words.get(index).map_or("", |c| c.text.as_str());
        if self.caption.read(cx).text() != caption {
            self.caption.update(cx, |v, cx| v.set_text(caption.to_owned(), None, cx));
        }
    }

    pub fn focused(&self, cx: &WindowCx) -> Option<&Child<TextField>> {
        self.fields.iter().find(|f| f.is_focused(cx))
    }

    pub fn frame(&self, d: &Document, cx: &WindowCx) -> Option<usize> {
        self.fields[4].read(cx).text().trim().parse().ok().filter(|&at| at <= d.scene.end())
    }

    pub fn can_mark(&self, d: &Document, cx: &WindowCx) -> bool {
        let Some(marker) = d.scene.markers.iter().find(|m| m.at == d.edit.cursor) else { return true };
        let field = self.fields[3].read(cx);
        let name = field.text().trim();
        !name.is_empty() && marker.text != name
    }

    fn field(&self, i: usize, cx: &WindowCx) -> Element {
        let field = TextControl::new(cx, &self.fields[i]);
        let field = match i {
            0 | 1 => field.label(FIELDS[i].1).divider(olo_kit::widgets::divider_for(&["Title", "Notes"])),
            2 => field.label(FIELDS[i].1),
            _ => field,
        };
        div().flex_1().min_w_0().child(field)
    }

    fn text(&self, i: usize, cx: &WindowCx) -> String {
        self.fields[i].read(cx).text().to_owned()
    }
}

fn column() -> Element {
    div().flex().flex_col().w_full().gap(px(m::SPACING))
}

fn row() -> Element {
    div().flex().items_center().w_full().gap(px(m::TIGHT))
}

fn button(cx: &Cx<Workspace>, label: &'static str, command: &'static str, enabled: bool) -> Button {
    Button::new(label).small().enabled(enabled).on_click(cx.listener(move |w, _, cx| {
        w.command(command, cx);
    }))
}

fn routing(cx: &Cx<Workspace>, route: Channels, clip: bool, enabled: bool) -> MenuField {
    let selected = Channels::ALL.iter().position(|&c| c == route).unwrap_or(0);
    MenuField::new(if clip { "clip-routing" } else { "channel-routing" }, Channels::ALL.iter().map(|c| SharedString::from(c.name())).collect(), selected)
        .name("Channel routing")
        .enabled(enabled)
        .on_change(cx.listener(move |w, index: &usize, cx| {
            if let Some(&route) = Channels::ALL.get(*index) {
                if clip {
                    w.inspector.route = route;
                } else {
                    w.adjust("routing", "Channel routing", |s, t| s.tracks[t].channels = route);
                }
                cx.invalidate();
            }
        }))
}

impl Workspace {
    /// Keep a slider drag or a run of typing together in the history.
    fn adjust(&mut self, key: &'static str, label: &str, change: impl FnOnce(&mut Scene, usize)) {
        if !(self.idle() || matches!(self.activity, Activity::Playing(_)) && matches!(key, "volume" | "pan" | "master" | "routing")) {
            return;
        }
        let Some(doc) = &mut self.doc else { return };
        let previous = self.last_adjustment;
        let merge = previous.is_some_and(|(k, t, v, at)| k == key && t == doc.track && v == doc.version && !doc.undo.is_empty() && doc.dirty() && at.elapsed() < Duration::from_millis(650));
        if doc.change(label, change) {
            if merge && doc.undo.len() > 1 {
                doc.undo.pop();
            }
            if let Activity::Playing(p) = &self.activity {
                p.console.update(doc);
            }
            self.last_adjustment = Some((key, doc.track, doc.version, Instant::now()));
        }
    }

    fn field_changed(&mut self, key: &'static str, cx: &mut Cx<Self>) {
        let Some(i) = FIELDS.iter().position(|f| f.0 == key) else { return };
        let value = self.inspector.text(i, cx);
        match key {
            "title" => self.adjust(key, "Change title", move |s, _| s.title = value),
            "notes" => self.adjust(key, "Edit notes", move |s, _| s.notes = value),
            "name" => self.adjust(key, "Rename track", move |s, t| s.tracks[t].name = value),
            "search" => self.inspector.list = ListModel::new(false),
            _ => {}
        }
        cx.invalidate();
    }

    pub fn select_track(&mut self, i: usize, cx: &mut Cx<Self>) {
        if !(self.idle() || matches!(self.activity, Activity::Playing(_))) {
            return;
        }
        if let Some(d) = &mut self.doc
            && i < d.scene.tracks.len()
        {
            d.track = i;
            self.inspector.sync(d, cx);
            self.last_adjustment = None;
            cx.invalidate();
        }
    }

    pub fn apply_tool(&mut self, command: &str, cx: &mut Cx<Self>) -> bool {
        let Some(d) = &mut self.doc else { return false };
        let ui = &self.inspector;
        match command {
            "go" => {
                let Some(at) = ui.frame(d, cx) else { return false };
                d.seek(at, false);
                true
            }
            "marker" => {
                let text = ui.text(3, cx).trim().to_owned();
                d.mark((!text.is_empty()).then_some(text))
            }
            "gain" => d.effect(tr!("Apply gain"), Some(Effect::Gain(ui.gain as f32))),
            "tone" => d.effect(tr!("Equalizer"), Some(Effect::Tone { low: ui.bands[0], middle: ui.bands[1], high: ui.bands[2] })),
            "compress" => d.effect(tr!("Compress"), Some(Effect::Compressor { threshold: ui.threshold, ratio: ui.ratio })),
            "noise" => d.effect(tr!("Reduce noise"), Some(Effect::ReduceNoise { floor: ui.floor })),
            "route" => d.effect(tr!("Channel routing"), Some(Effect::Channels(ui.route))),
            _ => false,
        }
    }

    fn slider(&self, cx: &Cx<Self>, id: &'static str, label: &'static str, value: i32, range: RangeInclusive<i32>, unit: &'static str) -> Slider {
        let (step, display) = match id {
            "silence" => (50., format!("{value} ms")),
            "speed" => (5., format!("{:.2}×", value as f32 / 100.)),
            _ => (1., format!("{value}{unit}")),
        };
        let on =
            self.idle() || matches!(id, "speed" | "volume" | "pan" | "master") && matches!(self.activity, Activity::Playing(_)) || id == "input" && matches!(self.activity, Activity::Recording { .. });
        Slider::new(format!("recorder-{id}"), value as f32, *range.start() as f32..=*range.end() as f32).step(step).label(label).value_text(display).enabled(on).on_change(cx.listener(
            move |w, n: &f32, cx| {
                let v = n.round() as i32;
                match id {
                    "input" => {
                        w.setup.gain = v as i8;
                        if let Activity::Recording { stop, .. } = &w.activity {
                            stop.set_gain(w.setup.gain)
                        }
                    }
                    "speed" => w.set_speed(v as f64 / 100., cx),
                    "gain" => w.inspector.gain = v as i8,
                    "low" => w.inspector.bands[0] = v as i8,
                    "middle" => w.inspector.bands[1] = v as i8,
                    "high" => w.inspector.bands[2] = v as i8,
                    "floor" => w.inspector.floor = v as i8,
                    "silence" => w.inspector.silence = v as usize,
                    "threshold" => w.inspector.threshold = v as i8,
                    "ratio" => w.inspector.ratio = v as u8,
                    "volume" => w.adjust(id, "Track volume", |s, t| s.tracks[t].gain = v as i8),
                    "pan" => w.adjust(id, "Pan", |s, t| s.tracks[t].pan = v as i8),
                    "master" => w.adjust(id, "Master volume", |s, _| s.master = v as i8),
                    _ => {}
                }
                cx.invalidate();
            },
        ))
    }

    fn source(&self, cx: &Cx<Self>) -> Element {
        let idle = self.idle();
        let mut inputs: Vec<SharedString> = self.devices.inputs.iter().map(|(name, _)| name.clone().into()).collect();
        if inputs.is_empty() {
            inputs.push(tr!("Default microphone").into());
        }
        let selected = self.devices.index(&self.setup.source).unwrap_or_else(|| {
            if self.setup.source == capture::Source::Default {
                0
            } else {
                inputs.push(tr!("Input unavailable").into());
                inputs.len() - 1
            }
        });
        let source = MenuField::new("recorder-source", inputs, selected)
            .name("Recording source")
            .enabled(idle && (self.devices.inputs.len() > 1 || !self.devices.available(&self.setup.source)))
            .on_change(cx.listener(|w, i: &usize, cx| {
                if let Some((_, source)) = w.devices.inputs.get(*i) {
                    w.setup.source = source.clone();
                    w.setup.stereo = !source.mic();
                    w.setup.headphones = None;
                    cx.invalidate();
                }
            }));
        column().child(heading("Recording source")).child(source)
    }

    fn headphones(&self, cx: &Cx<Self>) -> Element {
        let idle = self.idle();
        let mut outputs: Vec<SharedString> = vec![tr!("Off").into()];
        outputs.extend(self.devices.outputs.iter().map(|(name, _)| SharedString::from(name.clone())));
        let selected = self.devices.outputs.iter().position(|(_, s)| Some(s) == self.setup.headphones.as_ref()).map_or(0, |i| i + 1);
        let monitor = MenuField::new("recorder-monitor", outputs, selected).name("Headphone monitoring").enabled(idle && self.setup.source.mic() && !self.devices.outputs.is_empty()).on_change(
            cx.listener(|w, i: &usize, cx| {
                w.setup.headphones = i.checked_sub(1).and_then(|i| w.devices.outputs.get(i)).map(|(_, id)| id.clone());
                cx.invalidate();
            }),
        );
        column().child(heading("Headphone monitoring")).child(monitor)
    }

    fn cue_list(&self, d: &Document, transcript: bool, width: f32, cx: &Cx<Self>) -> Element {
        let points = if transcript { d.scene.words.as_slice() } else { &d.scene.markers };
        let key = if transcript { "recorder-words" } else { "recorder-cues" };
        let list =
            ColumnListView::new(cx, key, self.inspector.cues(transcript), vec![Column::new(if transcript { "Transcript" } else { "Markers" }, width).no_sort()], points.len(), move |w, c, g| {
                if let Some(d) = &w.doc {
                    let points = if transcript { d.scene.words.as_slice() } else { &d.scene.markers };
                    if let Some(p) = points.get(c.row) {
                        c.text(g, format!("{}   {}", clock(p.at, d.scene.rate), p.text));
                    }
                }
            })
            .no_header()
            .empty_text(if transcript { "No transcript" } else { "No markers" })
            .on_select(cx.listener(move |w, _, cx| {
                if !(w.idle() || matches!(w.activity, Activity::Playing(_))) {
                    return;
                }
                if let Some(i) = w.inspector.cues(transcript).selected_row()
                    && let Some(d) = &w.doc
                {
                    let point = if transcript { d.scene.words.get(i) } else { d.scene.markers.get(i) };
                    let Some(at) = point.map(|p| p.at) else { return };
                    let playing = matches!(w.activity, Activity::Playing(_));
                    if playing {
                        w.stop(cx)
                    }
                    if let Some(doc) = &mut w.doc {
                        doc.seek(at, false);
                        w.inspector.sync(doc, cx);
                    }
                    if playing {
                        w.play(cx)
                    }
                    cx.invalidate();
                }
            }));
        div().flex_1().min_h_0().w_full().child(list)
    }

    fn recording_list(&self, width: f32, cx: &Cx<Self>) -> Element {
        let ui = &self.inspector;
        let indices = ui.matching_recordings(cx);
        let where_to = indices.clone();
        let list = ColumnListView::new(cx, "recording-library", &ui.list, vec![Column::new("Recordings", width).no_sort()], indices.len(), move |w, c, g| {
            if let Some(i) = indices.get(c.row)
                && let Some(item) = w.inspector.library.get(*i)
            {
                c.text(g, format!("{} · {}", item.name, item.detail));
            }
        })
        .no_header()
        .empty_text(if ui.folder.is_some() { "No matching recordings" } else { "Choose a recordings folder" })
        .on_select(cx.listener(|_, _, cx| cx.invalidate()))
        .on_open(cx.listener(move |w, row: &usize, cx| {
            if !olo_kit::agent::invoking()
                && w.idle()
                && let Some(i) = where_to.get(*row)
            {
                w.leave(After::Library(*i), cx)
            }
        }));
        div().flex_1().min_h_0().w_full().child(list)
    }

    fn history(&self, d: &Document, width: f32, cx: &Cx<Self>) -> Element {
        let mut labels = vec![tr!("Start").to_owned()];
        labels.extend(d.undo.iter().chain(d.redo.iter().rev()).map(|s| s.action.clone()));
        self.inspector.history.select_row(d.undo.len());
        let list = ColumnListView::new(cx, "recorder-history", &self.inspector.history, vec![Column::new("History", width).no_sort()], labels.len(), move |_, c, g| {
            if let Some(label) = labels.get(c.row) {
                c.text(g, label.clone());
            }
        })
        .no_header()
        .on_select(cx.listener(|w, _, cx| {
            if !w.idle() {
                return;
            }
            if let Some(i) = w.inspector.history.selected_row()
                && let Some(d) = &mut w.doc
            {
                while d.undo.len() != i && d.restore_step(i > d.undo.len()) {}
                w.inspector.sync(d, cx);
                cx.invalidate();
            }
        }));
        div().flex_1().min_h_0().w_full().child(list)
    }

    pub fn playback_speed(&self, cx: &Cx<Self>) -> Slider {
        self.slider(cx, "speed", "Speed", (self.speed * 100.).round() as i32, 25..=200, "")
    }
}

impl Workspace {
    fn input_controls(&self, kind: &str, cx: &Cx<Self>) -> Option<Element> {
        Some(match kind {
            "RecordingSource" => self.source(cx),
            "StereoInput" => CheckBox::new("Stereo", self.setup.stereo)
                .height(m::SMALL_BUTTON_HEIGHT)
                .enabled(self.idle())
                .on_toggle(cx.listener(|w, b: &bool, cx| {
                    if w.idle() {
                        w.setup.stereo = *b;
                        cx.invalidate();
                    }
                }))
                .into_element(),
            "InputGain" => self.slider(cx, "input", "Input gain", self.setup.gain as i32, -36..=24, " dB").into_element(),
            "HeadphoneMonitor" if self.setup.source.mic() => self.headphones(cx),
            _ => return None,
        })
    }

    fn track_controls(&self, d: &Document, kind: &str, cx: &Cx<Self>) -> Option<Element> {
        let track = d.selected();
        let enabled = self.idle() || matches!(self.activity, Activity::Playing(_));
        let knob = |label: &'static str, id: &'static str, checked: bool| {
            CheckBox::new(label, checked)
                .enabled(enabled)
                .on_toggle(cx.listener(move |w, _, cx| {
                    w.command(id, cx);
                }))
                .into_element()
        };
        Some(match kind {
            "TrackSelector" => {
                let tracks = d.scene.tracks.iter().enumerate().map(|(i, t)| format!("{} · {}", i + 1, t.name).into()).collect();
                MenuField::new("recorder-track", tracks, d.track).name("Track").enabled(enabled).on_change(cx.listener(|w, i: &usize, cx| w.select_track(*i, cx))).into_element()
            }
            "TrackName" if self.idle() => row().child(self.inspector.field(2, cx)),
            "TrackName" => StringView::new(track.name.clone()).cut(true).height(m::CONTROL_HEIGHT).into_element(),
            "TrackMute" => knob("Mute", "mute", track.mute),
            "TrackSolo" => knob("Solo", "solo", track.solo),
            "TrackVolume" => self.slider(cx, "volume", "Track volume", track.gain as i32, -96..=24, " dB").into_element(),
            "StereoPan" => self.slider(cx, "pan", "Pan", track.pan as i32, -100..=100, "%").into_element(),
            "MasterVolume" => self.slider(cx, "master", "Master volume", d.scene.master as i32, -96..=24, " dB").into_element(),
            "ChannelRouting" => routing(cx, track.channels, false, enabled).into_element(),
            _ => return None,
        })
    }

    fn effect_controls(&self, part: &Part, cx: &Cx<Self>) -> Option<Element> {
        let ui = &self.inspector;
        let slider = match part.kind.as_str() {
            "SelectionGain" => self.slider(cx, "gain", "Gain", ui.gain as i32, -36..=24, " dB"),
            "EqualizerBand" => match part.string("band") {
                "low" => self.slider(cx, "low", "Bass", ui.bands[0] as i32, -24..=24, " dB"),
                "middle" => self.slider(cx, "middle", "Midrange", ui.bands[1] as i32, -24..=24, " dB"),
                "high" => self.slider(cx, "high", "Treble", ui.bands[2] as i32, -24..=24, " dB"),
                _ => return None,
            },
            "CompressorThreshold" => self.slider(cx, "threshold", "Threshold", ui.threshold as i32, -60..=0, " dB"),
            "CompressorRatio" => self.slider(cx, "ratio", "Ratio", ui.ratio as i32, 1..=20, ":1"),
            "NoiseFloor" => self.slider(cx, "floor", "Noise floor", ui.floor as i32, -90..=-12, " dB"),
            "SilenceDuration" => self.slider(cx, "silence", "Minimum gap", ui.silence as i32, 100..=3000, " ms"),
            "ChannelRouting" if part.flag("selection") => return Some(routing(cx, ui.route, true, self.idle()).into_element()),
            _ => return None,
        };
        Some(slider.into_element())
    }

    fn library_controls(&self, kind: &str, width: f32, height: f32, separate: bool, cx: &Cx<Self>) -> Option<Element> {
        let ui = &self.inspector;
        let compact = height < 214.;
        let details = || {
            Button::new(if ui.details { "Done" } else { "Details" }).small().on_click(cx.listener(|w, _, cx| {
                w.inspector.details = !w.inspector.details;
                cx.invalidate();
            }))
        };
        Some(match kind {
            "RecordingMetadata" if self.doc.is_some() && self.idle() => {
                if compact && !ui.details {
                    if separate {
                        return None;
                    }
                    return Some(details().into_element());
                }
                let fields = column().gap(px(m::TIGHT)).child(row().child(ui.field(0, cx))).child(row().child(ui.field(1, cx)));
                if compact { fields.child(details()) } else { fields }
            }
            "RecordingFolder" => {
                let mut buttons = row().flex_wrap().child(button(cx, "Choose Folder…", "library-folder", self.idle()));
                if !compact || ui.folder.is_some() {
                    buttons = buttons.child(button(cx, "Refresh", "refresh-library", self.idle() && ui.folder.is_some()));
                }
                if compact && separate && self.doc.is_some() && self.idle() {
                    buttons = buttons.child(div().flex_1()).child(details());
                }
                buttons
            }
            "RecordingSearch" if height >= 106. => row().child(ui.field(5, cx)),
            "RecordingList" if height >= 66. => self.recording_list(width, cx),
            _ => return None,
        })
    }

    fn inspector_control(&self, part: &Part, cx: &Cx<Self>, width: f32, height: f32, separate: bool) -> Option<Element> {
        let ui = &self.inspector;
        let key = part.kind.as_str();
        if key == "AudioButton" {
            let cmd = part.string("command");
            let beside = match cmd {
                "go" if !self.idle() || height < 96. => return None,
                "marker" if !self.idle() || height < 66. => return None,
                "previous-marker" | "next-marker" | "remove-marker" if !self.idle() || height < 138. => return None,
                "open-recording" if height < 214. => return None,
                "devices" | "go" | "marker" => true,
                _ => false,
            };
            let b = self.audio_button(cmd, cx)?.small();
            return Some(if beside { b.beside(olo_kit::style::PLAIN_SIZE) } else { b }.into_element());
        }
        if let Some(control) = self.input_controls(key, cx).or_else(|| self.library_controls(key, width, height, separate, cx)) {
            return Some(control);
        }
        let d = self.doc.as_ref()?;
        Some(match key {
            "FramePosition" if self.idle() && height >= 96. => {
                let field = TextControl::new(cx, &ui.fields[4]).label(FIELDS[4].1).error(ui.frame(d, cx).is_none());
                let hint = format!("{} (0 … {})", tr!("Go to frame"), d.scene.end());
                olo_kit::tip::on(div().flex_1().min_w_0().child(field), "recorder-position", hint)
            }
            "MarkerName" if self.idle() && height >= 66. => ui.field(3, cx),
            "MarkerList" | "TranscriptList" => self.cue_list(d, key == "TranscriptList", width, cx),
            "TranscriptDetail" if height >= 138. && !d.scene.words.is_empty() => div().h(px((height * 0.30).clamp(64., 130.))).w_full().flex_shrink_0().child(ui.caption.element()),
            "AudioHistory" => self.history(d, width, cx),
            _ => self.effect_controls(part, cx).or_else(|| self.track_controls(d, key, cx))?,
        })
    }

    pub(super) fn inspector_view(&self, part: &Part, cx: &Cx<Self>, width: f32, height: f32) -> Element {
        let ui = &self.inspector;
        let body = column().h_full().min_h_0().w(px(width)).pr(px(m::SPACING)).flex_shrink_0();
        let inner = (width - m::SPACING * 2. - olo_kit::widgets::SCROLL_BAR).max(100.);
        let separate = part.find("RecordingMetadata").is_some() && part.find("RecordingFolder").is_some();
        let details = height < 214. && ui.details && self.doc.is_some() && self.idle() && part.find("RecordingMetadata").is_some();
        let empty = self.doc.is_none()
            && ["TrackSelector", "TrackName", "TrackVolume", "SelectionGain", "MarkerList", "TranscriptList", "AudioHistory"].iter().any(|kind| part.find(kind).is_some())
            && ["RecordingFolder", "RecordingList", "RecordingSource", "StereoInput", "InputGain"].iter().all(|kind| part.find(kind).is_none());
        let scroll = empty || details || part.flag("scroll");
        let mut content = column().gap(px(if height < 200. { m::TIGHT } else { m::SPACING }));
        if empty {
            content = content.child(StringView::new("Open or record audio first.").dim(true).wrap(true)).child(button(cx, "Open…", "open", self.idle()));
        } else {
            for child in &part.children {
                if let Some(element) = child.render(&mut |part| {
                    if details && part.kind != "RecordingMetadata" {
                        return None;
                    }
                    self.inspector_control(part, cx, inner, height, separate)
                }) {
                    content = content.child(element);
                }
            }
        }
        if !scroll {
            return body.child(content.flex_1().min_h_0());
        }
        let scroll = ScrollView::new(&ui.scroll).border(false).auto_hide(true).child(div().w_full().pr(px(m::TIGHT)).flex_shrink_0().child(content));
        body.child(div().w_full().min_h_0().flex_1().child(scroll))
    }
}
