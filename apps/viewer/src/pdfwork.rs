//! The PDF worker: one thread per open PDF that owns the parsed document,
//! renders pages at the zoom the window asks for, reads their text, and
//! saves. The window talks to it with [`Request`]s and hears back through
//! [`Event`]s, so nothing slow ever runs on the UI thread. A page's text
//! is read once, after it's first rendered (the rendering comes first),
//! or when the window wants every page's (Select All, Find), a page at a
//! time between renders.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    path::PathBuf,
    sync::{Arc, mpsc},
};

use hayro::{
    PixmapSettings, RenderCache, RenderSettings,
    hayro_interpret::{InterpreterCache, InterpreterSettings},
    hayro_syntax::{LoadPdfError, Pdf},
    vello_cpu::color::palette::css::WHITE,
};
use lopdf::Document;
use olo_kit::{RenderImage, files::Identity};
use olo_preview::{
    edit::{Put, SaveWhy, Stop},
    load::{DocumentBytes, read_document},
};

use crate::{
    pdfdoc::{self, Model, PageGeom},
    pdftext::{self, PageText},
};

/// The largest page image we render, in pixels on its longer side.
pub const MAX_PX: f32 = 6000.0;
/// A rendered page comes in tiles this many pixels a side: those in view
/// go to the GPU as they show, a few a frame, never a whole page at once.
pub const TILE: u32 = 1024;

/// A piece of a rendered page: where it is in the page's pixels.
pub struct Tile {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
    pub image: Arc<RenderImage>,
}

pub enum Request {
    /// Render page `page` at `scale` pixels per point (or as near as the
    /// size cap lets: `Event::Page` says which).
    Render { page: usize, scale: f32 },
    /// Write the document with `model` to `to`, put under its name as
    /// `put` says, and stopped before that if `stop` says so. `flatten`
    /// burns everything in; otherwise, when `to` becomes the window's file
    /// (`adopt`), the worker reopens from what it wrote.
    Save { id: u64, model: Model, to: PathBuf, flatten: bool, adopt: bool, put: Put, stop: Option<Stop> },
    /// Every page's text, those not read yet a page at a time.
    AllText,
}

pub enum Event {
    /// The file it opened, before it is read.
    Found(std::fs::Metadata),
    Opened {
        geoms: Vec<PageGeom>,
        model: Model,
        editable: bool,
        /// The file as it was read, from the descriptor it was read
        /// through.
        source: Option<Identity>,
    },
    /// Page `page` rendered at `scale` pixels a point: `size` pixels, in
    /// tiles.
    Page {
        page: usize,
        scale: f32,
        size: (u32, u32),
        tiles: Vec<Tile>,
    },
    Saved {
        id: u64,
        to: PathBuf,
        /// The written snapshot in the editor's own mark identities.
        adopted: Option<Model>,
        /// The file written.
        identity: Option<Identity>,
    },
    SaveFailed {
        id: u64,
        reason: String,
        /// Why, as the system or the check said it, where it is one of
        /// theirs.
        why: Option<SaveWhy>,
    },
    Failed(String),
    /// Page `page`'s text (once a page).
    Text {
        page: usize,
        text: Arc<PageText>,
    },
}

struct Doc {
    bytes: Arc<DocumentBytes>,
    /// None when lopdf can't parse it: viewable, not editable.
    doc: Option<Document>,
    model: Model,
    pdf: Pdf,
}

fn open(bytes: DocumentBytes) -> Result<Doc, String> {
    let doc = Document::load_mem(bytes.as_ref()).ok().filter(|d| !d.is_encrypted() || d.encryption_state.is_some());
    let model = doc.as_ref().map(pdfdoc::read_model).unwrap_or_default();
    let render = doc.as_ref().and_then(|d| {
        pdfdoc::render_bytes(bytes.as_ref(), d, &model).unwrap_or_else(|e| {
            tracing::warn!("can't hide form widgets: {e}");
            None
        })
    });
    let bytes = Arc::new(bytes);
    let render = render.map_or_else(|| bytes.clone(), |v| Arc::new(DocumentBytes::Memory(v)));
    let pdf = Pdf::new(render).map_err(|e| match e {
        LoadPdfError::Decryption(_) => olo_kit::words::tr("This PDF is protected by a password.").to_string(),
        _ => olo_kit::words::tr("This PDF can’t be read.").to_string(),
    })?;
    if pdf.pages().is_empty() {
        return Err(olo_kit::words::tr("This PDF has no pages.").into());
    }
    Ok(Doc { bytes, doc, model, pdf })
}

fn geoms(pdf: &Pdf) -> Vec<PageGeom> {
    pdf.pages()
        .iter()
        .map(|p| {
            let (w, h) = p.render_dimensions();
            PageGeom { size: (w, h), transform: p.initial_transform(true).as_coeffs() }
        })
        .collect()
}

