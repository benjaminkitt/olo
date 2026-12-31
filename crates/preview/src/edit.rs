//! Basic picture editing for the Viewer and Quick Look: rotate, flip,
//! crop and resize, undoable, then saved in the picture's own format (or
//! another with Save As). The full-resolution picture lives on a worker
//! thread; each change goes to it as the whole list of steps (applied
//! from the last result when they extend it), and the result comes back
//! as an image for [`Preview::show_edited`](crate::Preview::show_edited),
//! so a big resize never holds up a frame.

use std::{
    ffi::OsString,
    io,
    os::unix::fs::MetadataExt as _,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, mpsc},
};

use image::{DynamicImage, ImageFormat, imageops::FilterType};
use olo_kit_base::files::{
    Identity,
    entry::{self, Calls, Entry, Held, Refused},
};

use crate::load::{self, Image};

/// One editing step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Op {
    RotateLeft,
    RotateRight,
    FlipHorizontal,
    FlipVertical,
    /// In the picture's pixels as it was before this step.
    Crop {
        x: u32,
        y: u32,
        w: u32,
        h: u32,
    },
    Resize {
        w: u32,
        h: u32,
    },
}

impl Op {
    /// What a step of it is called (Edit ▸ Undo *Rotate Left*).
    pub fn name(&self) -> &'static str {
        match self {
            Op::RotateLeft => "Rotate Left",
            Op::RotateRight => "Rotate Right",
            Op::FlipHorizontal => "Flip Horizontal",
            Op::FlipVertical => "Flip Vertical",
            Op::Crop { .. } => "Crop",
            Op::Resize { .. } => "Resize",
        }
    }
}

impl Op {
    pub fn apply(&self, img: &DynamicImage) -> DynamicImage {
        match *self {
            Op::RotateLeft => img.rotate270(),
            Op::RotateRight => img.rotate90(),
            Op::FlipHorizontal => img.fliph(),
            Op::FlipVertical => img.flipv(),
            Op::Crop { x, y, w, h } => img.crop_imm(x, y, w.max(1), h.max(1)),
            Op::Resize { w, h } => img.resize_exact(w.max(1), h.max(1), FilterType::Lanczos3),
        }
    }

    /// The size after this step, from `(w, h)`.
    pub fn size(&self, (w, h): (u32, u32)) -> (u32, u32) {
        match *self {
            Op::RotateLeft | Op::RotateRight => (h, w),
            Op::FlipHorizontal | Op::FlipVertical => (w, h),
            Op::Crop { w, h, .. } | Op::Resize { w, h } => (w.max(1), h.max(1)),
        }
    }
}

/// Formats a picture can be saved in: (extension, format).
pub const SAVE_FORMATS: &[(&str, ImageFormat)] = &[
    ("png", ImageFormat::Png),
    ("jpg", ImageFormat::Jpeg),
    ("jpeg", ImageFormat::Jpeg),
    ("webp", ImageFormat::WebP),
    ("bmp", ImageFormat::Bmp),
    ("tif", ImageFormat::Tiff),
    ("tiff", ImageFormat::Tiff),
    ("gif", ImageFormat::Gif),
];

/// The format a path's extension saves as, if we can write it.
pub fn save_format(path: &Path) -> Option<ImageFormat> {
    let ext = path.extension()?.to_string_lossy().to_lowercase();
    SAVE_FORMATS.iter().find(|(e, _)| *e == ext).map(|(_, f)| *f)
}

/// Whether a file is a picture that can be edited (decoded at full
/// resolution as pixels; drawings like SVG are not).
pub fn editable(path: &Path) -> bool {
    let ext = path.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
    !matches!(ext.as_str(), "svg" | "svgz" | "pdf" | "") && crate::Item::stat(path).is_some_and(|i| i.kind == olo_kit_base::files::Kind::Image)
}

/// What the worker sends back.
#[derive(Debug)]
pub enum EditEvent {
    /// The picture after the steps so far, ready to show.
    Shown {
        image: Image,
        /// The edited dimensions in pixels, before rounding to display coordinates.
        pixels: [u32; 2],
        full: [f32; 2],
        note: String,
        steps: usize,
        /// The file the steps are made on, as it was read: what a save
        /// that may write only over that file checks (`Put::OverOnly`).
        source: Option<Identity>,
    },
    Saved {
        id: u64,
        /// Where it was written: a new file's name as it came to be.
        to: PathBuf,
        ops: Vec<Op>,
        /// The file written.
        identity: Option<Identity>,
    },
    SaveFailed {
        id: u64,
        from: PathBuf,
        to: PathBuf,
        reason: String,
        /// Why, as the system or the check said it.
        why: SaveWhy,
    },
    Failed(String),
}

/// How a save puts its file under its name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Put {
    /// Over whatever is there (Save, and Save As once its panel asked).
    Over,
    /// Over the file read or last written, `.0`, and nothing else: a name
    /// that holds another file fails ([`SaveWhy::Changed`]), and one that
    /// holds nothing is made new, never over anything.
    OverOnly(Identity),
    /// [`Put::OverOnly`] the file the worker read, or last wrote at that
    /// name: for a window that hasn't heard yet what that was.
    OverRead,
    /// Replace this file at its own name. Refuse a missing file or a
    /// link, even one that leads to the same file.
    OverLeaf(Identity),
    /// Replace the link itself only while both it and the file read through it match.
    OverLink { link: Identity, file: Identity },
    /// A new file, never over anything. A name taken tries the next of
    /// `base`'s by Tracker's rule (“NAME 2.png”) after the one asked for,
    /// never a lower one and never one in `promised` (the names promised
    /// to the question's rows, this one's own among them).
    New { base: PathBuf, promised: Arc<[PathBuf]> },
}

/// Why a save wrote nothing.
#[derive(Debug)]
pub enum SaveWhy {
    /// What the system said of a file or a folder.
    Io(PathBuf, io::Error),
    /// The name holds another file than the one read or last written.
    Changed,
    /// The folder can make no new file without the risk of replacing one.
    NoSafeWay,
    /// Stopped before the file was put under its name: nothing changed.
    Stopped,
    /// What was to be written couldn't be made (the picture in the format
    /// asked for, the PDF from its edits).
    Unmade(String),
    /// Another file came under the name as the save put its own there,
    /// and the undo left a file under the hidden name `displaced`
    /// ([`Refused::Unfinished`]). `back`: the other file is under the name
    /// again, and what is left is a file from the save. Otherwise what is
    /// left is the file that was there, and the save's file is under the
    /// name. `elsewhere`: the folder it is in, when a link at the name led
    /// out of the folder asked for.
    Unfinished { displaced: OsString, back: bool, elsewhere: Option<PathBuf> },
}

impl std::fmt::Display for SaveWhy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SaveWhy::Io(_, e) => write!(f, "{e}"),
            SaveWhy::Changed => f.write_str("it changed outside this window"),
            SaveWhy::NoSafeWay => f.write_str("no new file can be made there without the risk of replacing another"),
            SaveWhy::Stopped => f.write_str("stopped"),
            SaveWhy::Unmade(words) => f.write_str(words),
            SaveWhy::Unfinished { .. } => f.write_str("it changed while it was being saved"),
        }
    }
}

/// Whether a save is to stop before its file goes under its name.
pub type Stop = Box<dyn Fn() -> bool + Send>;

type Report = Box<dyn Fn(EditEvent) + Send>;

enum Message {
    Job(Job),
    Revisit(PathBuf, Option<(Leaf, Identity)>, Report),
}

enum Write {
    Document(Put),
    Turn,
}

enum Job {
    Show(Vec<Op>),
    Save { id: u64, ops: Vec<Op>, from: PathBuf, to: PathBuf, write: Write, stop: Option<Stop> },
    Copy(Vec<Op>, CopyReply),
}

#[derive(Debug)]
pub enum CopyError {
    Picture(String),
    WorkerGone,
}

type CopyResult = Result<Vec<u8>, CopyError>;
type Notify = Box<dyn FnOnce(Option<CopyResult>) + Send>;
type Request = (mpsc::Sender<Message>, Vec<Op>, Notify);

/// Even if the decoder exits with the job still in its inbox, answer
/// the window and give the next editor its turn.
struct CopyReply {
    copies: Arc<Copies>,
    done: Option<Notify>,
}

impl CopyReply {
    fn send(mut self, result: CopyResult) {
        self.done.take().unwrap()(Some(result));
    }
}

impl Drop for CopyReply {
    fn drop(&mut self) {
        if let Some(done) = self.done.take() {
            done(Some(Err(CopyError::WorkerGone)));
        }
        let mut state = self.copies.state.lock().unwrap();
        if let Some(next) = state.next.take() {
            drop(state);
            self.copies.start(next);
        } else {
            state.working = false;
        }
    }
}

