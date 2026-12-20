//! Basic picture editing for the Viewer and Quick Look: rotate, flip,
//! crop and resize, undoable, then saved in the picture's own format (or
//! another with Save As). The full-resolution picture lives on a worker
//! thread; each change goes to it as the whole list of steps (applied
//! from the last result when they extend it), and the result comes back
//! as an image for [`Preview::show_edited`](crate::Preview::show_edited),
//! so a big resize never holds up a frame.

use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex, mpsc},
};

use image::{DynamicImage, ImageFormat, imageops::FilterType};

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
        full: [f32; 2],
        note: String,
        steps: usize,
    },
    Saved {
        id: u64,
        to: PathBuf,
        ops: Vec<Op>,
    },
    SaveFailed {
        id: u64,
        from: PathBuf,
        to: PathBuf,
        reason: String,
    },
    Failed(String),
}

enum Job {
    Show(Vec<Op>),
    Save { id: u64, ops: Vec<Op>, from: PathBuf, to: PathBuf },
    Copy(Vec<Op>, CopyReply),
}

#[derive(Debug)]
pub enum CopyError {
    Picture(String),
    WorkerGone,
}

type CopyResult = Result<Vec<u8>, CopyError>;
type Notify = Box<dyn FnOnce(Option<CopyResult>) + Send>;
type Request = (mpsc::Sender<Job>, Vec<Op>, Notify);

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
        let _ = to.send(Job::Copy(steps, reply));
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
    to: mpsc::Sender<Job>,
    /// Steps sent and not yet shown.
    pub busy: bool,
    pub saving: bool,
    next_save: u64,
}

impl Editor {
    /// Edit the picture at `path` (`size` as shown); `send` gets the
    /// worker's events on its thread.
    pub fn new(path: PathBuf, size: (u32, u32), send: impl Fn(EditEvent) + Send + 'static) -> Editor {
        let (to, from) = mpsc::channel();
        let p = path.clone();
        std::thread::Builder::new().name("image-edit".into()).spawn(move || work(p, from, send)).ok();
        Editor { path, ops: Vec::new(), undone: Vec::new(), saved: Vec::new(), original: size, to, busy: false, saving: false, next_save: 0 }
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
        let _ = self.to.send(Job::Show(self.ops.clone()));
    }

    /// Write the picture to `path` (its format from the extension).
    pub fn save(&mut self, path: PathBuf) -> Result<u64, String> {
        self.save_snapshot(self.path.clone(), path, self.ops.clone())
    }

    /// Write the captured steps, naming the document that owns the save.
    pub fn save_snapshot(&mut self, from: PathBuf, to: PathBuf, ops: Vec<Op>) -> Result<u64, String> {
        let id = self.next_save;
        self.to.send(Job::Save { id, ops, from, to }).map_err(|e| e.to_string())?;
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

fn work(path: PathBuf, from: mpsc::Receiver<Job>, send: impl Fn(EditEvent)) {
    let mut source: Option<DynamicImage> = None;
    // The last result and the steps that made it.
    let mut last: Option<(Vec<Op>, DynamicImage)> = None;
    // A save or copy that came in while views were being skipped.
    let mut pending: Option<Job> = None;
    while let Some(mut job) = pending.take().or_else(|| from.recv().ok()) {
        // Only the newest view matters; keep each save and copy (in order,
        // after the view asked for before them).
        while let Job::Show(_) = job {
            match from.try_recv() {
                Ok(kept @ (Job::Save { .. } | Job::Copy(..))) => {
                    pending = Some(kept);
                    break;
                }
                Ok(next) => job = next,
                Err(_) => break,
            }
        }
        if source.is_none() {
            match load::open_regular_file(&path).and_then(|(file, _)| olo_images::open_file(&file, &path)) {
                Ok((img, _)) => source = Some(img),
                Err(e) => {
                    match job {
                        Job::Copy(_, reply) => reply.send(Err(CopyError::Picture(e))),
                        Job::Save { id, from, to, .. } => send(EditEvent::SaveFailed { id, from, to, reason: e }),
                        Job::Show(_) => send(EditEvent::Failed(format!("This picture can't be edited ({e})."))),
                    }
                    continue;
                }
            }
        }
        let src = source.as_ref().expect("loaded");
        let ops = match &job {
            Job::Show(ops) | Job::Save { ops, .. } | Job::Copy(ops, _) => ops,
        };
        // Copy can usually borrow the last view or the original.
        let img = if ops.is_empty() {
            src
        } else {
            if last.as_ref().is_none_or(|(done, _)| done != ops) {
                let (from, steps) = match &last {
                    Some((done, img)) if ops.starts_with(done) => (img, &ops[done.len()..]),
                    _ => (src, ops.as_slice()),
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
                send(EditEvent::Shown { image, full: [w as f32, h as f32], note: format!("Edited image, {w} × {h}"), steps: ops.len() });
            }
            Job::Copy(_, reply) => {
                // PNG takes no floating point. Use the same eight bits per channel as the preview.
                let mut png = Vec::new();
                let result = DynamicImage::ImageRgba8(img.to_rgba8()).write_to(&mut std::io::Cursor::new(&mut png), ImageFormat::Png);
                reply.send(result.map(|()| png).map_err(|e| CopyError::Picture(e.to_string())));
            }
            Job::Save { id, ops, from, to } => match write(img, &to) {
                Ok(()) => send(EditEvent::Saved { id, to, ops }),
                Err(reason) => send(EditEvent::SaveFailed { id, from, to, reason }),
            },
        }
    }
}

/// Encode `img` for `path`'s format and write it atomically.
pub fn write(img: &DynamicImage, path: &Path) -> Result<(), String> {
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
    let tmp = path.with_file_name(format!(".{}.saving", path.file_name().unwrap_or_default().to_string_lossy()));
    std::fs::write(&tmp, &data).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        e.to_string()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn picture(w: u32, h: u32) -> DynamicImage {
        DynamicImage::ImageRgba8(image::RgbaImage::from_fn(w, h, |x, y| image::Rgba([x as u8, y as u8, 0, 255])))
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
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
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
            let ev = rx.recv_timeout(std::time::Duration::from_secs(10)).unwrap();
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
            let ev = rx.recv_timeout(std::time::Duration::from_secs(10)).unwrap();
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
            let ev = rx.recv_timeout(std::time::Duration::from_secs(10)).unwrap();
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
