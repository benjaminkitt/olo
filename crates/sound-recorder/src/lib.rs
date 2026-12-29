//! OTalk arranges the timeline, transport, tools and effect settings.
//! Native controls keep the project, device access and file choices private.

mod audio;
mod capture;
mod codecs;
mod composition;
mod controls;
mod document_api;
mod files;
mod inspector;
mod mix;
mod project;
mod speech;
mod timeline;
mod transport;
mod waveform;
use files::{After, Operation};
pub use project::preview;
use timeline::Document;
pub use transport::audio_button_label;
#[cfg(test)]
mod tests;

use std::{
    cell::Cell,
    ops::Range,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use olo_kit::{Cx, Element, FocusHandle, Pixels, Size, View, WindowCx, agent, tr};
use olo_preview::audio::Player;
use serde_json::{Value, json};

use audio::Clip;

#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct Edit {
    frames: Range<usize>,
    anchor: usize,
    cursor: usize,
}

impl Edit {
    fn new(frames: Range<usize>) -> Self {
        Self { anchor: frames.start, cursor: frames.start, frames }
    }

    fn selection(&self) -> Range<usize> {
        self.anchor.min(self.cursor)..self.anchor.max(self.cursor)
    }

    fn playback(&self) -> Range<usize> {
        let selected = self.selection();
        if !selected.is_empty() {
            selected
        } else if self.cursor == self.frames.end {
            self.frames.clone()
        } else {
            self.cursor..self.frames.end
        }
    }

    fn can_trim(&self) -> bool {
        self.cursor != self.anchor && self.selection() != self.frames
    }
}

struct Playing {
    player: Player,
    console: mix::Console,
    frames: Range<usize>,
    head: usize,
    started: Instant,
}

enum Activity {
    Idle,
    Dialog,
    File { operation: files::Operation, stop: Arc<AtomicBool>, progress: Option<f32> },
    Recording { stop: capture::Stop, live: Option<Clip> },
    Playing(Playing),
}

/// Each host tab owns a project and its transport.
pub struct Workspace {
    doc: Option<Document>,
    activity: Activity,
    scale: &'static str,
    panel: &'static str,
    hide: bool,
    inspector: inspector::Inspector,
    speed: f64,
    repeat: bool,
    devices: capture::Devices,
    setup: capture::Setup,
    title: String,
    last_adjustment: Option<(&'static str, usize, u64, Instant)>,
    room: Size<Pixels>,
    area: Size<Pixels>,
    parts: Arc<olo_kit::parts::Part>,
    legacy: bool,
    focus: FocusHandle,
    dragging: bool,
    plot: waveform::Plot,
    error: Option<String>,
    closing: bool,
    upgrading: Cell<bool>,
    recovering: Option<Value>,
    serial: u64,
}

impl Workspace {
    pub fn new(cx: &mut Cx<Self>) -> Self {
        Self {
            doc: None,
            activity: Activity::Idle,
            scale: "linear",
            panel: "tracks",
            inspector: inspector::Inspector::new(cx),
            hide: false,
            speed: 1.,
            repeat: false,
            setup: capture::Setup::default(),
            devices: capture::Devices::default(),
            title: String::new(),
            last_adjustment: None,
            room: Size::default(),
            area: Size::default(),
            parts: composition::legacy("tracks"),
            legacy: true,
            focus: FocusHandle::new(),
            dragging: false,
            plot: Default::default(),
            error: None,
            closing: false,
            upgrading: Cell::new(false),
            recovering: None,
            serial: 0,
        }
    }

    pub fn configure(&mut self, mode: &str, cx: &mut Cx<Self>) {
        let (scale, panel) = mode.split_once(':').unwrap_or((mode, "tracks"));
        let scale = match scale {
            "auto" => "auto",
            "quiet" => "quiet",
            _ => "linear",
        };
        let panel = inspector::PANELS.iter().copied().find(|p| *p == panel).unwrap_or("tracks");
        if self.panel != panel {
            self.panel = panel;
            self.switch_parts(panel);
            cx.invalidate();
        }
        if self.scale != scale {
            self.scale = scale;
            cx.invalidate();
        }
    }