/// Start the worker for `path`; events go to `send` until the returned
/// sender is dropped.
pub fn start(path: PathBuf, send: impl Fn(Event) + Send + 'static) -> mpsc::Sender<Request> {
    let (tx, rx) = mpsc::channel::<Request>();
    std::thread::Builder::new()
        .name("viewer-pdf".into())
        .spawn(move || {
            let (bytes, mut read_id) = match read_document(&path, |meta| send(Event::Found(meta)), || false) {
                Ok(read) => read,
                Err(e) => return send(Event::Failed(e)),
            };
            let mut d = match open(bytes) {
                Ok(d) => d,
                Err(e) => return send(Event::Failed(e)),
            };
            let mut mark_ids: HashMap<_, _> = d.model.marks.iter().filter_map(|mark| Some((mark.key()?, mark.id?))).collect();
            send(Event::Opened { geoms: geoms(&d.pdf), model: d.model.clone(), editable: d.doc.is_some(), source: Some(read_id) });
            let mut cache = RenderCache::new();
            let mut text_cache = InterpreterCache::new();
            let settings = InterpreterSettings::default();
            let mut queue: Vec<Request> = Vec::new();
            // Pages whose text is to be read (when nothing else is
            // asked), and those read.
            let mut want_text: VecDeque<usize> = VecDeque::new();
            let mut read_text: HashSet<usize> = HashSet::new();
            loop {
                if queue.is_empty() {
                    // Nothing asked: a page's text, if one's wanted.
                    if let Some(page) = want_text.pop_front() {
                        if read_text.insert(page)
                            && let Some(p) = d.pdf.pages().get(page)
                        {
                            send(Event::Text { page, text: Arc::new(pdftext::read(p, &text_cache)) });
                        }
                        match rx.try_recv() {
                            Ok(r) => queue.push(r),
                            Err(mpsc::TryRecvError::Disconnected) => return,
                            Err(mpsc::TryRecvError::Empty) => continue,
                        }
                    } else {
                        match rx.recv() {
                            Ok(r) => queue.push(r),
                            Err(_) => return,
                        }
                    }
                }
                queue.extend(rx.try_iter());
                // Saves first; then the newest render requests, skipping
                // repeats and stale scales of the same page.
                let next = match queue.iter().position(|r| matches!(r, Request::Save { .. })) {
                    Some(i) => queue.remove(i),
                    None => queue.pop().expect("queue is not empty"),
                };
                match next {
                    Request::AllText => {
                        let n = d.pdf.pages().len();
                        let more: Vec<usize> = (0..n).filter(|p| !read_text.contains(p) && !want_text.contains(p)).collect();
                        want_text.extend(more);
                    }
                    Request::Render { page, scale } => {
                        queue.retain(|r| !matches!(r, Request::Render { page: p, .. } if *p == page));
                        let pages = d.pdf.pages();
                        let Some(p) = pages.get(page) else { continue };
                        let (w, h) = p.render_dimensions();
                        let k = scale.min(MAX_PX / w.max(h).max(1.0)).max(0.05);
                        let pix = hayro::render(p, &cache, &settings, &RenderSettings::default(), &PixmapSettings { x_scale: k, y_scale: k, bg_color: WHITE });
                        let (pw, ph) = (pix.width() as u32, pix.height() as u32);
                        let tiles = tiles(pix.data_as_u8_slice(), pw, ph);
                        // (The scale it was rendered at: what was asked,
                        // or the size cap's. Told as the one asked, a
                        // capped picture was drawn as if it were for the
                        // zoom: unstretched, over part of its page.)
                        send(Event::Page { page, scale: k, size: (pw, ph), tiles });
                        // Its text next, once (before pages only Find wants).
                        if !read_text.contains(&page) {
                            want_text.retain(|p| *p != page);
                            want_text.push_front(page);
                        }
                    }
                    Request::Save { id, model, to, flatten, adopt, put, stop } => {
                        let Some(doc) = &d.doc else {
                            let reason: String = olo_kit::words::tr("This PDF can’t be edited.").into();
                            send(Event::SaveFailed { id, why: Some(SaveWhy::Unmade(reason.clone())), reason });
                            continue;
                        };
                        // The UI keeps its mark identities across saves and Undo.
                        // Resolve them against the latest written PDF on this worker.
                        let mut writing = model.clone();
                        for mark in &mut writing.marks {
                            mark.id = mark.key().and_then(|key| mark_ids.get(&key).copied());
                            mark.edit_id = None;
                        }
                        let bytes = d.bytes.as_ref().as_ref();
                        let out = if flatten { pdfdoc::flatten(bytes, doc, &d.model, &writing).map(|bytes| (bytes, Vec::new())) } else { pdfdoc::save(bytes, doc, &d.model, &writing) };
                        let (out, written_ids) = match out {
                            Ok(o) => o,
                            Err(e) => {
                                send(Event::SaveFailed { id, why: Some(SaveWhy::Unmade(e.clone())), reason: e });
                                continue;
                            }
                        };
                        let put = match put {
                            Put::OverRead => Put::OverOnly(read_id),
                            put => put,
                        };
                        let (to, identity) = match olo_preview::edit::publish_bytes(&out, &to, &put, stop.as_deref()) {
                            Ok(written) => written,
                            Err(why) => {
                                send(Event::SaveFailed { id, reason: super::save_reason(&to, &why), why: Some(why) });
                                continue;
                            }
                        };
                        let adopted = if adopt && !flatten {
                            match open(DocumentBytes::Memory(out)) {
                                Ok(nd) => {
                                    d = nd;
                                    read_id = identity;
                                    cache = RenderCache::new();
                                    text_cache = InterpreterCache::new();
                                    mark_ids = model.marks.iter().zip(written_ids).filter_map(|(mark, id)| Some((mark.key()?, id?))).collect();
                                    Some(model)
                                }
                                Err(e) => {
                                    send(Event::SaveFailed { id, reason: olo_kit::tr!("Saved, but it can’t be reopened: {}", e), why: None });
                                    continue;
                                }
                            }
                        } else {
                            None
                        };
                        send(Event::Saved { id, to, adopted, identity: Some(identity) });
                    }
                }
            }
        })
        .expect("spawn PDF worker");
    tx
}

