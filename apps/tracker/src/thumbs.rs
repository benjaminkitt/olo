//! Pictures made small: the icon view's and the desktop's icon of a
//! picture or a video (the picture itself; a frame of the video), and
//! the column view's preview of a selected picture. Made on a thread of
//! their own, the last asked for first (what has just scrolled into
//! view, not what scrolled past), kept by the file (its path and when it
//! last changed) and size, and the windows drawn again as each comes.
//!
//! Kept on disk too, where every desktop keeps them (the freedesktop
//! thumbnail cache: `~/.cache/thumbnails/normal`, `large`, `x-large` and
//! `xx-large`, 128 to 1024 pixels a side, a PNG named by the MD5 of the
//! file's URI, saying the file and its date): a folder of photographs is
//! decoded once, by whichever program shows it first, and read back in a
//! millisecond or two each after. What's drawn is made from that at the
//! exact device size asked for (a texture pixel a device pixel: never
//! resampled as it's drawn).

use olo_sync::{Condvar, Mutex};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
    time::SystemTime,
};

use olo_kit::{Proxy, RenderImage};

pub use olo_folder_view::thumbs::{Of, TINY, Thumb, drawn, whole_times};

/// (The file, the side in device pixels, the scale in thousandths, and
/// when the file last changed.)
type Key = (PathBuf, u32, u32, Option<Version>);

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct Version {
    modified: SystemTime,
    file: u64,
}

impl Version {
    fn listed(entry: &crate::Entry) -> Option<Self> {
        Some(Self { modified: entry.modified?, file: entry.shown.thumbnail })
    }
}

const VERSION: &str = "Thumb::Olo::Version";

enum Slot {
    Loading,
    Ready { thumb: Option<Thumb>, last: u64, language: Option<u64> },
}

/// Only projects contain translated text. Keep one result per size,
/// even when the desktop language changes repeatedly.
fn project_language(of: Of) -> Option<u64> {
    matches!(of, Of::Project(_)).then(olo_kit::words::generation)
}

/// How many are kept in memory (the icons of a few screenfuls: 96 pixels
/// a side at 2×, 37 KB each), and how many wait to be made at once
/// (what scrolled past and out of view is let go: asked for again if it
/// comes back).
const KEPT: usize = 900;
const WAITING: usize = 240;

static CACHE: Mutex<Option<HashMap<Key, Slot>>> = Mutex::new(None);
static ASKED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static WAKE: OnceLock<Proxy> = OnceLock::new();

/// Get Info can use the facts from a thumbnail at any scale.
pub fn summary(entry: &crate::Entry) -> Option<Arc<str>> {
    let version = Version::listed(entry)?;
    let cache = CACHE.lock().ok()?;
    cache.as_ref()?.iter().find_map(|((file, _, _, at), slot)| {
        if file == &entry.path
            && *at == Some(version)
            && let Slot::Ready { thumb: Some(thumb), language: Some(language), .. } = slot
            && *language == olo_kit::words::generation()
        {
            thumb.summary.clone()
        } else {
            None
        }
    })
}

/// Who to tell when one is ready (sent [`crate::ToHub::Thumb`]).
pub fn init(proxy: Proxy) {
    let _ = WAKE.set(proxy);
}

/// How many pictures have been made: part of the key of a drawing of
/// one (it's drawn again once its picture is ready).
pub fn made() -> u64 {
    MADE.load(std::sync::atomic::Ordering::Relaxed)
}

