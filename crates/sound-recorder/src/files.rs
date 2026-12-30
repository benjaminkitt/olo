//! Picker choices stay in this view. Opening or importing a recording
//! does not replace anything until the worker returns a complete result.

use std::{
    io::{Read, Write},
    ops::Range,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use olo_kit::{
    ClipboardItem, Cx,
    app_kit::pool,
    clipboard,
    file_panel::{self, Choice, Extensions, FilePanel, PanelResult, Verdict},
    files::{Identity, display_basename, entry::Entry},
    tr,
    widgets::{Leaving, Unsaved, ask_to_save},
};
use serde_json::Value;

use super::{
    Activity, Clip, Document, Workspace,
    audio::{self, Result},
    capture, codecs,
    mix::Mix,
    project, speech,
    timeline::{Effect, Placement},
};

const FORMATS: &[&str] = &["wav", "flac", "mp3", "aac", "m4a", "ogg"];
const AUDIO: &[&str] = &["wav", "wave", "flac", "mp3", "aac", "m4a", "ogg", "oga", "opus"];
const CLIP_LIMIT: usize = 64 * 1024 * 1024;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum After {
    Stay,
    Open,
    Close,
    New,
    Library(usize),
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Operation {
    Open,
    Save,
    Restore,
    Export,
    Import,
    Library,
    Devices,
    Process,
    Transcribe,
    Copy,
    Paste,
}

impl Operation {
    pub fn title(self) -> &'static str {
        match self {
            Self::Open => "Opening…",
            Self::Save => "Saving…",
            Self::Restore => "Restoring recording…",
            Self::Export => "Exporting audio…",
            Self::Import => "Adding audio…",
            Self::Library => "Finding recordings…",
            Self::Devices => "Finding inputs…",
            Self::Process => "Processing audio…",
            Self::Transcribe => "Transcribing locally…",
            Self::Copy => "Copying…",
            Self::Paste => "Pasting…",
        }
    }
}

pub struct Recording {
    pub name: String,
    pub detail: String,
    pub search: String,
    pub path: PathBuf,
}

fn ext(path: &Path) -> String {
    path.extension().and_then(|e| e.to_str()).unwrap_or_default().to_ascii_lowercase()
}

fn scan(dir: &Path, mut progress: impl FnMut(usize, usize) -> Result<()>) -> Result<Vec<Recording>> {
    let mut list = vec![];
    for (i, item) in std::fs::read_dir(dir).map_err(|e| e.to_string())?.take(16384).enumerate() {
        progress(i, 16384)?;
        let Ok(item) = item else { continue };
        if !item.file_type().is_ok_and(|t| t.is_file()) {
            continue;
        }
        let path = item.path();
        let extension = ext(&path);
        if extension != project::EXT && !AUDIO.contains(&extension.as_str()) {
            continue;
        }
        let mut name = display_basename(&item.file_name());
        let mut search = name.to_lowercase();
        let mut detail = extension.to_uppercase();
        if extension == project::EXT {
            if let Some(s) = Entry::open_to_read(&path).ok().flatten().and_then(|e| e.read_file().ok()).and_then(|mut input| project::Summary::read(&mut input).ok()) {
                search.push_str(&format!(" {} {}", s.title, s.notes).to_lowercase());
                if !s.title.is_empty() {
                    name = s.title.clone()
                }
                detail = s.description();
            }
        } else if let Ok(meta) = item.metadata() {
            detail = format!("{detail} · {:.1} MiB", meta.len() as f64 / 1_048_576.);
        }
        list.push(Recording { name, detail, search, path });
        if list.len() == 4096 {
            break;
        }
    }
    list.sort_by_cached_key(|e| e.name.to_lowercase());
    Ok(list)
}

fn decode(path: &Path, progress: &mut dyn FnMut(usize, usize) -> Result<()>, stop: &AtomicBool) -> Result<Clip> {
    if matches!(ext(path).as_str(), "wav" | "wave") {
        return Clip::open(path, progress);
    }
    codecs::decode(path, stop, progress)
}

fn copy_bytes(mix: &Mix, span: Range<usize>, out: &mut impl Write, limit: usize, mut progress: impl FnMut(usize, usize) -> Result<()>) -> Result<()> {
    let (mut input, size) = mix.input(span).open()?;
    if size > limit as u64 {
        return Err(tr!("Select a shorter section to copy.").into());
    }
    let mut block = vec![0u8; 64 * 1024];
    let mut done = 0;
    while done < size as usize {
        progress(done, size as usize)?;
        let n = input.read(&mut block).map_err(|e| e.to_string())?;
        if n == 0 {
            return Err(tr!("The recording ended before all the samples could be saved.").into());
        }
        out.write_all(&block[..n]).map_err(|e| e.to_string())?;
        done += n;
    }
    progress(done, size as usize)
}

pub(super) fn export(mix: &Mix, span: Range<usize>, path: &Path, replacing: Option<Identity>, progress: &mut dyn FnMut(usize, usize) -> Result<()>, stop: &AtomicBool) -> Result<()> {
    let format = ext(path);
    if matches!(format.as_str(), "wav" | "wave")
        && let Some((take, range)) = mix.direct(span.clone())
    {
        return take.save(range, path, replacing, stop, progress);
    }
    // A rendered WAV and every compressed format reopen as float samples.
    // Leave the destination alone when the selection cannot fit in a take.
    if span.len() > audio::MIX_FRAMES {
        return Err(tr!("The file is too large.").into());
    }
    audio::publish(path, replacing, stop, |out| {
        if matches!(format.as_str(), "wav" | "wave") {
            copy_bytes(mix, span, out, u32::MAX as usize, progress)
        } else {
            let (mut input, _) = mix.input(span).open()?;
            codecs::encode(&mut *input, out, &format, stop, progress)?;
            progress(1, 1)
        }
    })
    .map(|_| ())
}

impl Workspace {
    pub fn open_files(&mut self, files: Vec<PathBuf>, cx: &mut Cx<Self>) {
        if self.doc.is_none()
            && self.idle()
            && let [path] = files.as_slice()
            && path.is_absolute()
        {
            self.open(path.clone(), false, cx);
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
            Some(Unsaved::Save) => w.save_project(false, after, cx),
            None => w.cancel_panel(cx),
        });
        if ask_to_save(cx, "Sound Recorder", &name, reason, then).is_none() {
            self.cancel_panel(cx)
        }
    }

    fn finish(&mut self, after: After, cx: &mut Cx<Self>) {
        self.begin(Activity::Idle, cx);
        match after {
            After::Close => {
                self.doc = None;
                cx.request_close();
            }
            After::Open => self.panel(Operation::Open, After::Stay, cx),
            After::New => {
                self.doc = None;
                self.inspector.clear(cx);
            }
            After::Library(i) => {
                if let Some(item) = self.inspector.library.get(i) {
                    self.open(item.path.clone(), false, cx)
                }
            }
            After::Stay if self.closing => cx.request_close(),
            After::Stay => {}
        }
    }

    fn cancel_panel(&mut self, cx: &mut Cx<Self>) {
        self.begin(Activity::Idle, cx);
        if std::mem::take(&mut self.closing) {
            cx.cancel_deferred_close()
        }
    }

    pub(super) fn save_project(&mut self, save_as: bool, after: After, cx: &mut Cx<Self>) {
        if !save_as
            && let Some(d) = &self.doc
            && let (Some(path), Some(id)) = (&d.path, d.opened)
        {
            self.save(path.clone(), Some(id), after, cx)
        } else {
            self.panel(Operation::Save, after, cx)
        }
    }

    pub(super) fn panel(&mut self, operation: Operation, after: After, cx: &mut Cx<Self>) {
        let dir = self.doc.as_ref().and_then(|d| d.path.as_deref()?.parent().map(PathBuf::from)).or_else(olo_xdg::home_dir).unwrap_or_default();
        let name = || {
            let title = self.doc.as_ref().map(|d| d.scene.title.as_str()).unwrap_or_default().trim();
            let title = title.chars().filter(|c| !c.is_control() && *c != '/').take(64).collect::<String>();
            if title.is_empty() { tr!("Recording").to_owned() } else { title }
        };
        let selection_option = |panel: FilePanel| {
            if self.doc.as_ref().is_some_and(|d| !d.edit.selection().is_empty()) {
                panel.choices(vec![Choice { id: "selection".into(), label: tr!("Selection only").into(), value: "false".into(), options: vec![] }])
            } else {
                panel
            }
        };
        let (title, panel) = match operation {
            Operation::Save => (
                "Save Project As",
                FilePanel::save(dir, format!("{}.olorec", name())).check(|path, _| {
                    if ext(path) == project::EXT {
                        Verdict::Go
                    } else {
                        let mut file = path.file_name().unwrap_or_default().to_owned();
                        file.push(".olorec");
                        Verdict::RefuseAs(tr!("Use .olorec for a Sound Recorder project.").into(), file)
                    }
                }),
            ),
            Operation::Export => {
                let choice = Choice { id: "format".into(), label: tr!("Format").into(), value: "wav".into(), options: FORMATS.iter().map(|&s| (s.to_owned(), s.to_uppercase())).collect() };
                let extensions = FORMATS.iter().map(|&s| Extensions { option: s.to_owned(), extensions: vec![s.into()], added: true }).collect();
                let panel = selection_option(FilePanel::save(dir, format!("{}.wav", name())));
                ("Export Audio", panel.format(choice, extensions))
            }
            Operation::Open => ("Open Recording", FilePanel::open(dir).types(&[AUDIO, &[project::EXT]].concat())),
            Operation::Import => ("Add Audio Track", FilePanel::open(dir).types(AUDIO)),
            Operation::Transcribe => ("Choose a Whisper Model", selection_option(FilePanel::open(dir).types(&["bin", "ggml"]))),
            Operation::Library => ("Choose Recordings Folder", FilePanel::folder(dir)),
            _ => return,
        };
        self.begin(Activity::Dialog, cx);
        let owner = cx.doer();
        let shown = file_panel::show_here(cx, title, panel, move |answer| {
            owner.run(move |w, cx| {
                let PanelResult::Chosen(path) = answer.result else {
                    w.cancel_panel(cx);
                    return;
                };
                let selected = answer.choices.iter().any(|c| c.id == "selection" && c.value == "true");
                match operation {
                    Operation::Save => w.save(path, answer.replacing, after, cx),
                    Operation::Export => w.export_mix(path, answer.replacing, selected, cx),
                    Operation::Transcribe => w.transcribe(path, selected, cx),
                    Operation::Library => w.refresh_library(path, cx),
                    _ => w.open(path, operation == Operation::Import, cx),
                }
            });
        });
        if shown.is_none() {
            self.cancel_panel(cx)
        }
    }

    fn open(&mut self, path: PathBuf, import: bool, cx: &mut Cx<Self>) {
        let current = if import { self.doc.clone() } else { None };
        self.file_task(
            if import { Operation::Import } else { Operation::Open },
            cx,
            move |progress, stop| {
                if ext(&path) == project::EXT {
                    if import {
                        return Err(tr!("Choose an audio file to add as a track.").into());
                    }
                    return project::open(&path, progress);
                }
                let clip = decode(&path, progress, stop)?;
                match current {
                    Some(mut doc) => {
                        let title = display_basename(path.file_stem().unwrap_or_default());
                        doc.add(clip, title, Placement::Track)?;
                        Ok(doc)
                    }
                    None => Ok(Document::new(clip, Some(path))),
                }
            },
            |w, d, cx| w.loaded(d, cx),
        );
    }

    pub(super) fn loaded(&mut self, doc: Document, cx: &mut Cx<Self>) {
        self.inspector.sync(&doc, cx);
        self.doc = Some(doc);
        self.finish(After::Stay, cx);
    }

    fn save(&mut self, path: PathBuf, replacing: Option<Identity>, after: After, cx: &mut Cx<Self>) {
        let Some(doc) = self.doc.clone() else {
            self.cancel_panel(cx);
            return;
        };
        self.file_task(
            Operation::Save,
            cx,
            move |progress, stop| {
                let id = audio::publish(&path, replacing, stop, |output| project::write(&doc, output, progress))?;
                Ok((path, id))
            },
            move |w, (path, id), cx| {
                if let Some(d) = &mut w.doc {
                    d.saved = Some(d.version);
                    d.path = Some(path);
                    d.opened = Some(id);
                    d.restored_name = None;
                }
                w.finish(if w.closing { After::Close } else { after }, cx);
            },
        );
    }

    fn export_mix(&mut self, path: PathBuf, replacing: Option<Identity>, selection: bool, cx: &mut Cx<Self>) {
        let Some(d) = &self.doc else {
            self.cancel_panel(cx);
            return;
        };
        let mix = Mix::of(d);
        let span = if selection { d.target() } else { d.edit.frames.clone() };
        self.file_task(Operation::Export, cx, move |progress, stop| export(&mix, span, &path, replacing, progress, stop), |w, (), cx| w.finish(After::Stay, cx));
    }

    pub(super) fn restore_clip(&mut self, saved: Value, cx: &mut Cx<Self>) {
        self.file_task(Operation::Restore, cx, move |progress, _| project::restore(&saved, progress), |w, doc, cx| w.loaded(doc, cx));
    }

    pub(super) fn resume_waveform(&mut self, cx: &mut Cx<Self>) {
        let Some(mut doc) = self.doc.clone().filter(|_| self.idle()) else { return };
        self.file_task(
            Operation::Restore,
            cx,
            move |progress, _| {
                for asset in doc.assets.iter_mut().filter(|a| !a.waveform.ready()) {
                    let take = asset.take.clone();
                    let waveform = take.waveform(asset.waveform.frames, &mut *progress)?;
                    *asset = Arc::new(Clip { take, waveform });
                }
                Ok(doc)
            },
            |w, d, cx| w.loaded(d, cx),
        );
    }

    pub(super) fn refresh_library(&mut self, dir: PathBuf, cx: &mut Cx<Self>) {
        self.file_task(
            Operation::Library,
            cx,
            move |progress, _| scan(&dir, progress).map(|entries| (dir, entries)),
            |w, (dir, entries), cx| {
                w.inspector.folder = Some(dir);
                w.inspector.library = entries;
                w.inspector.list = olo_kit::widgets::ListModel::new(false);
                w.finish(After::Stay, cx);
            },
        );
    }

    pub(super) fn refresh_devices(&mut self, cx: &mut Cx<Self>) {
        self.file_task(
            Operation::Devices,
            cx,
            |progress, _| {
                let devices = capture::devices()?;
                progress(1, 1)?;
                Ok(devices)
            },
            |w, devices, cx| {
                if !devices.outputs.iter().any(|(_, id)| Some(id) == w.setup.headphones.as_ref()) {
                    w.setup.headphones = None;
                }
                w.devices = devices;
                w.finish(After::Stay, cx);
            },
        );
    }

    fn transcribe(&mut self, path: PathBuf, selection: bool, cx: &mut Cx<Self>) {
        let Some(d) = &self.doc else {
            self.cancel_panel(cx);
            return;
        };
        let mix = Mix::of(d);
        let span = if selection { d.target() } else { d.edit.frames.clone() };
        self.file_task(
            Operation::Transcribe,
            cx,
            move |progress, stop| speech::transcribe(&mix, span, &path, stop, progress),
            |w, words, cx| {
                if let Some(d) = &mut w.doc
                    && *d.scene.words != words
                    && !d.change(tr!("Transcribe"), move |scene, _| scene.words = Arc::new(words))
                {
                    w.cancel_panel(cx);
                    w.error = Some(tr!("The transcript is too long for this project.").into());
                    return;
                }
                w.inspector.words = olo_kit::widgets::ListModel::new(false);
                if let Some(d) = &w.doc {
                    w.inspector.sync(d, cx);
                }
                w.finish(After::Stay, cx);
            },
        );
    }

    pub(super) fn process(&mut self, operation: &str, cx: &mut Cx<Self>) {
        let Some(mut d) = self.doc.clone() else { return };
        let mix = Mix::isolated(&d);
        let span = d.target();
        if span.is_empty() {
            return;
        }
        let floor = self.inspector.floor;
        let silence = self.inspector.silence;
        let command = operation.to_string();
        self.file_task(
            Operation::Process,
            cx,
            move |progress, _| {
                match command.as_str() {
                    "join" => d.add(mix.join(span, progress)?, String::new(), Placement::Join)?,
                    "normalize" => {
                        let db = mix.normalization(span, progress)?;
                        if db.abs() > 0.0001 && !d.effect(tr!("Normalize"), Some(Effect::Gain(db))) {
                            return Err(tr!("This selection cannot take another effect.").into());
                        }
                    }
                    "silence" => {
                        let cuts = mix.silences(span, floor, silence, progress)?;
                        if cuts.is_empty() {
                            return Err(tr!("No quiet section matches these settings.").into());
                        }
                        let mut scene = (*d.scene).clone();
                        for cut in cuts.into_iter().rev() {
                            scene.tracks[d.track].splice(cut.clone(), vec![], 0);
                            if scene.tracks.len() == 1 {
                                scene.move_cues(cut, 0)
                            }
                        }
                        if !d.commit(tr!("Remove silence"), scene, d.track, d.edit.selection()) {
                            return Err(tr!("Select a shorter section to remove silence.").into());
                        }
                    }
                    _ => return Err(String::new()),
                }
                Ok(d)
            },
            |w, d, cx| w.loaded(d, cx),
        );
    }

    pub(super) fn copy(&mut self, cut: bool, cx: &mut Cx<Self>) {
        let Some(d) = &self.doc else { return };
        let mix = Mix::isolated(d);
        let range = d.edit.selection();
        if range.is_empty() {
            return;
        }
        self.file_task(
            Operation::Copy,
            cx,
            move |progress, _| {
                let mut bytes = vec![];
                copy_bytes(&mix, range, &mut bytes, CLIP_LIMIT, progress)?;
                Ok(bytes)
            },
            move |_w, bytes, cx| {
                let owner = cx.doer();
                clipboard::write_then(ClipboardItem::new_data("audio/wav", bytes), move |accepted| {
                    owner.run(move |w, cx| {
                        if accepted
                            && cut
                            && let Activity::File { stop, .. } = &w.activity
                            && !stop.load(Ordering::Acquire)
                            && let Some(doc) = &mut w.doc
                        {
                            doc.edit("cut");
                        }
                        w.finish(After::Stay, cx);
                        if !accepted {
                            w.error = Some(tr!("The clipboard did not accept the recording.").into());
                        }
                    });
                });
            },
        );
    }

    pub(super) fn paste(&mut self, cx: &mut Cx<Self>) {
        let stop = Arc::new(AtomicBool::new(false));
        self.begin(Activity::File { operation: Operation::Paste, stop: stop.clone(), progress: None }, cx);
        let owner = cx.doer();
        clipboard::paste_bounded_first(
            |types| ["audio/wav", "audio/x-wav", "audio/wave"].into_iter().filter(|mime| types.iter().any(|t| t == *mime)).map(|mime| (mime, CLIP_LIMIT)).collect(),
            |_, transfer| transfer.ok(),
            move |bytes| {
                owner.run(move |w, cx| {
                    if stop.load(Ordering::Acquire) {
                        w.cancel_panel(cx);
                        return;
                    }
                    let Some(bytes) = bytes else {
                        w.cancel_panel(cx);
                        w.error = Some(tr!("Copy a WAV recording first.").into());
                        return;
                    };
                    let current = w.doc.clone();
                    w.file_task(
                        Operation::Paste,
                        cx,
                        move |progress, _| {
                            let clip = Clip::read(bytes.as_slice(), progress)?;
                            match current {
                                Some(mut d) => {
                                    d.add(clip, String::new(), Placement::Paste)?;
                                    Ok(d)
                                }
                                None => Ok(Document::new(clip, None)),
                            }
                        },
                        |w, d, cx| w.loaded(d, cx),
                    );
                });
            },
        );
    }

    pub(super) fn file_task<T: Send + 'static>(
        &mut self,
        operation: Operation,
        cx: &mut Cx<Self>,
        task: impl FnOnce(&mut dyn FnMut(usize, usize) -> Result<()>, &AtomicBool) -> Result<T> + Send + 'static,
        finish: impl FnOnce(&mut Self, T, &mut Cx<Self>) + Send + 'static,
    ) {
        let stop = Arc::new(AtomicBool::new(false));
        self.begin(Activity::File { operation, stop: stop.clone(), progress: None }, cx);
        let owner = cx.doer();
        pool::run(move || {
            let mut last = Instant::now();
            let result = task(
                &mut |done, total| {
                    if stop.load(Ordering::Acquire) {
                        return Err(String::new());
                    }
                    if last.elapsed() >= Duration::from_millis(100) {
                        last = Instant::now();
                        owner.run(move |w, cx| {
                            if let Activity::File { progress, .. } = &mut w.activity {
                                *progress = Some(done as f32 / total.max(1) as f32);
                                cx.invalidate();
                            }
                        });
                    }
                    Ok(())
                },
                &stop,
            );
            owner.run(move |w, cx| match result {
                // Stop can reach the window after the worker's final check.
                // Honor it for pending edits and reads. A published file
                // needs its new identity, and a reload owns the only take.
                Ok(value) if !stop.load(Ordering::Acquire) || matches!(operation, Operation::Save | Operation::Export) || operation == Operation::Restore && w.recovering.is_some() => {
                    finish(w, value, cx)
                }
                _ if matches!(operation, Operation::Open | Operation::Library | Operation::Devices) && w.closing => {
                    w.begin(Activity::Idle, cx);
                    cx.request_close();
                }
                Ok(_) => w.cancel_panel(cx),
                Err(why) => {
                    w.cancel_panel(cx);
                    w.error = (!why.is_empty() && !stop.load(Ordering::Acquire)).then_some(why);
                }
            });
        })
        .detach();
    }
}