    fn supports_inspector(&self) -> bool {
        // The host checks all layouts. Tracks can hide the inspector on
        // this frame even when the app accepts panel choices.
        self.parts.props.get("hasInspector").and_then(Value::as_bool) != Some(false)
    }

    fn show(&mut self, panel: &'static str, cx: &mut Cx<Self>) -> bool {
        if !self.supports_inspector() {
            return false;
        }
        if panel != self.panel {
            cx.emit(panel.to_string());
        }
        self.panel = panel;
        self.switch_parts(panel);
        cx.invalidate();
        true
    }

    pub fn layout_preferences(&self) -> Value {
        json!({"width":self.inspector.side.width().clamp(230.,900.)})
    }

    pub fn restore_layout_preferences(&mut self, state: &Value, cx: &mut Cx<Self>) {
        if let Some(width) = state["width"].as_f64() {
            let side = self.inspector.side.clone();
            self.inspector.side = side.clone().restored(Some(width.clamp(230., 900.) as f32), side.collapsed());
            cx.invalidate();
        }
    }

    pub fn document_paths(&self) -> Vec<PathBuf> {
        self.doc.as_ref().and_then(|d| d.path.clone()).into_iter().collect()
    }

    pub fn distraction_free(&mut self, enabled: bool, cx: &mut Cx<Self>) {
        if self.hide != enabled {
            self.hide = enabled;
            cx.invalidate()
        }
    }

    pub fn recovery_revision(&self, _: &WindowCx) -> Option<u64> {
        let frames = if let Activity::Recording { live: Some(live), .. } = &self.activity { live.waveform.frames as u64 } else { 0 };
        if !self.dirty() && frames == 0 {
            return None;
        }
        let version = self.doc.as_ref().map_or(0, |d| d.version);
        Some(self.serial.rotate_left(37) ^ version.rotate_left(22) ^ frames)
    }

    fn live_document(&self) -> Option<Document> {
        if let Activity::Recording { live: Some(clip), .. } = &self.activity
            && clip.waveform.frames > 0
        {
            return Document::recorded(self.doc.clone(), clip.clone(), self.title.clone()).ok();
        }
        self.doc.clone()
    }

    pub fn recovery(&self, _: &WindowCx) -> Box<dyn FnOnce(&Path, Option<&Path>) -> Value + Send> {
        let doc = self.live_document();
        Box::new(move |dir, previous| doc.map_or(Value::Null, |d| project::backup(dir, previous, &d)))
    }

    pub fn recover(&mut self, state: &Value, private_dir: &Path, cx: &mut Cx<Self>) -> bool {
        if !matches!(state["version"].as_u64(), Some(1 | 2)) || !self.idle() || self.doc.is_some() || !private_dir.is_absolute() {
            return false;
        }
        let dir = private_dir.to_path_buf();
        self.file_task(Operation::Restore, cx, move |progress, _| project::recover(&dir, progress), |w, d, cx| w.loaded(d, cx));
        true
    }

    pub fn session_blocked(&self, _: &WindowCx) -> bool {
        self.dirty()
            || matches!(
                self.activity,
                Activity::Recording { .. }
                    | Activity::Dialog
                    | Activity::File {
                        operation: Operation::Save | Operation::Export | Operation::Restore | Operation::Copy | Operation::Paste | Operation::Process | Operation::Import | Operation::Transcribe,
                        ..
                    }
            )
    }

    /// Losing the OTalk connection stops sound immediately. An approved
    /// save can finish while the host reconnects.
    pub fn suspend(&mut self, cx: &mut Cx<Self>) {
        if matches!(self.activity, Activity::Recording { .. } | Activity::Playing(_)) {
            self.stop(cx);
        }
    }

    pub fn prepare_upgrade(&mut self, cx: &mut Cx<Self>) {
        self.upgrading.set(true);
        if let Activity::Recording { stop, live } = &mut self.activity
            && let Some(latest) = stop.preview()
        {
            *live = Some(latest);
        }
        self.stop(cx);
    }