static MADE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Draw the windows again: a picture is ready (a thumbnail, an
/// AppImage's icon).
pub fn wake() {
    MADE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    if let Some(p) = WAKE.get() {
        p.send(crate::ToHub::Thumb);
    }
}

/// What waits to be made: the last asked for is made first.
fn waiting() -> &'static (Mutex<Vec<(Key, Of)>>, Condvar) {
    static WAITING_FOR: OnceLock<(Mutex<Vec<(Key, Of)>>, Condvar)> = OnceLock::new();
    WAITING_FOR.get_or_init(|| {
        let _ = std::thread::Builder::new().name("thumbnails".into()).spawn(|| {
            let (queue, more) = waiting();
            let mut busy = false;
            loop {
                let (key, of) = {
                    let mut q = queue.lock().unwrap_or_else(|e| e.into_inner());
                    loop {
                        match q.pop() {
                            Some(next) => break next,
                            None => {
                                // (All made: what decoding them took goes
                                // back to the system, not kept by the
                                // allocator for good.)
                                if std::mem::take(&mut busy) {
                                    drop(q);
                                    // SAFETY: glibc's own call, nothing of ours passed.
                                    #[cfg(target_env = "gnu")]
                                    unsafe {
                                        libc::malloc_trim(0);
                                    }
                                    q = queue.lock().unwrap_or_else(|e| e.into_inner());
                                    continue;
                                }
                                q = more.wait(q).unwrap_or_else(|e| e.into_inner());
                            }
                        }
                    }
                };
                busy = true;
                let language = project_language(of);
                let made = make(&key.0, of, key.1, key.2 as f32 / 1000.0, key.3);
                if let Ok(mut c) = CACHE.lock() {
                    let map = c.get_or_insert_with(HashMap::new);
                    if language == project_language(of) {
                        map.insert(key, Slot::Ready { thumb: made, last: ASKED.load(std::sync::atomic::Ordering::Relaxed), language });
                    } else {
                        // A visible project will ask again on the redraw.
                        map.remove(&key);
                    }
                }
                wake();
            }
        });
        (Mutex::new(Vec::new()), Condvar::new())
    })
}