/// One clipboard for all the windows. While an editor is making a PNG,
/// keep only the newest request. Each request owns a route back to its
/// window even if Next File has since replaced the editor.
#[derive(Default)]
pub struct Copies {
    state: Mutex<CopyState>,
}

#[derive(Default)]
struct CopyState {
    latest: u64,
    working: bool,
    next: Option<Request>,
}

impl Copies {
    /// A later copy (including text) takes precedence, even if the
    /// earlier PNG is already in the window's inbox.
    pub fn current(&self, id: u64) -> bool {
        self.state.lock().unwrap().latest == id
    }

    pub fn supersede(&self) {
        let mut state = self.state.lock().unwrap();
        state.latest += 1;
        let skipped = state.next.take();
        drop(state);
        if let Some((_, _, reply)) = skipped {
            reply(None);
        }
    }

    /// Snapshot the applied steps. The callback runs on the picture
    /// worker. A request replaced before it starts gets None on the
    /// calling thread so its window can stop spinning.
    pub fn copy(self: &Arc<Self>, editor: &Editor, done: impl FnOnce(u64, Option<CopyResult>) + Send + 'static) -> u64 {
        let mut state = self.state.lock().unwrap();
        state.latest += 1;
        let id = state.latest;
        let request: Request = (editor.to.clone(), editor.ops.clone(), Box::new(move |result| done(id, result)));
        if state.working {
            let skipped = state.next.replace(request);
            drop(state);
            if let Some((_, _, reply)) = skipped {
                reply(None);
            }
        } else {
            state.working = true;
            drop(state);
            self.start(request);
        }
        id
    }

    fn start(self: &Arc<Self>, (to, steps, done): Request) {
        let reply = CopyReply { copies: self.clone(), done: Some(done) };
        let _ = to.send(Message::Job(Job::Copy(steps, reply)));
    }
}

/// The editing state of one picture.
pub struct Editor {
    pub path: PathBuf,
    ops: Vec<Op>,
    undone: Vec<Op>,
    /// The steps as last saved (or none, as opened).
    saved: Vec<Op>,
    /// The picture's size before any step.
    pub original: (u32, u32),
    to: mpsc::Sender<Message>,
    /// Steps sent and not yet shown.
    pub busy: bool,
    pub saving: bool,
    next_save: u64,
}

/// The directory entry Quick Look saw before loading a picture. A turn
/// replaces this entry even when the preview read through a link.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Leaf {
    File(Identity),
    Link(Identity),
}

impl Leaf {
    pub fn at(path: &Path) -> io::Result<Self> {
        let meta = std::fs::symlink_metadata(path)?;
        let id = Identity::of(&meta);
        Ok(if meta.is_symlink() { Self::Link(id) } else { Self::File(id) })
    }
}

impl Editor {
    /// Edit the picture at `path` (`size` as shown); `send` gets the
    /// worker's events on its thread.
    pub fn new(path: PathBuf, size: (u32, u32), send: impl Fn(EditEvent) + Send + 'static) -> Editor {
        Editor::of_shown(path, size, None, send)
    }

    /// [`Editor::new`] for the picture a window shows, read from the file
    /// `shown` (its identity, as the window read it): the edits are made
    /// on that file only. Another file at the name by the time the editor
    /// reads it is never edited or saved over: its showing fails, and its
    /// saves fail ([`SaveWhy::Changed`]).
    pub fn of_shown(path: PathBuf, size: (u32, u32), shown: Option<Identity>, send: impl Fn(EditEvent) + Send + 'static) -> Editor {
        Self::start(path, size, shown, None, send)
    }

    /// Check both the name a turn will replace and the file shown.
    pub fn of_entry(path: PathBuf, size: (u32, u32), shown: Identity, leaf: Leaf, send: impl Fn(EditEvent) + Send + 'static) -> Editor {
        Self::start(path, size, Some(shown), Some(leaf), send)
    }

    fn start(path: PathBuf, size: (u32, u32), shown: Option<Identity>, leaf: Option<Leaf>, send: impl Fn(EditEvent) + Send + 'static) -> Editor {
        let (to, from) = mpsc::channel();
        let p = path.clone();
        std::thread::Builder::new().name("image-edit".into()).spawn(move || work(p, shown, leaf, from, Box::new(send))).ok();
        Editor { path, ops: Vec::new(), undone: Vec::new(), saved: Vec::new(), original: size, to, busy: false, saving: false, next_save: 0 }
    }

    /// Resume editing the picture at this name if it is still the file
    /// the worker read or saved. Earlier jobs keep their own recipient.
    /// If the window saw an entry outside the known sequence of turns,
    /// only a save still in flight can account for it.
    pub fn revisit(&mut self, check: Option<(Leaf, Identity)>, send: impl Fn(EditEvent) + Send + 'static) {
        let _ = self.to.send(Message::Revisit(self.path.clone(), check, Box::new(send)));
    }

    pub fn ops(&self) -> &[Op] {
        &self.ops
    }

    /// The size the picture has now.
    pub fn size(&self) -> (u32, u32) {
        self.ops.iter().fold(self.original, |s, op| op.size(s))
    }

    pub fn dirty(&self) -> bool {
        self.ops != self.saved
    }

    pub fn can_undo(&self) -> bool {
        !self.ops.is_empty()
    }

    /// What Undo and Redo would take back, by name (Edit ▸ Undo Crop).
    pub fn undo_name(&self) -> Option<&'static str> {
        self.ops.last().map(Op::name)
    }

    pub fn redo_name(&self) -> Option<&'static str> {
        self.undone.last().map(Op::name)
    }

    pub fn can_redo(&self) -> bool {
        !self.undone.is_empty()
    }

    pub fn push(&mut self, op: Op) {
        // A crop of everything, or a resize to the same size, does nothing.
        let size = self.size();
        match op {
            Op::Crop { x: 0, y: 0, w, h } | Op::Resize { w, h } if (w, h) == size => return,
            _ => {}
        }
        self.ops.push(op);
        self.undone.clear();
        self.show();
    }

    pub fn undo(&mut self) {
        if let Some(op) = self.ops.pop() {
            self.undone.push(op);
            self.show();
        }
    }

    pub fn redo(&mut self) {
        if let Some(op) = self.undone.pop() {
            self.ops.push(op);
            self.show();
        }
    }

    /// Back to the picture as it was last saved.
    pub fn revert(&mut self) {
        if self.dirty() {
            self.undone.clear();
            self.ops.clone_from(&self.saved);
            self.show();
        }
    }

    fn show(&mut self) {
        self.busy = true;
        let _ = self.to.send(Message::Job(Job::Show(self.ops.clone())));
    }

    /// Write the picture to `path` (its format from the extension).
    pub fn save(&mut self, path: PathBuf) -> Result<u64, String> {
        self.save_snapshot(self.path.clone(), path, self.ops.clone())
    }

    /// Write the captured steps, naming the document that owns the save.
    pub fn save_snapshot(&mut self, from: PathBuf, to: PathBuf, ops: Vec<Op>) -> Result<u64, String> {
        self.save_put(from, to, ops, Put::Over, None)
    }

    /// [`Editor::save_snapshot`], put under its name as `put` says, and
    /// stopped before that if `stop` says so.
    pub fn save_put(&mut self, from: PathBuf, to: PathBuf, ops: Vec<Op>, put: Put, stop: Option<Stop>) -> Result<u64, String> {
        self.queue_save(from, to, ops, Write::Document(put), stop)
    }

    /// Quick Look turns the entry it showed. Save As can choose any name,
    /// including an earlier name of the same document.
    pub fn save_turn(&mut self, stop: Option<Stop>) -> Result<u64, String> {
        self.queue_save(self.path.clone(), self.path.clone(), self.ops.clone(), Write::Turn, stop)
    }

    fn queue_save(&mut self, from: PathBuf, to: PathBuf, ops: Vec<Op>, write: Write, stop: Option<Stop>) -> Result<u64, String> {
        let id = self.next_save;
        self.to.send(Message::Job(Job::Save { id, ops, from, to, write, stop })).map_err(|e| e.to_string())?;
        self.next_save += 1;
        self.saving = true;
        Ok(id)
    }

    /// The worker reports `event`: keep up.
    pub fn handle(&mut self, event: &EditEvent) {
        match event {
            EditEvent::Shown { steps, .. } => {
                if *steps == self.ops.len() {
                    self.busy = false;
                }
            }
            EditEvent::Saved { id, ops, .. } => {
                self.saving = id + 1 != self.next_save;
                self.saved.clone_from(ops);
            }
            EditEvent::SaveFailed { id, .. } => {
                self.saving = id + 1 != self.next_save;
            }
            EditEvent::Failed(_) => {
                self.busy = false;
            }
        }
    }
}

