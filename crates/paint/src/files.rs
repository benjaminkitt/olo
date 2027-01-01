//! Ask about unsaved work before replacing the canvas. A flat image is an
//! import. Only a layered file can become the target of a later Save.

use std::path::PathBuf;

use olo_kit::{
    Cx,
    file_panel::{self, Choice, Extensions, FilePanel, PanelResult},
    files::{Identity, display_basename},
    widgets::{Leaving, Unsaved, ask_to_save},
    words,
};

use super::{Document, Message, Outcome, Reply, Workspace, bitmap, format};

#[derive(Clone, Copy)]
pub(super) enum After {
    Stay,
    New(usize, usize),
    Open,
    Close,
}

#[derive(Clone, Copy)]
pub(super) enum Purpose {
    Open,
    Save(After),
    Export,
    LoadPalette,
    SavePalette,
}

impl Workspace {
    pub(super) fn name(&self) -> String {
        self.path.as_ref().and_then(|p| p.file_name()).map(display_basename).unwrap_or_else(|| words::tr("Untitled").to_owned())
    }

    pub(super) fn confirm(&mut self, next: After, cx: &mut Cx<Self>) {
        if !self.dirty() {
            self.proceed(next, cx);
            return;
        }
        self.modal = true;
        let reason = if matches!(next, After::Close) { Leaving::Closing } else { Leaving::MovingOn };
        let answer = cx.listener(move |v, choice: &Option<Unsaved>, cx| {
            v.modal = false;
            match choice {
                Some(Unsaved::DontSave) => v.proceed(next, cx),
                Some(Unsaved::Save) => v.save(next, cx),
                None => v.cancel_close(cx),
            }
            cx.invalidate();
        });
        if ask_to_save(cx, "Paint", &self.name(), reason, answer).is_none() {
            self.modal = false;
            self.cancel_close(cx);
        }
        cx.invalidate();
    }

    pub(super) fn cancel_close(&mut self, cx: &mut Cx<Self>) {
        if std::mem::take(&mut self.deferred) {
            cx.cancel_deferred_close();
        }
    }

    pub(super) fn proceed(&mut self, next: After, cx: &mut Cx<Self>) {
        match next {
            After::Stay => {}
            After::New(w, h) => self.install(Document::new(w, h), None, None, false),
            After::Open => self.panel(Purpose::Open, cx),
            After::Close => {
                self.close_ready = true;
                cx.request_close();
            }
        }
    }

    pub(super) fn panel(&mut self, purpose: Purpose, cx: &mut Cx<Self>) {
        let path = self.path.clone();
        self.work("Opening file panel…", cx, move |stop| {
            let dir = path.as_ref().and_then(|p| p.parent()).map(PathBuf::from).or_else(|| std::env::var_os("HOME").map(PathBuf::from)).unwrap_or_else(|| PathBuf::from("/"));
            let panel = match purpose {
                Purpose::LoadPalette => FilePanel::open(dir).types(&["gpl"]),
                Purpose::SavePalette => FilePanel::save(dir, "Palette.gpl").types(&["gpl"]),
                Purpose::Open => FilePanel::open(dir).types(&["olopaint", "png", "jpg", "jpeg", "gif", "webp", "tif", "tiff", "bmp"]),
                Purpose::Save(_) | Purpose::Export => {
                    let mut name = path.as_ref().and_then(|p| p.file_name()).map(PathBuf::from).unwrap_or_else(|| PathBuf::from(words::tr("Untitled")));
                    let formats: &[(&str, &str, &[&str])] = if matches!(purpose, Purpose::Export) { format::FORMATS } else { &[("olopaint", "Paint", &["olopaint"])] };
                    let ext = formats[0].0;
                    let options = formats.iter().map(|&(id, name, _)| (id.into(), name.into())).collect();
                    let choice = Choice { id: "format".into(), label: words::tr("Format:").to_owned(), options, value: ext.into() };
                    let extensions = formats.iter().map(|&(id, _, names)| Extensions { option: id.into(), extensions: names.iter().map(|&s| s.into()).collect(), added: true }).collect();
                    let types = formats.iter().flat_map(|f| f.2).copied().collect::<Vec<_>>();
                    name.set_extension(ext);
                    FilePanel::save(dir, name).types(&types).format(choice, extensions)
                }
            };
            bitmap::check(stop)?;
            Ok(Outcome::Ready(purpose, Box::new(panel)))
        });
    }

    pub(super) fn show_panel(&mut self, purpose: Purpose, panel: FilePanel, cx: &mut Cx<Self>) {
        let title = match purpose {
            Purpose::Open => "Open",
            Purpose::LoadPalette => "Open Palette",
            Purpose::SavePalette => "Save Palette",
            Purpose::Save(_) => "Save As",
            Purpose::Export => "Export Image",
        };
        let messenger = cx.messenger();
        self.modal = true;
        if file_panel::show_here(cx, title, panel, move |answer| {
            messenger.send(Message(Reply::Chosen(purpose, Box::new(answer))));
        })
        .is_none()
        {
            self.modal = false;
            self.cancel_close(cx);
        }
    }

    /// The host supplies a single file from Tracker to a fresh window.
    pub fn open_files(&mut self, files: Vec<PathBuf>, cx: &mut Cx<Self>) {
        if let [path] = files.as_slice()
            && path.is_absolute()
            && self.ready()
            && !self.dirty()
            && self.path.is_none()
        {
            self.load(path.clone(), cx);
        }
    }

    fn load(&mut self, path: PathBuf, cx: &mut Cx<Self>) {
        self.work("Opening…", cx, move |stop| {
            let (doc, id) = format::open(&path, stop)?;
            doc.prepare_tiles(stop)?;
            Ok(Outcome::Loaded(doc, path, id))
        });
    }

    pub(super) fn chosen(&mut self, purpose: Purpose, answer: file_panel::Answer, cx: &mut Cx<Self>) {
        let PanelResult::Chosen(path) = answer.result else {
            self.cancel_close(cx);
            return;
        };
        match purpose {
            Purpose::Open => self.load(path, cx),
            Purpose::LoadPalette => self.work("Opening…", cx, move |stop| Ok(Outcome::Palette(super::Palette::load(&path, stop)?))),
            Purpose::SavePalette => {
                let palette = self.palette.clone();
                let expected = answer.replacing;
                self.work("Saving…", cx, move |stop| {
                    palette.save(&path, expected, stop)?;
                    Ok(Outcome::Exported)
                });
            }
            Purpose::Export if self.identity.is_some() && self.identity == answer.replacing => {
                self.error("Choose a different file for the image. This file holds your painting’s layers.", cx);
            }
            _ => self.write(path, answer.replacing, purpose, cx),
        }
    }

    pub(super) fn save(&mut self, after: After, cx: &mut Cx<Self>) {
        if let (Some(path), Some(id)) = (&self.path, self.identity)
            && path.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("olopaint"))
        {
            self.write(path.clone(), Some(id), Purpose::Save(after), cx);
        } else {
            self.panel(Purpose::Save(after), cx);
        }
    }

    fn write(&mut self, path: PathBuf, expected: Option<Identity>, purpose: Purpose, cx: &mut Cx<Self>) {
        let doc = self.doc.clone();
        let export = matches!(purpose, Purpose::Export);
        self.work(if export { "Exporting…" } else { "Saving…" }, cx, move |stop| {
            let id = format::write(&doc, &path, expected, export, stop)?;
            Ok(match purpose {
                Purpose::Save(after) => Outcome::Saved(path, id, after),
                _ => Outcome::Exported,
            })
        });
    }
}
