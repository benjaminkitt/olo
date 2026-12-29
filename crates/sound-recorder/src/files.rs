//! The selected path stays with the native file panel and the worker.
//! A cancelled panel or failed read leaves the open document in place.

use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use olo_kit::{
    Cx,
    app_kit::pool,
    file_panel::{self, FilePanel, PanelResult, Verdict},
    files::Identity,
    tr,
    widgets::{Leaving, Unsaved, ask_to_save},
};
use serde_json::Value;

use super::{Activity, Clip, Document, Edit, Workspace, audio::Result};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum After {
    Stay,
    Open,
    Close,
    New,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Operation {
    Open,
    Save,
    Restore,
}

impl Workspace {
    /// The native host gives each file opened in Tracker a fresh window.
    pub fn open_files(&mut self, files: Vec<PathBuf>, cx: &mut Cx<Self>) {
        if self.doc.is_none()
            && self.idle()
            && let [path] = files.as_slice()
            && path.is_absolute()
        {
            self.open(path.clone(), cx);
        }
    }

    pub(super) fn leave(&mut self, after: After, cx: &mut Cx<Self>) {
        if !self.dirty() {
            self.finish(after, cx);
            return;
        }
        let name = self.doc.as_ref().unwrap().name();
        self.begin(Activity::Dialog, cx);
        let reason = if after == After::Close { Leaving::Closing } else { Leaving::MovingOn };
        let then = cx.listener(move |w, choice: &Option<Unsaved>, cx| match choice {
            Some(Unsaved::DontSave) => w.finish(after, cx),
            Some(Unsaved::Save) => w.save_as(after, cx),
            None => w.cancel_panel(cx),
        });
        if ask_to_save(cx, "Sound Recorder", &name, reason, then).is_none() {
            self.cancel_panel(cx);
        }
    }

    fn finish(&mut self, after: After, cx: &mut Cx<Self>) {
        self.begin(Activity::Idle, cx);
        match after {
            After::Close => {
                self.doc = None;
                cx.request_close();
            }
            After::Open => self.panel(false, After::Stay, cx),
            After::New => self.doc = None,
            After::Stay if self.closing => cx.request_close(),
            After::Stay => {}
        }
    }

    fn cancel_panel(&mut self, cx: &mut Cx<Self>) {
        self.begin(Activity::Idle, cx);
        if std::mem::take(&mut self.closing) {
            cx.cancel_deferred_close();
        }
    }

    pub(super) fn save_as(&mut self, after: After, cx: &mut Cx<Self>) {
        self.panel(true, after, cx);
    }

    fn panel(&mut self, save: bool, after: After, cx: &mut Cx<Self>) {
        let dir = self.doc.as_ref().and_then(|d| d.path.as_deref()?.parent().map(PathBuf::from)).or_else(olo_xdg::home_dir).unwrap_or_default();
        let (title, panel) = if save {
            let Some(doc) = &self.doc else { return };
            let panel = FilePanel::save(dir, doc.name()).check(|path, _| {
                if path.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("wav") || ext.eq_ignore_ascii_case("wave")) {
                    Verdict::Go
                } else {
                    let name = path.file_name().unwrap_or_default().to_string_lossy();
                    Verdict::RefuseAs(tr!("Use the .wav extension for a WAV file.").into(), format!("{name}.wav"))
                }
            });
            ("Save Recording As", panel)
        } else {
            ("Open WAV File", FilePanel::open(dir).types(&["wav", "wave"]))
        };
        self.begin(Activity::Dialog, cx);
        let owner = cx.doer();
        let shown = file_panel::show_here(cx, title, panel, move |answer| {
            owner.run(move |w, cx| match answer.result {
                PanelResult::Chosen(path) if save => w.save(path, answer.replacing, after, cx),
                PanelResult::Chosen(path) => w.open(path, cx),
                _ => w.cancel_panel(cx),
            });
        });
        if shown.is_none() {
            self.cancel_panel(cx);
        }
    }

    fn open(&mut self, path: PathBuf, cx: &mut Cx<Self>) {
        self.file_task(
            Operation::Open,
            cx,
            move |progress| Clip::open(&path, progress).map(|clip| Document::new(clip, Some(path))),
            |w, doc, cx| {
                w.doc = Some(doc);
                w.finish(After::Stay, cx);
            },
        );
    }

    fn save(&mut self, path: PathBuf, replacing: Option<Identity>, after: After, cx: &mut Cx<Self>) {
        let Some(doc) = &self.doc else { return };
        let take = doc.clip.take.clone();
        let frames = doc.edit.frames.clone();
        self.file_task(
            Operation::Save,
            cx,
            move |progress| {
                take.save(frames, &path, replacing, progress)?;
                Ok(path)
            },
            move |w, path, cx| {
                if let Some(d) = &mut w.doc {
                    d.saved = Some(d.edit.frames.clone());
                    d.path = Some(path);
                }
                w.finish(if w.closing { After::Close } else { after }, cx);
            },
        );
    }

    pub(super) fn restore_clip(&mut self, saved: Value, cx: &mut Cx<Self>) {
        self.file_task(
            Operation::Restore,
            cx,
            move |progress| {
                let clip = Clip::restore(&saved["take"], progress)?;
                let mut doc = Document::new(clip, None);
                doc.restored_name = saved["name"].as_str().filter(|s| !s.is_empty() && s.len() <= 255 && !s.contains('/') && !s.chars().any(char::is_control)).map(str::to_owned);
                if let Ok([start, end, anchor, cursor]) = serde_json::from_value::<[usize; 4]>(saved["edit"].clone())
                    && start < end
                    && end <= doc.edit.frames.end
                {
                    let old = std::mem::replace(&mut doc.edit, Edit { frames: start..end, anchor: anchor.clamp(start, end), cursor: cursor.clamp(start, end) });
                    if doc.edit.frames != old.frames {
                        doc.undo.push(old);
                    }
                }
                if saved["dirty"] == false {
                    doc.saved = Some(doc.edit.frames.clone());
                }
                Ok(doc)
            },
            |w, doc, cx| {
                w.doc = Some(doc);
                w.finish(After::Stay, cx);
            },
        );
    }

    pub(super) fn resume_waveform(&mut self, cx: &mut Cx<Self>) {
        let Some(doc) = self.doc.as_ref().filter(|d| self.idle() && !d.clip.waveform.ready()) else { return };
        let take = doc.clip.take.clone();
        let frames = doc.clip.waveform.frames;
        self.file_task(
            Operation::Restore,
            cx,
            move |progress| take.waveform(frames, progress),
            |w, waveform, cx| {
                if let Some(doc) = &mut w.doc {
                    doc.clip.waveform = waveform;
                }
                w.finish(After::Stay, cx);
            },
        );
    }

    fn file_task<T: Send + 'static>(
        &mut self,
        operation: Operation,
        cx: &mut Cx<Self>,
        task: impl FnOnce(&mut dyn FnMut(usize, usize) -> Result<()>) -> Result<T> + Send + 'static,
        finish: impl FnOnce(&mut Self, T, &mut Cx<Self>) + Send + 'static,
    ) {
        let stop = Arc::new(AtomicBool::new(false));
        self.begin(Activity::File { operation, stop: stop.clone(), progress: None }, cx);
        let owner = cx.doer();
        pool::run(move || {
            let mut last = Instant::now();
            let result = task(&mut |done, total| {
                if stop.load(Ordering::Acquire) {
                    return Err(String::new());
                }
                if last.elapsed() >= Duration::from_millis(120) {
                    last = Instant::now();
                    owner.run(move |w, cx| {
                        if let Activity::File { progress, .. } = &mut w.activity {
                            *progress = Some(done as f32 / total as f32);
                            cx.invalidate();
                        }
                    });
                }
                Ok(())
            });
            owner.run(move |w, cx| match result {
                Ok(value) => finish(w, value, cx),
                Err(_) if operation == Operation::Open && w.closing => {
                    w.begin(Activity::Idle, cx);
                    cx.request_close();
                }
                Err(why) => {
                    w.cancel_panel(cx);
                    w.error = (!why.is_empty()).then_some(why);
                }
            });
        })
        .detach();
    }
}