    pub fn snapshot(&self, _: &WindowCx) -> Value {
        let mut state = json!({"width":self.inspector.side.width(),"speed":self.speed,"repeat":self.repeat});
        if self.upgrading.take() {
            if let Some(saved) = &self.recovering {
                return saved.clone();
            }
            let mut value = self.doc.as_ref().map(project::handoff).unwrap_or_else(|| json!({}));
            if let Activity::Recording { live: Some(clip), .. } = &self.activity
                && clip.waveform.frames > 0
            {
                let pending = clip.take.handoff();
                if self.doc.is_some() {
                    value["pending"] = pending;
                    value["title"] = json!(self.title);
                } else {
                    value["take"] = pending;
                    value["name"] = json!(self.title);
                    value["dirty"] = json!(true);
                }
            }
            value["layout"] = state;
            state = value;
        }
        state
    }

    pub fn restore(&mut self, state: &Value, cx: &mut Cx<Self>) {
        let layout = state.get("layout").unwrap_or(state);
        self.restore_layout_preferences(layout, cx);
        self.speed = layout["speed"].as_f64().unwrap_or(1.).clamp(0.25, 2.);
        self.repeat = layout["repeat"] == true;
        if olo_kit::restore::restarted() && (state["take"].is_object() || state["index"].is_object() || state["index"].is_string()) && self.idle() && self.doc.is_none() {
            self.recovering = Some(state.clone());
            self.restore_clip(state.clone(), cx);
        }
    }

    fn idle(&self) -> bool {
        matches!(self.activity, Activity::Idle)
    }

    fn dirty(&self) -> bool {
        self.doc.as_ref().is_some_and(Document::dirty)
    }

    fn begin(&mut self, activity: Activity, cx: &mut Cx<Self>) {
        if matches!(activity, Activity::Idle) {
            self.recovering = None;
        }
        self.activity = activity;
        self.dragging = false;
        self.error = None;
        self.serial += 1;
        cx.invalidate();
    }

    fn record(&mut self, cx: &mut Cx<Self>) {
        if !self.can_record()
            || !self.devices.available(&self.setup.source)
            || cfg!(test)
            || agent::invoking()
            || !cx.is_window_active()
            || !cx.is_window_shown()
            || cx.surface_id().is_none()
            || !self.idle()
            || self.doc.as_ref().is_some_and(|d| !d.room())
        {
            return;
        }
        if std::env::var_os("OLO_TEST_DESKTOP").is_some() {
            self.error = Some(tr!("The microphone is off on a test desktop.").to_owned());
            cx.invalidate();
            return;
        }
        let preview = cx.doer();
        let finished = cx.doer();
        self.title = tr!("Recording {}", chrono::Local::now().format("%Y-%m-%d %H.%M.%S"));
        let started = capture::start(
            self.setup.clone(),
            move || {
                preview.run(|w, cx| {
                    if let Activity::Recording { stop, live } = &mut w.activity
                        && let Some(latest) = stop.preview()
                    {
                        *live = Some(latest);
                        cx.invalidate();
                    }
                });
            },
            move |done| {
                finished.run(move |w, cx| {
                    w.begin(Activity::Idle, cx);
                    if let Some(clip) = done.clip {
                        match Document::recorded(w.doc.clone(), clip, w.title.clone()) {
                            Ok(doc) => {
                                w.inspector.sync(&doc, cx);
                                w.doc = Some(doc);
                            }
                            Err(error) => {
                                w.error = Some(error);
                                return;
                            }
                        }
                    }
                    w.error = done.error;
                    if w.closing {
                        cx.request_close();
                    }
                });
            },
        );
        match started {
            Ok(stop) => {
                self.focus.focus(cx);
                self.begin(Activity::Recording { stop, live: None }, cx);
            }
            Err(why) => {
                self.error = Some(why);
                cx.invalidate();
            }
        }
    }

    fn stop(&mut self, cx: &mut Cx<Self>) {
        match &self.activity {
            Activity::Recording { stop, .. } => stop.request(),
            Activity::Playing(_) => self.activity = Activity::Idle,
            Activity::File { stop, .. } => stop.store(true, Ordering::Release),
            _ => return,
        }
        cx.invalidate();
    }

    fn set_speed(&mut self, speed: f64, cx: &mut Cx<Self>) {
        if !speed.is_finite() {
            return;
        }
        let speed = speed.clamp(olo_preview::audio::MIN_RATE, olo_preview::audio::MAX_RATE);
        if self.speed != speed {
            self.speed = speed;
            if let Activity::Playing(p) = &self.activity {
                p.player.set_rate(speed);
            }
            cx.invalidate();
        }
    }