/// The file's URI as the thumbnail cache names it: `file://` and its
/// path, every byte but a letter, a digit and `-._~/` as `%XX`.
pub fn uri(path: &Path) -> String {
    use std::os::unix::ffi::OsStrExt as _;
    let mut out = String::from("file://");
    for &b in path.as_os_str().as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~' | b'/') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// The cache's folder and side for a picture `px` pixels a side: the
/// smallest of its four that's big enough.
pub fn standard(px: u32) -> (&'static str, u32) {
    match px {
        0..=128 => ("normal", 128),
        129..=256 => ("large", 256),
        257..=512 => ("x-large", 512),
        _ => ("xx-large", 1024),
    }
}

/// Where the desktop keeps its thumbnails.
fn cache_dir() -> PathBuf {
    // (Beside Olo's own cache folder: `$XDG_CACHE_HOME/thumbnails`.)
    let olo = olo_xdg::cache_dir();
    olo.parent().unwrap_or(&olo).join("thumbnails")
}

/// Where `path`'s thumbnail of that size is kept.
pub fn kept_at(path: &Path, px: u32) -> PathBuf {
    cache_dir().join(standard(px).0).join(format!("{:x}.png", md5::compute(uri(path).as_bytes())))
}

fn seconds(at: Option<Version>) -> Option<u64> {
    at?.modified.duration_since(std::time::UNIX_EPOCH).ok().map(|d| d.as_secs())
}

/// The thumbnail kept on disk for `path` as it was last changed `at`,
/// if there is one and it's that file's as it is now.
fn kept(path: &Path, px: u32, at: Option<Version>) -> Option<image::RgbaImage> {
    use std::os::unix::fs::MetadataExt as _;
    let saved = at?;
    let file = std::fs::File::open(kept_at(path, px)).ok()?;
    let mut reader = png::Decoder::new(std::io::BufReader::new(&file)).read_info().ok()?;
    let said = |key: &str| reader.info().uncompressed_latin1_text.iter().find(|t| t.keyword == key).map(|t| t.text.clone());
    if said("Thumb::URI")? != uri(path) || said("Thumb::MTime")?.parse::<u64>().ok()? != seconds(at)? {
        return None;
    }
    if let Some(tag) = said(VERSION) {
        if tag.parse::<u64>().ok()? != saved.file {
            return None;
        }
    } else {
        // Other programs and earlier Tracker versions only record whole
        // seconds. Reuse those pictures only if they postdate the file.
        let cached = file.metadata().ok()?;
        let original = std::fs::metadata(path).ok()?;
        if (cached.mtime(), cached.mtime_nsec()) <= (original.ctime(), original.ctime_nsec()) || cached.modified().ok()? < saved.modified {
            return None;
        }
    }
    let mut pixels = vec![0; reader.output_buffer_size()?];
    let info = reader.next_frame(&mut pixels).ok()?;
    pixels.truncate(info.buffer_size());
    let (w, h) = (info.width, info.height);
    match (info.color_type, info.bit_depth) {
        (png::ColorType::Rgba, png::BitDepth::Eight) => image::RgbaImage::from_raw(w, h, pixels),
        (png::ColorType::Rgb, png::BitDepth::Eight) => image::RgbImage::from_raw(w, h, pixels).map(|i| image::DynamicImage::ImageRgb8(i).to_rgba8()),
        _ => None,
    }
}

/// Keep `small` as `path`'s thumbnail of that size (the person's alone;
/// written whole beside it and moved over).
fn keep(path: &Path, px: u32, at: Option<Version>, small: &image::RgbaImage) -> Option<()> {
    use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _};
    let saved = at?;
    let seconds = seconds(at)?;
    // A request can wait in the queue while the editor saves another version.
    if olo_folder_view::thumbs::version(&std::fs::metadata(path).ok()?) != saved.file {
        return None;
    }
    let to = kept_at(path, px);
    // (Not the cache's own pictures, which would never end.)
    if path.starts_with(cache_dir()) {
        return None;
    }
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(to.parent()?).ok()?;
    let beside = to.with_extension(format!("png.{}", std::process::id()));
    let file = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&beside).ok()?;
    let mut encoder = png::Encoder::new(std::io::BufWriter::new(file), small.width(), small.height());
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.add_text_chunk("Thumb::URI".into(), uri(path)).ok()?;
    encoder.add_text_chunk("Thumb::MTime".into(), seconds.to_string()).ok()?;
    encoder.add_text_chunk(VERSION.into(), saved.file.to_string()).ok()?;
    encoder.add_text_chunk("Software".into(), "Olo Tracker".into()).ok()?;
    let done = encoder.write_header().and_then(|mut w| w.write_image_data(small.as_raw())).is_ok();
    if done { std::fs::rename(&beside, &to).ok() } else { std::fs::remove_file(&beside).ok().and(None) }
}

/// The picture, or a frame of the video, at `path`, whole.
fn whole(path: &Path, of: Of) -> Option<image::DynamicImage> {
    match of {
        Of::Picture => olo_images::open(path).ok().map(|(img, _)| img),
        Of::Project(_) => None,
        Of::Video => {
            let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let Ok(olo_preview::Update::Body(olo_preview::Body::Media(m))) = olo_preview::media::video(path, &cancel) else { return None };
            let frame = m.picture?;
            // (As the preview holds it, its colours times their alpha:
            // a video's frame has none.)
            image::RgbaImage::from_raw(frame.size[0] as u32, frame.size[1] as u32, frame.rgba.clone()).map(image::DynamicImage::ImageRgba8)
        }
    }
}

/// `img` no bigger than `px` a side, its shape kept (never made bigger).
fn fitted(img: &image::RgbaImage, px: u32) -> image::RgbaImage {
    if img.width() <= px && img.height() <= px {
        return img.clone();
    }
    image::DynamicImage::ImageRgba8(img.clone()).thumbnail(px, px).to_rgba8()
}