fn work(mut path: PathBuf, shown: Option<Identity>, leaf: Option<Leaf>, from: mpsc::Receiver<Message>, mut send: Report) {
    // The original pixels and the file last read or saved at this name.
    let mut source: Option<(DynamicImage, Identity, Option<Identity>)> = None;
    let mut revisited = false;
    // The last result and the steps that made it.
    let mut last: Option<(Vec<Op>, DynamicImage)> = None;
    let mut pending = None;
    while let Some(message) = pending.take().or_else(|| from.recv().ok()) {
        let mut job = match message {
            Message::Revisit(at, check, next) => {
                path = at;
                send = next;
                revisited = true;
                // Another program can replace the picture before Saved
                // reaches Quick Look. Discard the old pixels if it did.
                if let Some((_, id, _)) = &source
                    && (check.is_some_and(|seen| seen != (Leaf::File(*id), *id)) || Identity::at(&path).ok().flatten() != Some(*id))
                {
                    source = None;
                    last = None;
                }
                continue;
            }
            Message::Job(job) => job,
        };
        // Only consecutive views can replace one another.
        while let Job::Show(_) = job {
            match from.try_recv() {
                Ok(Message::Job(next @ Job::Show(_))) => job = next,
                Ok(kept) => {
                    pending = Some(kept);
                    break;
                }
                Err(_) => break,
            }
        }
        if source.is_none() {
            // The queued steps belong to the earlier picture. They
            // cannot be replayed on a replacement.
            let loaded = if revisited { Err(SaveWhy::Changed) } else { read(&path, shown, leaf) };
            match loaded {
                Ok(picture) => source = Some(picture),
                Err(why) => {
                    match job {
                        Job::Copy(_, reply) => reply.send(Err(CopyError::Picture(why.to_string()))),
                        Job::Save { id, from, to, .. } => send(EditEvent::SaveFailed { id, from, to, reason: why.to_string(), why }),
                        Job::Show(_) if matches!(why, SaveWhy::Changed) => {
                            let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                            send(EditEvent::Failed(olo_kit_base::tr!("“{}” changed outside this window.", name)));
                        }
                        Job::Show(_) => send(EditEvent::Failed(format!("This picture can't be edited ({why})."))),
                    }
                    continue;
                }
            }
        }
        let (src, source_id, link) = source.as_mut().expect("loaded");
        let ops = match &job {
            Job::Show(ops) | Job::Save { ops, .. } | Job::Copy(ops, _) => ops,
        };
        // Copy can usually borrow the last view or the original.
        let img: &DynamicImage = if ops.is_empty() {
            src
        } else {
            if last.as_ref().is_none_or(|(done, _)| done != ops) {
                let (from, steps) = match &last {
                    Some((done, img)) if ops.starts_with(done) => (img, &ops[done.len()..]),
                    _ => (&*src, ops.as_slice()),
                };
                let img = steps[1..].iter().fold(steps[0].apply(from), |i, op| op.apply(&i));
                last = Some((ops.clone(), img));
            }
            &last.as_ref().unwrap().1
        };
        match job {
            Job::Show(ops) => {
                let (w, h) = (img.width(), img.height());
                let max = load::MAX_ZOOMABLE;
                let shown = if w.max(h) > max { img.resize(max, max, FilterType::Triangle).into_rgba8() } else { img.to_rgba8() };
                let image = load::color_image(shown);
                send(EditEvent::Shown { image, pixels: [w, h], full: [w as f32, h as f32], note: format!("Edited image, {w} × {h}"), steps: ops.len(), source: Some(*source_id) });
            }
            Job::Copy(_, reply) => {
                // PNG takes no floating point. Use the same eight bits per channel as the preview.
                let mut png = Vec::new();
                let result = DynamicImage::ImageRgba8(img.to_rgba8()).write_to(&mut std::io::Cursor::new(&mut png), ImageFormat::Png);
                reply.send(result.map(|()| png).map_err(|e| CopyError::Picture(e.to_string())));
            }
            Job::Save { id, ops, from, to, write, stop } => {
                let put = match write {
                    Write::Document(Put::OverRead) => Put::OverOnly(*source_id),
                    Write::Document(put) => put,
                    Write::Turn => match *link {
                        Some(link) => Put::OverLink { link, file: *source_id },
                        None => Put::OverLeaf(*source_id),
                    },
                };
                match publish(img, &to, &put, stop.as_deref()) {
                    Ok((at, identity)) => {
                        // (What is at the name now is this window's.)
                        if at == path {
                            *source_id = identity;
                            if !matches!(put, Put::OverOnly(_)) {
                                *link = None;
                            }
                        }
                        send(EditEvent::Saved { id, to: at, ops, identity: Some(identity) })
                    }
                    Err(why) => send(EditEvent::SaveFailed { id, from, to, reason: why.to_string(), why }),
                }
            }
        }
    }
}

/// The picture at `path`, and what the file was as it was read, through
/// the one descriptor. A turn replaces a link at the final name, so
/// remember the link too. Refuse a different file from the one shown.
fn read(path: &Path, shown: Option<Identity>, expected: Option<Leaf>) -> Result<(DynamicImage, Identity, Option<Identity>), SaveWhy> {
    let at = |e: io::Error| SaveWhy::Io(path.to_path_buf(), e);
    let leaf = Leaf::at(path).map_err(at)?;
    if expected.is_some_and(|expected| expected != leaf) {
        return Err(SaveWhy::Changed);
    }
    let link = match leaf {
        Leaf::Link(id) => Some(id),
        Leaf::File(_) => None,
    };
    let entry = Entry::open_to_read(path).map_err(at)?.ok_or_else(|| at(io::ErrorKind::NotFound.into()))?;
    let file = entry.read_file().map_err(at)?;
    let identity = Identity::of(&file.metadata().map_err(at)?);
    if shown.is_some_and(|shown| shown != identity) || matches!(leaf, Leaf::File(id) if id != identity) {
        return Err(SaveWhy::Changed);
    }
    let (img, _) = olo_images::open_file(&file, path).map_err(SaveWhy::Unmade)?;
    Ok((img, identity, link))
}

/// Encode `img` for `path`'s format and write it atomically.
pub fn write(img: &DynamicImage, path: &Path) -> Result<(), String> {
    publish(img, path, &Put::Over, None).map(|_| ()).map_err(|why| why.to_string())
}

/// `img` encoded for `to`'s format and put under its name
/// ([`publish_bytes`]).
fn publish(img: &DynamicImage, to: &Path, put: &Put, stop: Option<&(dyn Fn() -> bool + Send)>) -> Result<(PathBuf, Identity), SaveWhy> {
    let data = encode(img, to).map_err(SaveWhy::Unmade)?;
    publish_bytes(&data, to, put, stop)
}

/// `data` written whole and synced as a draft beside `to`, under a
/// hidden name of its own (`entry::Entry::draft`), then put under its
/// name as `put` says: where it went and what was written. `stop` is
/// asked once more before the draft is put. A draft stopped or not put
/// is removed, and nothing else is: no name a person or another program
/// can see is written into or removed. A put over keeps the permissions
/// of the file there (a link's file's, for a link replaced), and a save
/// that can't read or give them fails; a new file takes none of another
/// file's. [`Put::OverRead`] is [`Put::Over`] here: the
/// caller says what it read. [`Put::OverOnly`] follows a link at the name
/// to the file it checks. [`Put::OverLeaf`] refuses a link there.
/// Where it went is `to` itself for a put over (the document is still
/// known by the path it was asked as, through a link or not), and the
/// name it was given for a new file.
pub fn publish_bytes(data: &[u8], to: &Path, put: &Put, stop: Option<&(dyn Fn() -> bool + Send)>) -> Result<(PathBuf, Identity), SaveWhy> {
    publish_with(data, to, put, stop, &entry::System)
}

/// [`publish_bytes`] through `calls`: the system's, or a test's that lets
/// another program act before a step.
pub fn publish_with(data: &[u8], to: &Path, put: &Put, stop: Option<&(dyn Fn() -> bool + Send)>, calls: &dyn Calls) -> Result<(PathBuf, Identity), SaveWhy> {
    publish_draft(&mut |draft| draft.write(data).map(|()| true), to, put, stop, calls)
}

/// [`publish_bytes`] of the file `from`, newly opened, as it is and however large: none of it
/// is kept in memory. Only the file `shown`, where that is known, and only whole: one that is
/// another, or is written while it is copied, is [`SaveWhy::Changed`].
pub fn publish_file(from: &mut std::fs::File, shown: Option<Identity>, to: &Path, put: &Put) -> Result<(PathBuf, Identity), SaveWhy> {
    publish_file_with(from, shown, to, put, &entry::System)
}