    fn repeat(&mut self, on: bool, cx: &mut Cx<Self>) {
        self.repeat = on;
        if let Activity::Playing(p) = &self.activity {
            p.console.repeat(on);
        }
        cx.invalidate();
    }

    fn play(&mut self, cx: &mut Cx<Self>) {
        if cfg!(test) || agent::invoking() || !self.idle() || cx.surface_id().is_none() {
            return;
        }
        let Some(doc) = &self.doc else { return };
        let frames = doc.edit.playback();
        if frames.is_empty() {
            return;
        }
        let (mix, console) = mix::Mix::live(doc);
        console.repeat(self.repeat);
        // Queue the rate change before uncorking nonstandard speeds.
        // No opening buffer should be heard first at normal speed.
        let player = Player::start_with(&mix.playback(frames.clone()), self.speed == 1.);
        if self.speed != 1. {
            player.set_rate(self.speed);
            player.set_playing(true);
        }
        self.begin(Activity::Playing(Playing { player, console, head: frames.start, frames, started: Instant::now() }), cx);
        self.focus.focus(cx);
        self.follow_player(cx);
    }

    fn follow_player(&mut self, cx: &mut Cx<Self>) {
        let Activity::Playing(p) = &mut self.activity else { return };
        let state = &p.player.state;
        let opening = p.player.opening()
            || !state.playing.load(Ordering::Relaxed) && !state.finished.load(Ordering::Relaxed) && p.started.elapsed() < Duration::from_secs(1) && state.error.lock().unwrap().is_none();
        if self.repeat && !opening && state.finished.load(Ordering::Relaxed) {
            p.player.toggle();
            p.started = Instant::now();
        } else if (!opening && (!state.playing.load(Ordering::Relaxed) || state.finished.load(Ordering::Relaxed))) || (opening && p.started.elapsed() > Duration::from_secs(8)) {
            let error = state.error.lock().unwrap().take().or_else(|| (!state.finished.load(Ordering::Relaxed)).then(|| tr!("Playback stopped because the output is unavailable.").to_owned()));
            self.begin(Activity::Idle, cx);
            self.error = error;
            return;
        }
        if let Some(doc) = &mut self.doc {
            let at = (state.position_ms.load(Ordering::Relaxed) * doc.scene.rate as u64 / 1000) as usize;
            let head = p.frames.start + at % p.frames.len();
            if head != p.head {
                p.head = head;
                if !doc.view.contains(&head) && !doc.view.is_empty() {
                    doc.pan(head.saturating_sub(doc.view.len() / 8));
                }
                cx.invalidate();
            }
        }
        let serial = self.serial;
        cx.after_do(Duration::from_millis(66), move |w, cx| {
            if w.serial == serial {
                w.follow_player(cx);
            }
        });
    }
}

impl View for Workspace {
    type Message = ();

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        self.controls(cx)
    }