/// The file made small: from the cache on disk where it has it, else
/// from the file itself (kept there then), for a box `px` device pixels
/// a side at `scale`, as the kit draws it (BGRA).
fn make(path: &Path, of: Of, px: u32, scale: f32, at: Option<Version>) -> Option<Thumb> {
    let side = standard(px).1;
    // Project summaries can contain document titles and file names.
    // Keep those with the image in the bounded memory cache only.
    let (small, summary) = if let Of::Project(kind) = of {
        let (image, note) = crate::projects::thumbnail(path, kind, px)?;
        (image, Some(Arc::<str>::from(note)))
    } else {
        (
            match kept(path, px, at) {
                Some(small) => small,
                None => {
                    let small = fitted(&whole(path, of)?.to_rgba8(), side);
                    let _ = keep(path, px, at, &small);
                    small
                }
            },
            None,
        )
    };
    let whole = whole_times((small.width(), small.height()), scale);
    // (A tiny one as it is: its pixels drawn whole times, at paint.)
    let (w, h) = if whole > 1 || small.width().max(small.height()) <= TINY { (small.width(), small.height()) } else { drawn((small.width(), small.height()), px, scale) };
    let mut img = if (w, h) == (small.width(), small.height()) {
        small
    } else if w <= small.width() {
        image::DynamicImage::ImageRgba8(small).thumbnail_exact(w, h).to_rgba8()
    } else {
        // (A little picture on a dense display: each of its pixels a
        // point, smoothly.)
        image::imageops::resize(&small, w, h, image::imageops::FilterType::CatmullRom)
    };
    let size = (img.width(), img.height());
    for p in img.as_chunks_mut::<4>().0 {
        p.swap(0, 2);
    }
    Some(Thumb { image: Arc::new(RenderImage::new([image::Frame::new(img)])), size, whole, summary })
}