/// A page's pixels (premultiplied RGBA on white: opaque) as tiles of
/// BGRA, which the kit's pictures take (`RenderImage`).
fn tiles(rgba: &[u8], w: u32, h: u32) -> Vec<Tile> {
    let mut out = Vec::new();
    for y in (0..h).step_by(TILE as usize) {
        for x in (0..w).step_by(TILE as usize) {
            let (tw, th) = ((w - x).min(TILE), (h - y).min(TILE));
            let mut bgra = Vec::with_capacity((tw * th * 4) as usize);
            for row in y..y + th {
                let at = ((row * w + x) * 4) as usize;
                for p in rgba[at..at + (tw * 4) as usize].as_chunks::<4>().0 {
                    bgra.extend_from_slice(&[p[2], p[1], p[0], 255]);
                }
            }
            if let Some(img) = image::RgbaImage::from_raw(tw, th, bgra) {
                out.push(Tile { x, y, w: tw, h: th, image: Arc::new(RenderImage::new([image::Frame::new(img)])) });
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;

    #[test]
    fn a_large_document_stays_readable_when_its_original_is_truncated() {
        use std::os::unix::fs::FileExt as _;
        let dir = crate::test_dir::new("viewer-document-");
        let test = std::thread::current().name().unwrap().to_owned();
        if olo_kit::lint::own_program_with(&test, |cmd| {
            cmd.env("XDG_CACHE_HOME", dir.path());
        })
        .is_some()
        {
            return;
        }
        let path = dir.path().join("Large.pdf");
        let original = std::fs::File::create(&path).unwrap();
        let end = 64 << 20;
        original.write_all_at(b"%%EOF", end).unwrap();
        let (snapshot, _) = read_document(&path, |_| {}, || false).unwrap();
        original.set_len(0).unwrap();
        assert_eq!(&snapshot.as_ref()[end as usize..], b"%%EOF");
        let scratch = olo_xdg::cache_dir().join("scratch");
        assert!(std::fs::read_dir(scratch).unwrap().next().is_none());

        // A regular virtual file can report size zero while containing bytes.
        let path = std::path::Path::new("/proc/self/cmdline");
        let (command, _) = read_document(path, |_| {}, || false).unwrap();
        assert_eq!(command.as_ref(), std::fs::read(path).unwrap());
    }

    #[test]
    fn a_pdf_that_grows_while_opening_is_not_shown_as_the_original() {
        let dir = crate::test_dir::new("viewer-pdf-growth-");
        let path = dir.path().join("Form.pdf");
        std::fs::write(&path, pdfdoc::tests::sample_form()).unwrap();
        let (tx, rx) = mpsc::channel();
        let _worker = start(path.clone(), move |event| match event {
            Event::Found(_) => std::fs::OpenOptions::new().append(true).open(&path).unwrap().write_all(b"\n").unwrap(),
            other => tx.send(other).unwrap(),
        });
        assert!(matches!(rx.recv_timeout(std::time::Duration::from_secs(10)).unwrap(), Event::Failed(_)));
    }
}