    fn command(&mut self, command: &str, cx: &mut Cx<Self>) -> bool {
        let native = !agent::invoking();
        if let Some(speed) = command.strip_prefix("speed-").and_then(|s| s.parse::<f64>().ok())
            && (olo_preview::audio::MIN_RATE..=olo_preview::audio::MAX_RATE).contains(&speed)
        {
            self.set_speed(speed, cx);
            return true;
        }
        if self.inspector.caption.is_focused(cx) {
            match command {
                "select-all" => {
                    self.inspector.caption.update(cx, olo_kit::widgets::TextView::select_all);
                    return true;
                }
                "copy" if native => {
                    let text = self.inspector.caption.read(cx).selected_text();
                    if !text.is_empty() {
                        olo_kit::clipboard::write(olo_kit::ClipboardItem::new_string(text.to_owned()));
                    }
                    return true;
                }
                "cut" | "paste" | "delete" => return false,
                _ => {}
            }
        }
        if self.idle()
            && matches!(command, "cut" | "copy" | "paste" | "undo" | "redo" | "select-all" | "delete")
            && let Some(field) = self.inspector.focused(cx)
        {
            if !native && matches!(command, "cut" | "copy" | "paste") {
                return false;
            }
            return field.update(cx, |f, cx| {
                if f.is_composing() {
                    return false;
                }
                match command {
                    "undo" => f.undo_step(cx),
                    "redo" => f.redo_step(cx),
                    "select-all" => f.select_all_text(cx),
                    "paste" => f.paste_from_clipboard(cx),
                    "copy" | "cut" | "delete" if !f.selection().is_empty() => {
                        if command != "delete" {
                            f.copy_to_clipboard()
                        }
                        if command != "copy" {
                            f.insert("", cx)
                        }
                    }
                    _ => return false,
                }
                true
            });
        }
        if let Some(panel) = command.strip_prefix("show-").and_then(|p| inspector::PANELS.iter().copied().find(|s| *s == p)) {
            return self.show(panel, cx);
        }
        match command {
            "stop" => self.stop(cx),
            "play" => self.play(cx),
            "loop" => self.repeat(!self.repeat, cx),
            "clear-clipping" if native => {
                if let Activity::Recording { stop, .. } = &self.activity {
                    stop.reset_clip();
                    cx.invalidate();
                } else {
                    return false;
                }
            }
            "pause" if native => {
                if let Activity::Recording { stop, .. } = &self.activity {
                    stop.pause(!stop.levels().paused);
                } else {
                    return false;
                }
            }
            "mute" | "solo" if matches!(self.activity, Activity::Playing(_)) => {
                if let (Some(d), Activity::Playing(p)) = (&mut self.doc, &self.activity) {
                    d.edit(command);
                    p.console.update(d);
                    cx.invalidate();
                }
            }
            _ if !self.idle() => return false,
            "open" if native => self.leave(After::Open, cx),
            "new-recording" if native => self.leave(After::New, cx),
            "save" | "save-as" if native && self.doc.is_some() => self.save_project(command == "save-as", After::Stay, cx),
            "export" if native && self.doc.is_some() => self.panel(Operation::Export, After::Stay, cx),
            "import" if native => self.panel(Operation::Import, After::Stay, cx),
            "library-folder" if native => self.panel(Operation::Library, After::Stay, cx),
            "refresh-library" if native => {
                let Some(dir) = self.inspector.folder.clone() else { return false };
                self.refresh_library(dir, cx);
            }
            "open-recording" if native => {
                let Some(index) = self.inspector.selected_recording(cx) else { return false };
                self.leave(After::Library(index), cx);
            }
            "transcribe" if native && self.doc.is_some() => self.panel(Operation::Transcribe, After::Stay, cx),
            "devices" if native && !cfg!(test) && std::env::var_os("OLO_TEST_DESKTOP").is_none() => self.refresh_devices(cx),
            "cut" | "copy" if native => self.copy(command == "cut", cx),
            "paste" if native => self.paste(cx),
            "join" | "normalize" | "silence" => self.process(command, cx),
            _ => {
                if !self.apply_tool(command, cx) && !self.doc.as_mut().is_some_and(|doc| doc.edit(command)) {
                    return false;
                }
                if let Some(doc) = &self.doc {
                    self.inspector.sync(doc, cx);
                }
                self.focus.focus(cx);
                self.error = None;
                self.last_adjustment = None;
                cx.invalidate();
            }
        }
        true
    }

    fn close_requested(&mut self, cx: &mut Cx<Self>) -> bool {
        match self.activity {
            Activity::Dialog => {
                if self.closing {
                    cx.defer_close();
                }
                return false;
            }
            Activity::Recording { .. } | Activity::File { .. } => {
                self.closing = true;
                cx.defer_close();
                if matches!(self.activity, Activity::Recording { .. } | Activity::File { operation: Operation::Open | Operation::Devices | Operation::Library, .. }) {
                    self.stop(cx);
                }
                return false;
            }
            Activity::Playing(_) => self.stop(cx),
            _ => {}
        }
        if !self.dirty() {
            return true;
        }
        self.closing = true;
        cx.defer_close();
        self.leave(files::After::Close, cx);
        false
    }

    fn window_activated(&mut self, active: bool, _: &mut Cx<Self>) {
        if !active {
            self.dragging = false;
        }
    }

    fn window_closing(&mut self, cx: &mut Cx<Self>) {
        self.stop(cx);
    }
}

impl Drop for Workspace {
    fn drop(&mut self) {
        if let Activity::File { stop, .. } = &self.activity {
            stop.store(true, Ordering::Release);
        }
    }
}