/// The listed file made small for a box `px` device pixels a side at
/// `scale` ([`drawn`]): None while it's made (the windows are drawn
/// again then), or if it can't be read as what it's said to be.
pub fn of(entry: &crate::Entry, of: Of, px: u32, scale: f32) -> Option<Thumb> {
    let key: Key = (entry.path.clone(), px, (scale * 1000.0).round() as u32, Version::listed(entry));
    let asked = ASKED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let mut c = CACHE.lock().ok()?;
    let map = c.get_or_insert_with(HashMap::new);
    match map.get_mut(&key) {
        Some(Slot::Ready { thumb, last, language }) if *language == project_language(of) => {
            *last = asked;
            return thumb.clone();
        }
        Some(Slot::Loading) => return None,
        _ => {}
    }
    // Too many kept: those asked for longest ago go (a quarter of them).
    if map.len() > KEPT {
        let mut ages: Vec<u64> = map.values().filter_map(|s| if let Slot::Ready { last, .. } = s { Some(*last) } else { None }).collect();
        ages.sort_unstable();
        let cut = ages.get(ages.len() / 4).copied().unwrap_or(0);
        map.retain(|_, s| !matches!(s, Slot::Ready { last, .. } if *last <= cut));
    }
    map.insert(key.clone(), Slot::Loading);
    let (queue, more) = waiting();
    let mut q = queue.lock().unwrap_or_else(|e| e.into_inner());
    // (Too many waiting: the oldest askings are let go, to be asked for
    // again if they're still in view.)
    if q.len() >= WAITING {
        for (old, _) in q.drain(..WAITING / 2) {
            map.remove(&old);
        }
    }
    q.push((key, of));
    more.notify_one();
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use olo_folder_view::thumbs::THUMB;

    #[test]
    fn project_thumbnails_keep_file_kinds_exact_pixels_and_column_facts() {
        let dir = crate::test_dir::new("tracker-projects-");
        let mut png = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut png, 2, 1);
            encoder.set_depth(png::BitDepth::Eight);
            encoder.set_color(png::ColorType::Rgba);
            let mut out = encoder.write_header().unwrap();
            out.write_image_data(&[200, 12, 8, 255, 12, 130, 1, 255]).unwrap();
        }
        let mut painting = b"OloPaint\x01".to_vec();
        for n in [2u32, 1, 1, 0, 1] {
            painting.extend_from_slice(&n.to_le_bytes());
        }
        painting.extend_from_slice(&[1, 100]);
        painting.extend_from_slice(&(png.len() as u32).to_le_bytes());
        painting.extend_from_slice(&png);
        let waveform = vec![[-80, 65]; 256];
        let summary = serde_json::to_vec(&serde_json::json!({"title":"Voice", "notes":"", "frames":44100,"rate":44100,"tracks":1,"waveform":waveform})).unwrap();
        let mut recorder = b"OLREC1\r\n".to_vec();
        recorder.extend_from_slice(&(summary.len() as u32).to_le_bytes());
        recorder.extend_from_slice(&summary);
        let book = br#"{"format":1,"active":0,"names":{},"sheets":[{"name":"Budget","csv":"Cash,32"}]}"#.to_vec();
        let draw = br#"{"version":1,"objects":[]}"#.to_vec();
        for (name, bytes, icon, mime, fact) in [
            ("Diagram.olodraw", draw, "ruler", "application/x-olo-draw", "960"),
            ("Map.OLOPAINT", painting, "image", "application/x-olo-paint", "2 × 1"),
            ("Year.olotables", book, "spreadsheet", "application/x-olo-tables", "Budget"),
            ("Music.olorec", recorder, "microphone", "audio/x-olo-recorder", "44100"),
        ] {
            let path = dir.path().join(name);
            std::fs::write(&path, bytes).unwrap();
            if name.ends_with(".olorec") {
                // Large takes come after the summary and should stay unread.
                std::fs::OpenOptions::new().write(true).open(&path).unwrap().set_len(200 << 20).unwrap();
            }
            let entry = crate::fs::entry_on_worker(&path).unwrap();
            assert_eq!(crate::items::icon_of(&entry), icon, "{name}");
            assert_eq!(olo_xdg::mime::from_name(name).as_deref(), Some(mime));
            let of = crate::items::small_of(&entry).unwrap();
            let thumb = make(&path, of, 80, 2., Version::listed(&entry)).unwrap_or_else(|| panic!("no thumbnail for {name}"));
            assert!(thumb.summary.as_deref().unwrap().contains(fact), "{name}");
            let info = olo_folder_view::Holder::project_summary(&crate::holder::Tracker { hosted: false }, &entry, &std::sync::atomic::AtomicBool::new(false));
            assert_eq!(info, thumb.summary, "Get Info disagrees with the last column for {name}");
            assert!(thumb.size.0.max(thumb.size.1) <= 80);
            if name.ends_with(".OLOPAINT") {
                assert_eq!(thumb.image.as_bytes(0).unwrap(), &[8, 12, 200, 255, 1, 130, 12, 255]);
            }
            std::fs::write(&path, b"broken project").unwrap();
            assert!(make(&path, of, 80, 2., None).is_none());
        }
    }

    /// The cache's names, as every desktop makes them.
    #[test]
    fn where_a_thumbnail_is_kept() {
        // (The freedesktop specification's own example.)
        assert_eq!(format!("{:x}", md5::compute(b"file:///home/jens/photos/me.png")), "c6ee772d9e49320e97ec29a7eb5b1697");
        assert_eq!(uri(Path::new("/home/mira/Pictures/a b/ünï.jpg")), "file:///home/mira/Pictures/a%20b/%C3%BCn%C3%AF.jpg");
        assert_eq!(uri(Path::new("/tmp/a-b_c.d~e")), "file:///tmp/a-b_c.d~e");
        assert_eq!([48, 128, 129, 256, 300, 512, 600].map(standard), [("normal", 128), ("normal", 128), ("large", 256), ("large", 256), ("x-large", 512), ("x-large", 512), ("xx-large", 1024)]);
    }

    fn displayed_thumb(entry: &crate::Entry, px: u32) -> Thumb {
        use std::time::{Duration, Instant};
        let kind = crate::items::small_of(entry).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(thumb) = of(entry, kind, px, 1.) {
                return thumb;
            }
            assert!(Instant::now() < deadline, "thumbnail did not arrive for {:?}", entry.path);
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn a_language_change_updates_the_cached_workbook_and_open_info_but_reuses_photos() {
        use olo_folder_view::info::InfoWin;
        use olo_kit::{WindowOptions, lint, words};

        let dir = crate::test_dir::new("preview-language-");
        if !lint::own_program_in_own_state(std::thread::current().name().unwrap(), |child| {
            child.env("XDG_CACHE_HOME", dir.path().join("cache"));
        }) {
            return;
        }
        let _lint = lint::Lint::new();
        words::set("en");
        olo_folder_view::set_holder(crate::holder::Tracker { hosted: false });
        let path = dir.path().join("Orders.olotables");
        std::fs::write(&path, br#"{"format":1,"active":0,"names":{},"sheets":[{"name":"Budget","csv":"Cash,32"},{"name":"Costs","csv":"23"}]}"#).unwrap();
        let book = crate::fs::entry(&path).unwrap();
        let photo = dir.path().join("Lake.png");
        image::RgbaImage::from_pixel(80, 60, image::Rgba([2, 3, 5, 255])).save(&photo).unwrap();
        let photo = crate::fs::entry(&photo).unwrap();
        let image = displayed_thumb(&photo, 80).image;

        let preview = || displayed_thumb(&book, 80).summary.unwrap();
        let original = preview();
        assert!(original.starts_with("Budget") && original.ends_with("2 sheets"), "{original}");
        let entry = book.clone();
        let window = olo_kit::open_window(WindowOptions::new("Orders.olotables Info", 520., 300.), move |cx| InfoWin::new(1, entry, cx));
        let shown = |title: &'static str, summary: &str| {
            let full = format!("{} {summary}", words::tr("Project:"));
            lint::until_drawn(&window, title, move |_, cx| cx.window_title() == title && cx.agent_nodes().iter().any(|n| n.name.as_ref().is_some_and(|s| s.as_str() == full.as_str())));
        };
        shown("Orders.olotables Info", &original);
        for (language, title, count) in [("de", "Info zu Orders.olotables", "Blätter 2"), ("en", "Orders.olotables Info", "2 sheets")] {
            words::set(language);
            // Get Info checks the cache before a replacement thumbnail exists.
            let summary = olo_folder_view::holder().project_summary(&book, &std::sync::atomic::AtomicBool::new(false)).unwrap();
            assert!(summary.starts_with("Budget") && summary.ends_with(count), "{summary}");
            window.update(|_, cx| cx.invalidate());
            shown(title, &summary);
            assert_eq!(preview(), summary);
            assert!(Arc::ptr_eq(&image, &displayed_thumb(&photo, 80).image));
        }
        window.close();
    }

    #[test]
    fn replacing_or_editing_a_drawing_at_the_same_time_updates_the_icon_and_get_info() {
        use olo_folder_view::{
            info::{InfoMsg, InfoWin},
            watch::Change,
        };
        use olo_kit::{WindowOptions, lint};
        use std::{
            os::unix::fs::MetadataExt as _,
            time::{Duration, Instant, UNIX_EPOCH},
        };

        if !lint::own_program_in_own_state(std::thread::current().name().unwrap(), |_| {}) {
            return;
        }
        let _lint = lint::Lint::new();
        olo_folder_view::set_holder(crate::holder::Tracker { hosted: false });
        let dir = crate::test_dir::new("drawing-preview-");
        let path = dir.path().join("Map.olodraw");
        let at = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let save = |file: &Path, width: u32, height: u32| {
            let page = serde_json::json!({"name":"","width":width,"height":height,"objects":[],"layers":[{}],"guides":[]});
            std::fs::write(file, serde_json::json!({"version":2,"pages":[page]}).to_string()).unwrap();
            std::fs::File::open(file).unwrap().set_modified(at).unwrap();
        };
        save(&path, 640, 480);
        let entry = crate::fs::entry(&path).unwrap();
        assert_eq!(displayed_thumb(&entry, 80).size, (80, 60));
        let window = olo_kit::open_window(WindowOptions::new("Get Info", 520., 300.), move |cx| InfoWin::new(1, entry, cx));
        let shown = |dimensions: &'static str| {
            lint::until_drawn(&window, dimensions, move |_, cx| cx.agent_nodes().iter().any(|n| n.name.as_deref().is_some_and(|s| s.contains(dimensions))));
        };
        shown("640 × 480 pt");
        let changed = |dimensions, size| {
            let entry = crate::fs::entry(&path).unwrap();
            let item = Change::Item { dir: dir.path().to_owned(), path: path.clone(), entry: Some(entry.clone()) };
            window.messenger().send(InfoMsg::Changed(Arc::new(vec![item])));
            // Ask Get Info while the previous thumbnail is still the only one cached.
            shown(dimensions);
            assert_eq!(displayed_thumb(&entry, 80).size, size);
        };
        let replacement = dir.path().join("New.olodraw");
        save(&replacement, 480, 640);
        std::fs::rename(replacement, &path).unwrap();
        changed("480 × 640 pt", (60, 80));

        // The second save also keeps the inode and size. Let the filesystem
        // distinguish the two writes even if its clock has coarse ticks.
        let file = std::fs::File::open(&path).unwrap();
        let change_time = || {
            let m = file.metadata().unwrap();
            (m.ctime(), m.ctime_nsec())
        };
        let before = change_time();
        save(&path, 320, 320);
        let deadline = Instant::now() + Duration::from_secs(5);
        while change_time() == before {
            assert!(Instant::now() < deadline, "the file change time never advanced");
            std::thread::sleep(Duration::from_millis(5));
            file.set_modified(at).unwrap();
        }
        changed("320 × 320 pt", (80, 80));
        window.close();
    }

    #[test]
    fn thumbnails_follow_quick_saves_and_replacements_that_keep_the_time() {
        use std::time::{Duration, UNIX_EPOCH};

        let scratch = crate::test_dir::new("thumb-change-");
        if olo_kit::lint::own_program_with(std::thread::current().name().unwrap(), |child| {
            child.env("XDG_CACHE_HOME", scratch.path().join("cache"));
        })
        .is_some()
        {
            return;
        }
        let file = scratch.path().join("Lake.png");
        let save = |path: &Path, color, ms: u64| {
            image::RgbaImage::from_pixel(80, 60, image::Rgba(color)).save(path).unwrap();
            let at = UNIX_EPOCH + Duration::from_millis(1_700_000_000_000 + ms);
            std::fs::File::open(path).unwrap().set_modified(at).unwrap();
        };
        let displayed = |px| {
            let entry = crate::fs::entry(&file).unwrap();
            let thumb = displayed_thumb(&entry, px);
            let bgra = thumb.image.as_bytes(0).unwrap();
            [bgra[2], bgra[1], bgra[0], bgra[3]]
        };
        let red = [255, 0, 0, 255];
        let blue = [0, 0, 255, 255];
        save(&file, red, 110);
        assert_eq!(displayed(40), red);
        save(&file, blue, 830);
        assert_eq!(displayed(40), blue, "second save within the same second");
        let replacement = scratch.path().join("Replacement.png");
        save(&replacement, red, 830);
        std::fs::rename(replacement, &file).unwrap();
        assert_eq!(displayed(40), red, "a replacement with the same modification time");
        // A different display size reads the same thumbnail on disk.
        assert_eq!(displayed(60), red);
    }

    /// A picture made small is kept on disk, saying whose it is and from
    /// when, and read back; one of a file changed since isn't.
    #[test]
    fn made_kept_and_read_back() {
        let scratch = crate::test_dir::new("thumbs-");
        let dir = scratch.path();
        if olo_kit::lint::own_program_with(std::thread::current().name().unwrap(), |child| {
            child.env("XDG_CACHE_HOME", dir.join("cache"));
        })
        .is_some()
        {
            return;
        }
        let file = dir.join("wide.png");
        image::RgbaImage::from_fn(400, 200, |x, _| image::Rgba([(x % 256) as u8, 40, 200, 255])).save(&file).unwrap();
        let at = Version::listed(&crate::fs::entry(&file).unwrap());
        let thumb = make(&file, Of::Picture, 96, 2.0, at).expect("made");
        assert_eq!(thumb.size, (96, 48), "its shape kept, in the box asked for");
        let on_disk = kept(&file, 96, at).expect("kept");
        assert_eq!((on_disk.width(), on_disk.height()), (128, 64), "the cache's own size");
        assert!(kept_at(&file, 96).starts_with(PathBuf::from(std::env::var_os("XDG_CACHE_HOME").unwrap()).join("thumbnails/normal")));
        // Another date: not that file's as it is now.
        assert!(kept(&file, 96, at.map(|v| Version { modified: v.modified + std::time::Duration::from_secs(5), ..v })).is_none());
        // A tiny picture is kept as it is, drawn whole times its size
        // (nearest: sharp); a small one a point a pixel, smoothly.
        let small = dir.join("small.png");
        image::RgbaImage::from_pixel(20, 10, image::Rgba([9, 9, 9, 255])).save(&small).unwrap();
        assert_eq!(make(&small, Of::Picture, 48, 1.0, None).map(|t| (t.size, t.whole)), Some(((20, 10), 1)));
        assert_eq!(make(&small, Of::Picture, 96, 2.0, None).map(|t| (t.size, t.whole)), Some(((20, 10), 2)));
        let tiny = dir.join("tiny.png");
        image::RgbaImage::from_pixel(16, 16, image::Rgba([9, 9, 9, 255])).save(&tiny).unwrap();
        for (scale, whole) in [(1.0, 2), (1.5, 3), (2.0, 4)] {
            let t = make(&tiny, Of::Picture, (THUMB * scale) as u32, scale, None).unwrap();
            assert_eq!((t.size, t.whole), ((16, 16), whole), "at {scale}×");
            assert_eq!(16.0 * whole as f32 / scale, 32.0, "at {scale}×: 32 points");
        }
        // Never past `THUMB` on its long side, whatever its size and the
        // scale (32 × 32 at 1.5× was 42.7 points).
        for side in 1..=TINY {
            for scale in [1.0f32, 1.25, 1.5, 1.75, 2.0] {
                let k = whole_times((side, side), scale);
                assert!(k >= 1 && (side * k) as f32 / scale <= THUMB + 0.01, "{side} at {scale}×: {k}");
            }
        }
        let middling = dir.join("middling.png");
        image::RgbaImage::from_pixel(36, 30, image::Rgba([9, 9, 9, 255])).save(&middling).unwrap();
        assert_eq!(make(&middling, Of::Picture, 80, 2.0, None).map(|t| (t.size, t.whole)), Some(((72, 60), 1)));
        // The sizes drawn: fitted to the box; small ones a point a pixel.
        assert_eq!(drawn((400, 200), 48, 1.0), (48, 24));
        assert_eq!(drawn((400, 200), 72, 1.5), (72, 36));
        assert_eq!(drawn((128, 64), 96, 2.0), (96, 48));
        assert_eq!(drawn((60, 40), 96, 2.0), (96, 64), "bigger than the box in points: fitted");
        assert_eq!(drawn((60, 40), 48, 1.0), (48, 32));
        assert_eq!(drawn((30, 40), 72, 1.5), (45, 60));
        // Not a picture.
        std::fs::write(dir.join("not.png"), b"no").unwrap();
        assert!(make(&dir.join("not.png"), Of::Picture, 96, 2.0, None).is_none());
    }
}
