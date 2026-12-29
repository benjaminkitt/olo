//! A native microphone recorder and WAV editor. The host can change the
//! waveform scale. Recording and file choices stay in this view.

mod audio;
mod capture;
mod controls;
mod files;
#[cfg(test)]
mod tests;

use std::{
    cell::Cell,
    ops::Range,
    path::PathBuf,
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

#[derive(Clone)]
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

struct Document {
    clip: Clip,
    edit: Edit,
    saved: Option<Range<usize>>,
    path: Option<PathBuf>,
    restored_name: Option<String>,
    undo: Vec<Edit>,
    redo: Vec<Edit>,
}

impl Document {
    fn new(clip: Clip, path: Option<PathBuf>) -> Self {
        let frames = 0..clip.waveform.frames;
        let saved = path.as_ref().map(|_| frames.clone());
        Self { clip, edit: Edit::new(frames), path, saved, restored_name: None, undo: vec![], redo: vec![] }
    }

    fn dirty(&self) -> bool {
        self.saved.as_ref() != Some(&self.edit.frames)
    }

    fn name(&self) -> String {
        self.path.as_deref().and_then(|path| path.file_name()).map(olo_kit::files::display_basename).or_else(|| self.restored_name.clone()).unwrap_or_else(|| tr!("Recording.wav").to_owned())
    }

    fn edit(&mut self, command: &str) -> bool {
        match command {
            "trim" if self.edit.can_trim() => {
                let keep = Edit::new(self.edit.selection());
                self.undo.push(std::mem::replace(&mut self.edit, keep));
                self.redo.clear();
            }
            "undo" if !self.undo.is_empty() => self.redo.push(std::mem::replace(&mut self.edit, self.undo.pop().unwrap())),
            "redo" if !self.redo.is_empty() => self.undo.push(std::mem::replace(&mut self.edit, self.redo.pop().unwrap())),
            "select-all" => {
                self.edit.anchor = self.edit.frames.start;
                self.edit.cursor = self.edit.frames.end;
            }
            _ => return false,
        }
        true
    }
}

struct Playing {
    player: Player,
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

/// One editor per OTalk window. The selected frames and edit history use
/// offsets into a single take so repeated trims do not copy the samples.
pub struct Workspace {
    doc: Option<Document>,
    activity: Activity,
    scale: &'static str,
    room: Size<Pixels>,
    focus: FocusHandle,
    dragging: bool,
    error: Option<String>,
    closing: bool,
    upgrading: Cell<bool>,
    recovering: Option<Value>,
    serial: u64,
}

impl Workspace {
    pub fn new(_: &mut Cx<Self>) -> Self {
        Self {
            doc: None,
            activity: Activity::Idle,
            scale: "linear",
            room: Size::default(),
            focus: FocusHandle::new(),
            dragging: false,
            error: None,
            closing: false,
            upgrading: Cell::new(false),
            recovering: None,
            serial: 0,
        }
    }

    pub fn configure(&mut self, mode: &str, cx: &mut Cx<Self>) {
        let scale = match mode {
            "auto" => "auto",
            "quiet" => "quiet",
            _ => "linear",
        };
        if self.scale != scale {
            self.scale = scale;
            cx.invalidate();
        }
    }

    pub fn session_blocked(&self, _: &WindowCx) -> bool {
        self.dirty() || matches!(self.activity, Activity::Recording { .. } | Activity::Dialog | Activity::File { operation: files::Operation::Save | files::Operation::Restore, .. })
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
        if !self.upgrading.take() {
            return Value::Null;
        }
        if let Some(saved) = &self.recovering {
            return saved.clone();
        }
        if let Activity::Recording { live: Some(clip), .. } = &self.activity {
            return json!({"take": clip.take.handoff(), "dirty": true});
        }
        let Some(d) = &self.doc else { return Value::Null };
        json!({
            "take": d.clip.take.handoff(),
            "name": d.name(),
            "dirty": d.dirty(),
            "edit": [d.edit.frames.start, d.edit.frames.end, d.edit.anchor, d.edit.cursor]
        })
    }

    pub fn restore(&mut self, state: &Value, cx: &mut Cx<Self>) {
        if olo_kit::restore::restarted() && state["take"].is_object() && self.idle() && self.doc.is_none() {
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
        if cfg!(test) || agent::invoking() || !cx.is_window_active() || !cx.is_window_shown() || cx.surface_id().is_none() || !self.idle() || self.dirty() {
            return;
        }
        if std::env::var_os("OLO_TEST_DESKTOP").is_some() {
            self.error = Some(tr!("The microphone is off on a test desktop.").to_owned());
            cx.invalidate();
            return;
        }
        let preview = cx.doer();
        let finished = cx.doer();
        let started = capture::start(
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
                        w.doc = Some(Document::new(clip, None));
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

    fn play(&mut self, cx: &mut Cx<Self>) {
        if cfg!(test) || agent::invoking() || !self.idle() || cx.surface_id().is_none() {
            return;
        }
        let Some(doc) = &self.doc else { return };
        let frames = doc.edit.playback();
        let player = Player::start(&doc.clip.take.input(frames.clone()));
        self.begin(Activity::Playing(Playing { player, head: frames.start, frames, started: Instant::now() }), cx);
        self.focus.focus(cx);
        self.follow_player(cx);
    }

    fn follow_player(&mut self, cx: &mut Cx<Self>) {
        let Activity::Playing(p) = &mut self.activity else { return };
        let opening = p.player.opening();
        let state = &p.player.state;
        if (!opening && (!state.playing.load(Ordering::Relaxed) || state.finished.load(Ordering::Relaxed))) || (opening && p.started.elapsed() > Duration::from_secs(8)) {
            let error = state.error.lock().unwrap().take().or_else(|| (!state.finished.load(Ordering::Relaxed)).then(|| tr!("Playback stopped because the output is unavailable.").to_owned()));
            self.begin(Activity::Idle, cx);
            self.error = error;
            return;
        }
        if let Some(doc) = &self.doc {
            let at = (state.position_ms.load(Ordering::Relaxed) * doc.clip.take.spec.sample_rate as u64 / 1000) as usize;
            let head = (p.frames.start + at).min(p.frames.end);
            if head != p.head {
                p.head = head;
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
        match command {
            "stop" => self.stop(cx),
            "play" => self.play(cx),
            "open" | "save-as" | "new-recording" if self.idle() && !agent::invoking() => match command {
                "open" => self.leave(files::After::Open, cx),
                "save-as" if self.doc.is_some() => self.save_as(files::After::Stay, cx),
                "new-recording" => self.leave(files::After::New, cx),
                _ => return false,
            },
            _ if self.idle() => {
                if !self.doc.as_mut().is_some_and(|doc| doc.edit(command)) {
                    return false;
                }
                self.focus.focus(cx);
                self.error = None;
                cx.invalidate();
            }
            _ => return false,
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
                if matches!(self.activity, Activity::Recording { .. } | Activity::File { operation: files::Operation::Open, .. }) {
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