/// [`publish_file`] through `calls`, as [`publish_with`].
fn publish_file_with(from: &mut std::fs::File, shown: Option<Identity>, to: &Path, put: &Put, calls: &dyn Calls) -> Result<(PathBuf, Identity), SaveWhy> {
    // (With when anything of it last changed, which no program can put back as it was: one
    // that rewrites part of it can leave its length and its time of writing alone.)
    let look = |from: &std::fs::File| from.metadata().map(|meta| (Identity::of(&meta), (meta.ctime(), meta.ctime_nsec())));
    let (was, changed) = look(from).map_err(|e| SaveWhy::Io(to.to_path_buf(), e))?;
    if shown.is_some_and(|shown| shown != was) {
        return Err(SaveWhy::Changed);
    }
    let mut fill = |draft: &mut entry::Draft<'_>| {
        let copied = io::copy(from, &mut draft.file())?;
        calls.before(entry::Step::Copied);
        Ok(copied == was.size && look(from)? == (was, changed))
    };
    publish_draft(&mut fill, to, put, None, calls)
}

/// [`publish_with`], the draft written by `fill`, which says whether it is whole: not where
/// what it is of changed meanwhile.
fn publish_draft(
    fill: &mut dyn FnMut(&mut entry::Draft<'_>) -> io::Result<bool>,
    to: &Path,
    put: &Put,
    stop: Option<&(dyn Fn() -> bool + Send)>,
    calls: &dyn Calls,
) -> Result<(PathBuf, Identity), SaveWhy> {
    let folder = to.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    let in_folder = |e: io::Error| SaveWhy::Io(folder.to_path_buf(), e);
    let Some(name) = to.file_name() else { return Err(in_folder(io::ErrorKind::InvalidInput.into())) };
    // A rotation checks the name itself from the first turn.
    let entry = match put {
        Put::OverOnly(_) => match Entry::open(to).map_err(in_folder)? {
            Some(entry) => entry,
            None => Entry::leaf(folder, name).map_err(in_folder)?,
        },
        Put::Over | Put::OverRead | Put::OverLeaf(_) | Put::OverLink { .. } | Put::New { .. } => Entry::leaf(folder, name).map_err(in_folder)?,
    };
    // (Whatever is at a new file's name is never its model.)
    let mode = match put {
        Put::New { .. } => None,
        _ => entry.mode().map_err(in_folder)?,
    };
    // (Never more open than the file it replaces, until it is given that
    // file's mode as it is sealed.)
    let mut draft = entry.draft(if mode.is_some() { 0o600 } else { 0o666 }).map_err(in_folder)?;
    if !fill(&mut draft).map_err(in_folder)? {
        return Err(SaveWhy::Changed);
    }
    let identity = draft.seal_with(mode, calls).map_err(in_folder)?;
    // (Dropped, the draft removes itself.)
    if stop.is_some_and(|stop| stop()) {
        return Err(SaveWhy::Stopped);
    }
    // (The document is still known by the path asked, a link at the name
    // or not: what was written through the link is reported as the link.)
    let at = to.to_path_buf();
    // (The folder an unfinished save left its file in, when a link at the
    // name led out of the one asked for.)
    let elsewhere = || (std::fs::canonicalize(folder).ok().as_deref() != Some(entry.folder())).then(|| entry.folder().to_path_buf());
    let refused = |r: Refused| match r {
        Refused::NoSafeNew | Refused::CantKeep => SaveWhy::NoSafeWay,
        Refused::Failed { error, .. } => SaveWhy::Io(at.clone(), error),
        Refused::Unfinished { displaced, back, .. } => SaveWhy::Unfinished { displaced, back, elsewhere: elsewhere() },
        Refused::Taken | Refused::SecondTaken | Refused::Changed { .. } => SaveWhy::Changed,
    };
    match put {
        Put::Over | Put::OverRead => entry.put_in_place(draft, calls).map(|_| (at.clone(), identity)).map_err(refused),
        Put::OverLink { link, file } => entry.replace_link(draft, link, file, calls).map(|_| (at.clone(), identity)).map_err(refused),
        Put::OverOnly(read) | Put::OverLeaf(read) => match entry.look().map_err(|e| SaveWhy::Io(at.clone(), e))? {
            Held::Nothing if matches!(put, Put::OverOnly(_)) => entry.put_new(draft, calls).map(|_| (at.clone(), identity)).map_err(refused),
            Held::File(there) if there == *read => entry.replace(draft, read, calls).map(|_| (at.clone(), identity)).map_err(refused),
            Held::Nothing | Held::File(_) | Held::Other => Err(SaveWhy::Changed),
        },
        Put::New { base, promised } => match entry.put_new_first(draft, new_names(to, base, promised), calls) {
            Ok(name) => Ok((entry.folder().join(name), identity)),
            Err(Refused::Taken) => Err(SaveWhy::Io(to.to_path_buf(), io::ErrorKind::AlreadyExists.into())),
            Err(r) => Err(refused(r)),
        },
    }
}

/// The names a new file tries, in turn: `to`, then the names by Tracker's
/// rule after it in `base`'s sequence (“NAME copy.png”, “NAME copy
/// 2.png” and on), never one in `promised` but its own.
pub fn new_names<'a>(to: &'a Path, base: &'a Path, promised: &'a [PathBuf]) -> impl Iterator<Item = OsString> + 'a {
    // (Bounded before the search: a name outside the sequence finds
    // nothing after it rather than looking for ever.)
    let numbered = olo_files::file::numbered(base).take(NAMES_TRIED);
    let after: Box<dyn Iterator<Item = PathBuf>> = if to == base { Box::new(numbered) } else { Box::new(numbered.skip_while(move |n| n != to).skip(1)) };
    std::iter::once(to.to_path_buf()).chain(after.filter(move |n| !promised.contains(n))).take(NAMES_TRIED).filter_map(|n| n.file_name().map(|n| n.to_os_string()))
}

/// How many names a new file tries before it gives up.
const NAMES_TRIED: usize = 1000;

/// `img` as `path`'s format writes it.
fn encode(img: &DynamicImage, path: &Path) -> Result<Vec<u8>, String> {
    let format = save_format(path).ok_or("Pictures can be saved as PNG, JPEG, WebP, BMP, TIFF or GIF.")?;
    let mut data = Vec::new();
    let mut cursor = std::io::Cursor::new(&mut data);
    let r = match format {
        ImageFormat::Jpeg => {
            let rgb = img.to_rgb8();
            image::codecs::jpeg::JpegEncoder::new_with_quality(&mut cursor, 92).encode_image(&rgb)
        }
        // These keep no alpha (BMP keeps it, but readers often don't).
        ImageFormat::Bmp => DynamicImage::ImageRgb8(img.to_rgb8()).write_to(&mut cursor, format),
        // WebP and GIF are written from 8-bit RGBA.
        ImageFormat::WebP | ImageFormat::Gif => DynamicImage::ImageRgba8(img.to_rgba8()).write_to(&mut cursor, format),
        _ => img.write_to(&mut cursor, format),
    };
    r.map_err(|e| e.to_string())?;
    Ok(data)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// How long a test waits for the picture worker before it calls it
    /// stuck: only a broken test waits this long.
    const HANG_GUARD: std::time::Duration = std::time::Duration::from_secs(75);

    fn picture(w: u32, h: u32) -> DynamicImage {
        DynamicImage::ImageRgba8(image::RgbaImage::from_fn(w, h, |x, y| image::Rgba([x as u8, y as u8, 0, 255])))
    }

    #[test]
    fn first_picture_save_keeps_a_replacement_after_encoding() {
        use std::fs;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("picture.png");
        let other = dir.path().join("other.png");
        picture(3, 2).save(&path).unwrap();
        picture(7, 4).save(&other).unwrap();
        let (tx, rx) = mpsc::channel();
        let mut editor = Editor::new(path.clone(), (3, 2), move |ev| tx.send(ev).unwrap());
        editor.push(Op::RotateRight);
        assert!(matches!(rx.recv_timeout(HANG_GUARD).unwrap(), EditEvent::Shown { .. }));
        let to = path.clone();
        let swap: Stop = Box::new(move || {
            fs::rename(&other, &to).unwrap();
            false
        });
        editor.save_turn(Some(swap)).unwrap();
        let saved = rx.recv_timeout(HANG_GUARD).unwrap();
        assert!(matches!(saved, EditEvent::SaveFailed { why: SaveWhy::Changed, .. }), "{saved:?}");
        assert_eq!(image::open(path).unwrap().to_rgba8(), picture(7, 4).to_rgba8());
    }

    #[test]
    fn first_picture_save_refuses_a_file_in_place_of_the_original_link() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("link.png");
        let target = dir.path().join("target.png");
        picture(3, 2).save(&target).unwrap();
        std::os::unix::fs::symlink(&target, &path).unwrap();
        let (tx, rx) = mpsc::channel();
        let mut editor = Editor::new(path.clone(), (3, 2), move |ev| tx.send(ev).unwrap());
        editor.push(Op::RotateRight);
        assert!(matches!(rx.recv_timeout(HANG_GUARD).unwrap(), EditEvent::Shown { .. }));
        std::fs::rename(&target, &path).unwrap();
        editor.save_turn(None).unwrap();
        let saved = rx.recv_timeout(HANG_GUARD).unwrap();
        assert!(matches!(saved, EditEvent::SaveFailed { why: SaveWhy::Changed, .. }), "{saved:?}");
        assert_eq!(image::open(path).unwrap().to_rgba8(), picture(3, 2).to_rgba8());
    }

    #[test]
    fn resumed_picture_save_keeps_a_file_swapped_in_after_encoding() {
        check_resumed_save(false);
    }

    #[test]
    fn resumed_picture_save_never_follows_a_new_link_to_the_file_it_wrote() {
        check_resumed_save(true);
    }

    fn check_resumed_save(new_link: bool) {
        use std::{fs, os::unix::fs::symlink};

        let dir = tempfile::tempdir().unwrap();
        let original = dir.path().join("original.png");
        let path = dir.path().join("alias.png");
        picture(3, 2).save(&original).unwrap();
        symlink(&original, &path).unwrap();
        let (tx, rx) = mpsc::channel();
        let first = tx.clone();
        let mut editor = Editor::new(path.clone(), (3, 2), move |ev| first.send(ev).unwrap());
        let next = || rx.recv_timeout(HANG_GUARD).expect("the picture worker did not answer");
        editor.push(Op::RotateRight);
        editor.save_turn(None).unwrap();
        assert!(matches!(next(), EditEvent::Shown { .. }));
        assert!(matches!(next(), EditEvent::Saved { .. }));
        // The first turn replaces the link itself.
        assert!(path.is_file() && !path.is_symlink());
        assert_eq!(image::open(&original).unwrap().to_rgba8(), picture(3, 2).to_rgba8());

        editor.revisit(None, move |ev| tx.send(ev).unwrap());
        editor.push(Op::RotateRight);
        assert!(matches!(next(), EditEvent::Shown { .. }));
        let other = dir.path().join("other.png");
        let stop: Option<Stop> = if new_link {
            fs::rename(&path, &other).unwrap();
            symlink(&other, &path).unwrap();
            None
        } else {
            picture(7, 4).save(&other).unwrap();
            let to = path.clone();
            Some(Box::new(move || {
                fs::rename(&other, &to).unwrap();
                false
            }))
        };
        editor.save_turn(stop).unwrap();
        let saved = next();
        assert!(matches!(saved, EditEvent::SaveFailed { why: SaveWhy::Changed, .. }), "{saved:?}");
        assert_eq!(path.is_symlink(), new_link);
        assert_eq!(image::image_dimensions(path).unwrap(), if new_link { (2, 3) } else { (7, 4) });
    }

    #[test]
    fn steps_and_sizes() {
        let img = picture(40, 20);
        let r = Op::RotateRight.apply(&img);
        assert_eq!((r.width(), r.height()), (20, 40));
        // Rotating right puts the old bottom-left at the top-left.
        assert_eq!(r.to_rgba8().get_pixel(0, 0).0, [0, 19, 0, 255]);
        let l = Op::RotateLeft.apply(&img);
        assert_eq!(l.to_rgba8().get_pixel(0, 0).0, [39, 0, 0, 255]);
        assert_eq!(Op::FlipHorizontal.apply(&img).to_rgba8().get_pixel(0, 0).0, [39, 0, 0, 255]);
        assert_eq!(Op::FlipVertical.apply(&img).to_rgba8().get_pixel(0, 0).0, [0, 19, 0, 255]);
        let c = Op::Crop { x: 10, y: 5, w: 8, h: 4 }.apply(&img);
        assert_eq!((c.width(), c.height(), c.to_rgba8().get_pixel(0, 0).0), (8, 4, [10, 5, 0, 255]));
        let s = Op::Resize { w: 10, h: 5 }.apply(&img);
        assert_eq!((s.width(), s.height()), (10, 5));
        let ops = [Op::RotateLeft, Op::Crop { x: 0, y: 0, w: 10, h: 30 }, Op::Resize { w: 5, h: 15 }];
        assert_eq!(ops.iter().fold((40, 20), |s, o| o.size(s)), (5, 15));
    }

    /// Copy includes unsaved steps, leaves the file alone and arrives
    /// even after Next File drops the editor.
    #[test]
    fn a_copy_is_the_picture_with_its_steps() {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(75);
        let scratch = tempfile::tempdir().unwrap();
        let path = scratch.path().join("a.png");
        picture(40, 20).save(&path).unwrap();
        let before = std::fs::read(&path).unwrap();
        let copies = Arc::new(Copies::default());
        let (to, from) = mpsc::channel();
        let mut e = Editor::new(path.clone(), (40, 20), |_| {});
        let copied = || {
            let png: Vec<u8> = from.recv_timeout(deadline.saturating_duration_since(std::time::Instant::now())).expect("picture copy hung");
            image::load_from_memory_with_format(&png, ImageFormat::Png).unwrap()
        };
        let first = to.clone();
        copies.copy(&e, move |_, result| first.send(result.unwrap().unwrap()).unwrap());
        assert_eq!(copied().to_rgba8(), picture(40, 20).to_rgba8());
        e.push(Op::RotateRight);
        e.push(Op::Crop { x: 0, y: 0, w: 10, h: 12 });
        copies.copy(&e, move |_, result| to.send(result.unwrap().unwrap()).unwrap());
        assert!(e.dirty());
        drop(e);
        let got = copied();
        assert_eq!((got.width(), got.height(), got.to_rgba8().get_pixel(0, 0).0), (10, 12, [0, 19, 0, 255]));
        assert_eq!(std::fs::read(path).unwrap(), before);
    }

    #[test]
    fn a_queued_copy_never_copies_a_replacement_for_the_picture_shown() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Shown.png");
        let other = dir.path().join("Replacement.png");
        picture(4, 2).save(&path).unwrap();
        picture(7, 5).save(&other).unwrap();
        let shown = Editor::of_shown(path.clone(), (4, 2), Identity::at(&path).unwrap(), |_| {});
        let first = Editor::new(other.clone(), (7, 5), |_| {});
        let copies = Arc::new(Copies::default());
        let (release, wait) = mpsc::channel();
        let (tx, rx) = mpsc::channel();
        copies.copy(&first, move |_, _| wait.recv_timeout(HANG_GUARD).expect("the first copy was never released"));
        copies.copy(&shown, move |_, result| tx.send(result).unwrap());
        std::fs::rename(other, path).unwrap();
        release.send(()).unwrap();
        let result = rx.recv_timeout(HANG_GUARD).expect("the queued copy never answered");
        assert!(matches!(result, Some(Err(CopyError::Picture(_)))), "the queued copy accepted another picture");
    }

    /// Hold a reply while a second window copies a floating point TIFF.
    /// Only the last request should reach the clipboard.
    #[test]
    fn a_newer_copy_wins_across_windows() {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(75);
        let left = move || deadline.saturating_duration_since(std::time::Instant::now());
        let scratch = tempfile::tempdir().unwrap();
        let path = scratch.path().join("a.tif");
        DynamicImage::ImageRgb32F(image::Rgb32FImage::from_pixel(4, 2, image::Rgb([1.0, 0.0, 0.0]))).save(&path).unwrap();
        let copies = Arc::new(Copies::default());
        let first = Editor::new(path.clone(), (4, 2), |_| {});
        let second = Editor::new(path, (4, 2), |_| {});
        let (release, wait) = mpsc::channel();
        let (to, from) = mpsc::channel();
        let old = copies.copy(&first, move |_, _| wait.recv_timeout(left()).expect("copy release hung"));
        let skip = to.clone();
        copies.copy(&first, move |id, result| {
            if result.is_some() {
                skip.send((id, Vec::new())).unwrap();
            }
        });
        let newest = copies.copy(&second, move |id, result| to.send((id, result.unwrap().unwrap())).unwrap());
        drop(second);
        release.send(()).unwrap();
        let (id, png) = from.recv_timeout(left()).expect("latest copy hung");
        assert_eq!(id, newest);
        assert!(copies.current(id) && !copies.current(old));
        let got = image::load_from_memory_with_format(&png, ImageFormat::Png).unwrap().to_rgba8();
        assert_eq!((got.width(), got.height(), got.get_pixel(0, 0).0), (4, 2, [255, 0, 0, 255]));
        copies.supersede();
        assert!(!copies.current(id));
    }

    #[test]
    fn a_lost_worker_releases_the_next_windows_copy() {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(75);
        let left = || deadline.saturating_duration_since(std::time::Instant::now());
        let scratch = tempfile::tempdir().unwrap();
        let path = scratch.path().join("a.png");
        picture(8, 6).save(&path).unwrap();
        let copies = Arc::new(Copies::default());
        let (tx, rx) = mpsc::channel();
        let mut first = Editor::new(path.clone(), (8, 6), |_| {});
        let lost;
        (first.to, lost) = mpsc::channel();
        let failed = tx.clone();
        copies.copy(&first, move |_, result| failed.send(result.unwrap()).unwrap());
        let second = Editor::new(path, (8, 6), |_| {});
        copies.copy(&second, move |_, result| tx.send(result.unwrap()).unwrap());
        drop(first);
        drop(second);
        drop(lost.recv_timeout(left()).expect("first copy hung"));
        assert!(matches!(rx.recv_timeout(left()).expect("missing failure"), Err(CopyError::WorkerGone)));
        let png = rx.recv_timeout(left()).expect("second copy hung").unwrap();
        assert_eq!(image::load_from_memory(&png).unwrap().to_rgba8(), picture(8, 6).to_rgba8());
    }

    /// A file written by its own program as a copy of it is made is no
    /// copy: the save fails as changed, what is at the name stays, and no
    /// draft is left beside it: also where it is as long as it was, and its
    /// time of writing was put back. (Faults: the file was looked at only
    /// before, so part of one version and part of the next was put at the
    /// name; and it was compared by what its program had put back.)
    #[test]
    fn a_file_written_while_it_is_copied_is_not_saved() {
        struct Writes<'a>(&'a Path, &'a [u8]);
        impl Calls for Writes<'_> {
            fn rename(&self, dir: std::os::fd::BorrowedFd, from: &std::ffi::OsStr, to: &std::ffi::OsStr, how: entry::How) -> io::Result<()> {
                entry::System.rename(dir, from, to, how)
            }
            fn link(&self, dir: std::os::fd::BorrowedFd, from: &std::ffi::OsStr, to: &std::ffi::OsStr) -> io::Result<()> {
                entry::System.link(dir, from, to)
            }
            fn unlink(&self, dir: std::os::fd::BorrowedFd, name: &std::ffi::OsStr) -> io::Result<()> {
                entry::System.unlink(dir, name)
            }
            fn before(&self, step: entry::Step) {
                if step == entry::Step::Copied {
                    let written = std::fs::metadata(self.0).unwrap().modified().unwrap();
                    std::fs::write(self.0, self.1).unwrap();
                    std::fs::File::options().write(true).open(self.0).unwrap().set_modified(written).unwrap();
                }
            }
        }
        for by_then in [&b"written again, and longer"[..], b"AS SHOWN"] {
            let scratch = tempfile::tempdir().unwrap();
            let (from, to) = (scratch.path().join("Harbour.pdf"), scratch.path().join("Pier.pdf"));
            std::fs::write(&from, b"as shown").unwrap();
            std::fs::write(&to, b"there before").unwrap();
            let shown = Identity::at(&from).unwrap();
            let saved = publish_file_with(&mut std::fs::File::open(&from).unwrap(), shown, &to, &Put::Over, &Writes(&from, by_then));
            assert!(matches!(saved, Err(SaveWhy::Changed)), "{saved:?}");
            assert_eq!(std::fs::read(&to).unwrap(), b"there before");
            let mut names: Vec<_> = std::fs::read_dir(scratch.path()).unwrap().map(|e| e.unwrap().file_name()).collect();
            names.sort();
            assert_eq!(names, ["Harbour.pdf", "Pier.pdf"], "a draft was left behind");
        }
    }

    /// Another program's file put at the name at the moment the save
    /// puts its own there stays, and the save fails as changed, with no
    /// draft left beside it. Before, the save looked at the name and then
    /// renamed its draft over whatever was there by then.
    #[test]
    fn a_file_put_at_the_name_as_a_save_publishes_is_kept() {
        struct Late<'a> {
            to: &'a Path,
            put: std::cell::Cell<bool>,
            at_rename: bool,
        }
        impl Late<'_> {
            fn replace(&self) {
                if !self.put.replace(true) {
                    let theirs = self.to.with_file_name("theirs");
                    std::fs::write(&theirs, b"another program's").unwrap();
                    std::fs::rename(&theirs, self.to).unwrap();
                }
            }
        }
        impl Calls for Late<'_> {
            fn rename(&self, dir: std::os::fd::BorrowedFd, from: &std::ffi::OsStr, to: &std::ffi::OsStr, how: entry::How) -> io::Result<()> {
                if self.at_rename {
                    self.replace();
                }
                entry::System.rename(dir, from, to, how)
            }
            fn link(&self, dir: std::os::fd::BorrowedFd, from: &std::ffi::OsStr, to: &std::ffi::OsStr) -> io::Result<()> {
                entry::System.link(dir, from, to)
            }
            fn unlink(&self, dir: std::os::fd::BorrowedFd, name: &std::ffi::OsStr) -> io::Result<()> {
                entry::System.unlink(dir, name)
            }
            fn before(&self, step: entry::Step) {
                if step == entry::Step::Put && !self.at_rename {
                    self.replace();
                }
            }
        }
        let scratch = tempfile::tempdir().unwrap();
        let to = scratch.path().join("Harbour.png");
        std::fs::write(&to, b"as read").unwrap();
        let read = Identity::at(&to).unwrap().unwrap();
        let late = Late { to: &to, put: Default::default(), at_rename: false };
        let saved = publish_with(b"edited", &to, &Put::OverOnly(read), None, &late);
        assert!(matches!(saved, Err(SaveWhy::Changed)), "{saved:?}");
        assert_eq!(std::fs::read(&to).unwrap(), b"another program's", "the other program's file was replaced");
        let names: Vec<_> = std::fs::read_dir(scratch.path()).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(names, ["Harbour.png"], "a draft was left behind");

        // A Quick Look turn replaces a link itself. Try both before the
        // last check and inside the rename, when only an exchange can tell.
        let target = scratch.path().join("Original.png");
        std::fs::write(&target, b"original").unwrap();
        let file = Identity::at(&target).unwrap().unwrap();
        for at_rename in [false, true] {
            std::fs::remove_file(&to).unwrap();
            std::os::unix::fs::symlink("Original.png", &to).unwrap();
            let link = Identity::of(&std::fs::symlink_metadata(&to).unwrap());
            let late = Late { to: &to, put: Default::default(), at_rename };
            let saved = publish_with(b"turned", &to, &Put::OverLink { link, file }, None, &late);
            assert!(matches!(saved, Err(SaveWhy::Changed)), "{saved:?}");
            assert_eq!(std::fs::read(&to).unwrap(), b"another program's");
            assert_eq!(std::fs::read(&target).unwrap(), b"original");
            assert_eq!(std::fs::read_dir(scratch.path()).unwrap().count(), 2, "a draft was left behind");
        }
    }

    /// The same, with the undo refused and the name a link into another
    /// folder: the other program's file is left under a hidden name there,
    /// and the save says which name and which folder. Before, it said only
    /// that the file changed.
    #[test]
    fn an_unfinished_save_says_where_it_left_the_file() {
        struct Stuck<'a> {
            to: &'a Path,
            put: std::cell::Cell<bool>,
            exchanges: std::cell::Cell<usize>,
        }
        impl Calls for Stuck<'_> {
            fn rename(&self, dir: std::os::fd::BorrowedFd, from: &std::ffi::OsStr, to: &std::ffi::OsStr, how: entry::How) -> io::Result<()> {
                // (The put goes through; the undo is refused.)
                if how == entry::How::Exchange && self.exchanges.replace(self.exchanges.get() + 1) > 0 {
                    return Err(io::Error::from_raw_os_error(libc::EIO));
                }
                entry::System.rename(dir, from, to, how)
            }
            fn link(&self, dir: std::os::fd::BorrowedFd, from: &std::ffi::OsStr, to: &std::ffi::OsStr) -> io::Result<()> {
                entry::System.link(dir, from, to)
            }
            fn unlink(&self, dir: std::os::fd::BorrowedFd, name: &std::ffi::OsStr) -> io::Result<()> {
                entry::System.unlink(dir, name)
            }
            fn before(&self, step: entry::Step) {
                if step == entry::Step::Put && !self.put.replace(true) {
                    let theirs = self.to.with_file_name("theirs");
                    std::fs::write(&theirs, b"another program's").unwrap();
                    std::fs::rename(&theirs, self.to).unwrap();
                }
            }
        }
        let scratch = tempfile::tempdir().unwrap();
        let (work, shared) = (scratch.path().join("Work"), scratch.path().join("Shared"));
        std::fs::create_dir(&work).unwrap();
        std::fs::create_dir(&shared).unwrap();
        let real = shared.join("Harbour.png");
        std::fs::write(&real, b"as read").unwrap();
        let to = work.join("Harbour.png");
        std::os::unix::fs::symlink(&real, &to).unwrap();
        let read = Identity::at(&real).unwrap().unwrap();
        let stuck = Stuck { to: &real, put: Default::default(), exchanges: Default::default() };
        let saved = publish_with(b"edited", &to, &Put::OverOnly(read), None, &stuck);
        let Err(SaveWhy::Unfinished { displaced, back: false, elsewhere }) = saved else { panic!("the undo left part-way wasn't said: {saved:?}") };
        assert_eq!(elsewhere, Some(shared.canonicalize().unwrap()), "the folder the file was left in wasn't said");
        assert_eq!(std::fs::read(shared.join(&displaced)).unwrap(), b"another program's", "the hidden name said isn't the other program's file");
        assert_eq!(std::fs::read(&real).unwrap(), b"edited");
    }

    /// A save over whatever is at the name (Save, and Save As once its
    /// panel asked) replaces a link there with the file and leaves the file
    /// it led to as it was, as Viewer's saves did before they were made
    /// safe. A save over the file read follows the link to that file.
    /// Before, every save followed the link and wrote over its file.
    #[test]
    fn an_unchecked_save_replaces_a_link_and_never_its_target() {
        let scratch = tempfile::tempdir().unwrap();
        let dir = scratch.path();
        let photo = dir.join("photo.jpg");
        std::fs::write(&photo, b"the photo").unwrap();
        let alias = dir.join("alias.png");
        std::os::unix::fs::symlink(&photo, &alias).unwrap();
        publish_bytes(b"edited", &alias, &Put::Over, None).unwrap();
        assert_eq!(std::fs::read(&photo).unwrap(), b"the photo", "the file the link led to was written over");
        assert!(std::fs::symlink_metadata(&alias).unwrap().is_file(), "the link is still at the name");
        assert_eq!(std::fs::read(&alias).unwrap(), b"edited");
        let read = Identity::at(&photo).unwrap().unwrap();
        let checked = dir.join("checked.png");
        std::os::unix::fs::symlink(&photo, &checked).unwrap();
        let (at, _) = publish_bytes(b"edited again", &checked, &Put::OverOnly(read), None).unwrap();
        assert_eq!(std::fs::read(&photo).unwrap(), b"edited again", "a checked save didn't reach the file it read");
        assert!(std::fs::symlink_metadata(&checked).unwrap().file_type().is_symlink(), "a checked save replaced the link");
        // (Its window keeps the link's path: its name, folder and type.)
        assert_eq!(at, checked, "a checked save through a link said it saved the file the link leads to");
    }

    /// A save over a link to a file kept from others (`0600`) keeps it so:
    /// the file that replaces the link has that mode, its draft is never
    /// more open meanwhile, and a mode that can't be given fails the save
    /// with nothing changed. Before, the copy was `0644` (the mode was read
    /// off the link), and a mode refused was only logged.
    #[test]
    fn a_save_keeps_a_restricted_files_permissions_through_a_link() {
        use std::os::unix::fs::PermissionsExt as _;
        struct Modes {
            refuse: bool,
            /// The draft's mode as it was about to be given one.
            was: std::cell::Cell<Option<u32>>,
        }
        impl Calls for Modes {
            fn rename(&self, dir: std::os::fd::BorrowedFd, from: &std::ffi::OsStr, to: &std::ffi::OsStr, how: entry::How) -> io::Result<()> {
                entry::System.rename(dir, from, to, how)
            }
            fn link(&self, dir: std::os::fd::BorrowedFd, from: &std::ffi::OsStr, to: &std::ffi::OsStr) -> io::Result<()> {
                entry::System.link(dir, from, to)
            }
            fn unlink(&self, dir: std::os::fd::BorrowedFd, name: &std::ffi::OsStr) -> io::Result<()> {
                entry::System.unlink(dir, name)
            }
            fn chmod(&self, file: &std::fs::File, mode: u32) -> io::Result<()> {
                self.was.set(Some(file.metadata()?.permissions().mode() & 0o7777));
                if self.refuse {
                    return Err(io::Error::from_raw_os_error(libc::EPERM));
                }
                entry::System.chmod(file, mode)
            }
        }
        let scratch = tempfile::tempdir().unwrap();
        let dir = scratch.path();
        let object = dir.join("object");
        std::fs::write(&object, b"%PDF as read").unwrap();
        std::fs::set_permissions(&object, std::fs::Permissions::from_mode(0o600)).unwrap();
        let mode = |p: &Path| std::fs::symlink_metadata(p).unwrap().permissions().mode() & 0o7777;
        let notes = dir.join("Notes.pdf");
        std::os::unix::fs::symlink(&object, &notes).unwrap();
        let given = Modes { refuse: false, was: Default::default() };
        publish_with(b"%PDF edited", &notes, &Put::Over, None, &given).unwrap();
        assert!(std::fs::symlink_metadata(&notes).unwrap().is_file(), "the link is still at the name");
        assert_eq!(mode(&notes), 0o600, "the file that replaced the link is open to others");
        assert_eq!(given.was.get().map(|m| m & 0o077), Some(0), "the draft was open to others before it was given the file's mode");
        assert_eq!((std::fs::read(&object).unwrap(), mode(&object)), (b"%PDF as read".to_vec(), 0o600), "the file the link led to changed");
        // (Its mode refused: the save fails, and the link and its file stay.)
        let report = dir.join("Report.pdf");
        std::os::unix::fs::symlink(&object, &report).unwrap();
        let refused = Modes { refuse: true, was: Default::default() };
        let saved = publish_with(b"%PDF edited", &report, &Put::Over, None, &refused);
        assert!(matches!(saved, Err(SaveWhy::Io(..))), "a save whose mode was refused went through: {saved:?}");
        assert!(std::fs::symlink_metadata(&report).unwrap().file_type().is_symlink(), "a save whose mode was refused replaced the link");
        assert_eq!(std::fs::read(&object).unwrap(), b"%PDF as read");
        let mut names: Vec<_> = std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name()).collect();
        names.sort();
        assert_eq!(names, ["Notes.pdf", "Report.pdf", "object"], "a draft was left behind");
    }

    /// A picture kept from others (`0600`) stays so when the picture
    /// worker saves it rotated, by Save (put over its name) or by Save All
    /// in place through a link to it (put over the file read), and the
    /// link stays a link. Before, the worker never kept a file's
    /// permissions, and the rotated picture was open to others (`0644`).
    #[test]
    fn a_rotated_picture_keeps_its_files_permissions() {
        use std::os::unix::fs::PermissionsExt as _;
        let scratch = tempfile::tempdir().unwrap();
        let path = scratch.path().join("turns.png");
        picture(30, 10).save(&path).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let alias = scratch.path().join("alias.png");
        std::os::unix::fs::symlink(&path, &alias).unwrap();
        for (how, at, put) in [("Save", &path, Put::Over), ("Save All, through a link", &alias, Put::OverRead)] {
            let (tx, rx) = mpsc::channel();
            let mut editor = Editor::new(at.clone(), image::image_dimensions(at).unwrap(), move |event| {
                let _ = tx.send(event);
            });
            editor.push(Op::RotateRight);
            editor.save_put(at.clone(), at.clone(), editor.ops().to_vec(), put, None).unwrap();
            loop {
                let event = rx.recv_timeout(HANG_GUARD).expect("the picture worker never answered");
                editor.handle(&event);
                match event {
                    EditEvent::Saved { .. } => break,
                    EditEvent::SaveFailed { reason, .. } => panic!("{how}: {reason}"),
                    EditEvent::Failed(why) => panic!("{how}: {why}"),
                    EditEvent::Shown { .. } => {}
                }
            }
            assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o7777, 0o600, "{how}: the rotated picture is open to others");
        }
        assert!(std::fs::symlink_metadata(&alias).unwrap().file_type().is_symlink(), "Save All replaced the link");
        assert_eq!(image::image_dimensions(&path).unwrap(), (30, 10), "a rotation wasn't saved");
    }

    /// A save over a link to a file in a folder this account can't look in
    /// fails, and the link stays: the file's permissions can't be read, so
    /// the file that would replace the link can't be given them. Before,
    /// they were taken as none, and a file open to others (`0644`) replaced
    /// the link.
    #[test]
    fn a_save_through_a_link_it_cant_look_through_fails() {
        use std::os::unix::fs::PermissionsExt as _;
        /// A folder shut to everyone, opened again when the test ends so
        /// its scratch can go.
        struct Shut<'a>(&'a Path);
        impl Drop for Shut<'_> {
            fn drop(&mut self) {
                let _ = std::fs::set_permissions(self.0, std::fs::Permissions::from_mode(0o755));
            }
        }
        let scratch = tempfile::tempdir().unwrap();
        let (open, shut) = (scratch.path().join("A"), scratch.path().join("C"));
        std::fs::create_dir(&open).unwrap();
        std::fs::create_dir(&shut).unwrap();
        std::fs::write(shut.join("Notes.pdf"), b"%PDF private").unwrap();
        std::fs::set_permissions(shut.join("Notes.pdf"), std::fs::Permissions::from_mode(0o600)).unwrap();
        let notes = open.join("Notes.pdf");
        std::os::unix::fs::symlink(shut.join("Notes.pdf"), &notes).unwrap();
        std::fs::set_permissions(&shut, std::fs::Permissions::from_mode(0o000)).unwrap();
        let _shut = Shut(&shut);
        if std::fs::metadata(&notes).is_ok() {
            eprintln!("not run: this account looks in folders shut to it (root)");
            return;
        }
        let saved = publish_bytes(b"%PDF edited", &notes, &Put::Over, None);
        assert!(matches!(&saved, Err(SaveWhy::Io(_, e)) if e.kind() == io::ErrorKind::PermissionDenied), "a save that couldn't read the file's mode went through: {saved:?}");
        assert!(std::fs::symlink_metadata(&notes).unwrap().file_type().is_symlink(), "the link was replaced");
        let names: Vec<_> = std::fs::read_dir(&open).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(names, ["Notes.pdf"], "a draft was left behind");
    }

    /// A picture or a PDF saved into a folder moved away meanwhile, with
    /// another made under its path, goes into neither, put over or new:
    /// the save fails as the folder not found, and its draft goes. Before,
    /// it went into the folder moved away and was reported in the new one.
    #[test]
    fn a_save_into_a_folder_moved_away_publishes_nothing() {
        struct Moves<'a> {
            out: &'a Path,
            moved: &'a Path,
        }
        impl Calls for Moves<'_> {
            fn rename(&self, dir: std::os::fd::BorrowedFd, from: &std::ffi::OsStr, to: &std::ffi::OsStr, how: entry::How) -> io::Result<()> {
                entry::System.rename(dir, from, to, how)
            }
            fn link(&self, dir: std::os::fd::BorrowedFd, from: &std::ffi::OsStr, to: &std::ffi::OsStr) -> io::Result<()> {
                entry::System.link(dir, from, to)
            }
            fn unlink(&self, dir: std::os::fd::BorrowedFd, name: &std::ffi::OsStr) -> io::Result<()> {
                entry::System.unlink(dir, name)
            }
            fn before(&self, step: entry::Step) {
                if step == entry::Step::Put && !self.moved.exists() {
                    std::fs::rename(self.out, self.moved).unwrap();
                    std::fs::create_dir(self.out).unwrap();
                }
            }
        }
        let names = |dir: &Path| -> Vec<std::ffi::OsString> { std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name()).collect() };
        for put in ["over", "over only", "new"] {
            let scratch = tempfile::tempdir().unwrap();
            let (out, moved) = (scratch.path().join("out"), scratch.path().join("moved"));
            std::fs::create_dir(&out).unwrap();
            let file = out.join("Notes.pdf");
            std::fs::write(&file, b"%PDF as read").unwrap();
            let (to, how) = match put {
                "over" => (file.clone(), Put::Over),
                "over only" => (file.clone(), Put::OverOnly(Identity::at(&file).unwrap().unwrap())),
                _ => (out.join("Notes copy.pdf"), Put::New { base: file.clone(), promised: Arc::from([out.join("Notes copy.pdf")]) }),
            };
            let saved = publish_with(b"%PDF edited", &to, &how, None, &Moves { out: &out, moved: &moved });
            assert!(matches!(&saved, Err(SaveWhy::Io(_, e)) if e.kind() == io::ErrorKind::NotFound), "{put}: {saved:?}");
            assert_eq!(names(&moved), ["Notes.pdf"], "{put}: the save left a file in the folder moved away");
            assert_eq!(std::fs::read(moved.join("Notes.pdf")).unwrap(), b"%PDF as read", "{put}");
            assert!(names(&out).is_empty(), "{put}: the save went into the folder made under the old path");
        }
    }

    #[test]
    fn saves_each_format() {
        let scratch = tempfile::tempdir().unwrap();
        let dir = scratch.path();
        let img = picture(12, 7);
        for ext in ["png", "jpg", "webp", "bmp", "tiff", "gif"] {
            let p = dir.join(format!("x.{ext}"));
            write(&img, &p).unwrap();
            let back = image::open(&p).unwrap();
            assert_eq!((back.width(), back.height()), (12, 7), "{ext}");
        }
        assert!(write(&img, &dir.join("x.heic")).is_err());
        assert!(std::fs::read_dir(dir).unwrap().flatten().all(|e| !e.file_name().to_string_lossy().ends_with(".saving")));
    }

    #[test]
    fn editor_keeps_edits_made_during_save() {
        let (tx, rx) = mpsc::channel();
        let scratch = tempfile::tempdir().unwrap();
        let path = scratch.path().join("turns.png");
        picture(30, 10).save(&path).unwrap();
        let mut editor = Editor::new(path.clone(), (30, 10), move |event| {
            let _ = tx.send(event);
        });
        editor.push(Op::RotateRight);
        editor.save(path.clone()).unwrap();
        editor.push(Op::RotateRight);

        let receive_save = |editor: &mut Editor| {
            let deadline = std::time::Instant::now() + HANG_GUARD;
            loop {
                let event = rx.recv_timeout(deadline.saturating_duration_since(std::time::Instant::now())).expect("picture save completion");
                editor.handle(&event);
                if matches!(event, EditEvent::Saved { .. }) {
                    break;
                }
            }
        };
        receive_save(&mut editor);
        assert_eq!(image::image_dimensions(&path).unwrap(), (10, 30));
        assert!(editor.dirty(), "the second rotation hasn't been written");
        editor.save(path.clone()).unwrap();
        receive_save(&mut editor);
        assert_eq!(image::image_dimensions(&path).unwrap(), (30, 10));
        assert!(!editor.dirty());
    }

    #[test]
    fn editor_undo_and_dirty() {
        let (tx, rx) = mpsc::channel();
        let scratch = tempfile::tempdir().unwrap();
        let dir = scratch.path();
        let path = dir.join("p.png");
        picture(30, 10).save(&path).unwrap();
        let mut e = Editor::new(path.clone(), (30, 10), move |ev| tx.send(ev).unwrap());
        assert!(!e.dirty());
        e.push(Op::RotateRight);
        e.push(Op::Crop { x: 0, y: 0, w: 10, h: 30 });
        assert_eq!(e.ops().len(), 1, "a crop of everything does nothing");
        assert_eq!(e.size(), (10, 30));
        let shown = loop {
            let ev = rx.recv_timeout(HANG_GUARD).unwrap();
            e.handle(&ev);
            if let EditEvent::Shown { full, .. } = ev {
                break full;
            }
        };
        assert_eq!(shown, [10.0, 30.0]);
        assert!(e.dirty() && !e.busy);
        e.undo();
        assert!(!e.dirty() && e.can_redo());
        e.redo();
        e.save(path.clone()).unwrap();
        loop {
            let ev = rx.recv_timeout(HANG_GUARD).unwrap();
            e.handle(&ev);
            if matches!(ev, EditEvent::Saved { .. }) {
                break;
            }
        }
        assert!(!e.dirty());
        assert_eq!(image::image_dimensions(&path).unwrap(), (10, 30));
        // A step saved straight away (Quick Look's rotate) is still shown.
        e.push(Op::RotateLeft);
        e.save(path.clone()).unwrap();
        let mut got = (false, false);
        while got != (true, true) {
            let ev = rx.recv_timeout(HANG_GUARD).unwrap();
            e.handle(&ev);
            match ev {
                EditEvent::Shown { full, .. } => got.0 = full == [30.0, 10.0],
                EditEvent::Saved { .. } => got.1 = true,
                EditEvent::SaveFailed { reason, .. } => panic!("{reason}"),
                EditEvent::Failed(why) => panic!("{why}"),
            }
        }
        assert!(!e.busy && !e.saving && !e.dirty());
        assert_eq!(image::image_dimensions(&path).unwrap(), (30, 10));
    }
}
