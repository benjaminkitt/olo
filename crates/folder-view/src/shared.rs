//! What folder windows and the app that holds them share: what each window
//! shows ([`WinInfo`], [`publish`]), the app-wide state every window reads
//! (hidden files, the Navigator, Undo's names, the places), the clipboard's
//! Paste, what's dropped on a folder ([`dropped_into`]), and what an
//! upgrade keeps of a window ([`SavedFolder`]). Whatever changes files is
//! asked of the app ([`crate::FolderAsk`]).

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use olo_kit::{
    ClipboardData, ClipboardEntry, ClipboardItem, DragAction, Dropped, Menu, WindowCx, menu, places,
    widgets::{open_alert, open_app_alert},
};
use olo_kit_base::promise::Unkept;
use olo_sync::Mutex;

use crate::{
    FolderAsk, JobKind, ViewMode, ask,
    fs::{self, Entry},
    model::SortKey,
    watch,
};

/// What a job left that the person should know, though it is no failure
/// — an emptying that couldn't remove everything, a move that happened but
/// couldn't let go of all it came from: a warning alert's title and words
/// (what happened in bold, over why and where), and a folder to show.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Leftovers {
    pub title: &'static str,
    pub message: String,
    pub show: Option<PathBuf>,
}

/// What Paste takes from the clipboard, best first: files (as file
/// managers copy them), a picture, text.
pub const PASTEABLE: &[&str] = &[
    olo_kit_base::promise::MIME,
    olo_kit_base::clipboard::FILES[0],
    olo_kit_base::clipboard::FILES[1],
    "image/png",
    "image/jpeg",
    "image/webp",
    "image/gif",
    "image/",
    "text/plain;charset=utf-8",
    "text/plain",
    "UTF8_STRING",
];

/// A host's items promised (`data`, a drag's or the clipboard's [`olo_kit_base::promise`]
/// offer) claimed for folder `dir`: the app that reaches the host makes them there, with
/// its own progress. On a worker; why not, said by the app.
pub fn claim_promise(data: &[u8], dir: &Path) {
    let Some(offer) = olo_kit_base::promise::Offer::read(data) else { return };
    let dir = dir.to_owned();
    std::thread::spawn(move || match olo_kit_base::promise::claim(&offer, &dir) {
        Ok(()) => {}
        Err(Unkept::Said(why)) => ask(FolderAsk::Said(olo_kit::tr!("Couldn’t copy from {}: {}", offer.from, why))),
        Err(Unkept::Gone) => ask(FolderAsk::Said(olo_kit::tr!("Couldn’t copy from {}. Copy the items there again.", offer.from))),
    });
}

/// Whether Paste would find something to take.
pub fn can_paste() -> bool {
    let types = olo_kit::clipboard::types();
    PASTEABLE.iter().any(|w| types.iter().any(|t| if w.ends_with('/') { t.starts_with(w) } else { t == w }))
}

/// What a window shows, as the app knows it (the window says, when it
/// changes: [`publish`]): its folders (watched), the one item selected
/// (Quick Look follows it), what an upgrade keeps of it.
#[derive(Clone)]
pub struct WinInfo {
    pub path: PathBuf,
    /// The window's surface (which workspace it's on).
    pub surface: Option<u32>,
    pub watched: Vec<PathBuf>,
    pub selected: Option<Entry>,
    pub folder: Option<SavedFolder>,
    pub find: bool,
}

impl WinInfo {
    /// Whether `other` says the same of everything the app acts on: all
    /// but the window's size.
    pub fn same_but_for_size(&self, other: &WinInfo) -> bool {
        let sized = |f: &Option<SavedFolder>, size| f.clone().map(|f| SavedFolder { size, ..f });
        let size = self.folder.as_ref().map_or((0, 0), |f| f.size);
        self.path == other.path
            && self.surface == other.surface
            && self.watched == other.watched
            && self.selected.as_ref().map(|e| &e.path) == other.selected.as_ref().map(|e| &e.path)
            && sized(&self.folder, size) == sized(&other.folder, size)
            && self.find == other.find
    }

    /// Whether `other` says the same.
    pub fn same(&self, other: &WinInfo) -> bool {
        self.path == other.path
            && self.surface == other.surface
            && self.watched == other.watched
            && self.selected.as_ref().map(|e| &e.path) == other.selected.as_ref().map(|e| &e.path)
            && self.folder == other.folder
            && self.find == other.find
    }
}

/// The standard folders, favourites and recent folders (the Go menu), as
/// last read: read again on a worker when a few seconds old, so a menu
/// never waits for the disk.
struct PlacesCache {
    places: Arc<places::Places>,
    standard: Arc<Vec<(String, PathBuf)>>,
    read: Option<Instant>,
    reading: bool,
}

/// The state every folder window reads and the app sets.
pub struct Shared {
    /// Hidden files are listed (every window's).
    pub hidden: AtomicBool,
    /// Navigator bar shown under the menu bar (every folder window, saved in settings).
    pub show_navigator: AtomicBool,
    /// Edit ▸ Undo's and Redo's names, and whether there's a step for
    /// each.
    pub undo: Mutex<[(String, bool); 2]>,
    places: Mutex<PlacesCache>,
    pub infos: Mutex<HashMap<u64, WinInfo>>,
}

pub fn shared() -> &'static Shared {
    static SHARED: OnceLock<Shared> = OnceLock::new();
    SHARED.get_or_init(|| Shared {
        hidden: AtomicBool::new(false),
        show_navigator: AtomicBool::new(true),
        undo: Mutex::new([("Undo".into(), false), ("Redo".into(), false)]),
        places: Mutex::new(PlacesCache { places: Arc::default(), standard: Arc::new(vec![("Home".into(), fs::home())]), read: None, reading: false }),
        infos: Mutex::new(HashMap::new()),
    })
}

/// Whether folder windows show the Navigator bar under the menu bar.
pub fn show_navigator() -> bool {
    shared().show_navigator.load(Ordering::Relaxed)
}

/// A window says what it shows now.
pub fn publish(id: u64, info: WinInfo) {
    shared().infos.lock().unwrap_or_else(|e| e.into_inner()).insert(id, info);
    ask(FolderAsk::Told(id));
}

/// [`publish`], of something the app only keeps (the window's size, for
/// an upgrade to bring back): kept, and the app's looper not woken for
/// it. A window resized live said its size sixty times a second, and
/// each had the app work out every window's watches again.
pub fn keep(id: u64, info: WinInfo) {
    shared().infos.lock().unwrap_or_else(|e| e.into_inner()).insert(id, info);
}

pub fn info_of(id: u64) -> Option<WinInfo> {
    shared().infos.lock().unwrap_or_else(|e| e.into_inner()).get(&id).cloned()
}

/// Edit ▸ Undo's and Redo's names, and whether there's a step for each.
pub fn undo_names() -> [(String, bool); 2] {
    shared().undo.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

pub(crate) fn settings_file(name: &str) -> PathBuf {
    olo_xdg::state_dir().join(if crate::holder().hosted() { "otalk-tracker" } else { "tracker" }).join(name)
}

// Keep a hosted window's recent folders and favorites out of Tracker's
// file panels. Only workers call this, including the first read.
fn hosted_places<T>(edit: impl FnOnce(&mut places::Places) -> T) -> T {
    static LOCAL: Mutex<Option<places::Places>> = Mutex::new(None);
    let mut guard = LOCAL.lock().unwrap_or_else(|e| e.into_inner());
    edit(guard.get_or_insert_with(|| olo_kit::store::load(&settings_file("places.json")).unwrap_or_default()))
}

pub fn visited(path: &Path) {
    if !crate::holder().hosted() {
        return places::visited(path);
    }
    hosted_places(|p| {
        if p.recent.first().is_some_and(|dir| dir == path) {
            return;
        }
        p.recent.retain(|dir| dir != path);
        p.recent.insert(0, path.to_owned());
        p.recent.truncate(8);
        olo_kit::store::save(settings_file("places.json"), p);
    });
}

pub(crate) fn set_favorite(path: &Path, on: bool) {
    if !crate::holder().hosted() {
        return places::set_favorite(path, on);
    }
    hosted_places(|p| {
        p.favorites.retain(|dir| dir != path);
        if on {
            p.favorites.push(path.to_owned());
        }
        olo_kit::store::save(settings_file("places.json"), p);
    });
}

pub fn places() -> Arc<places::Places> {
    let mut c = shared().places.lock().unwrap_or_else(|e| e.into_inner());
    let stale = c.read.is_none_or(|t| t.elapsed() > Duration::from_secs(3)) && !c.reading;
    if stale {
        c.reading = true;
        std::thread::spawn(|| {
            let mut p = if crate::holder().hosted() { hosted_places(|p| p.clone()) } else { places::load() };
            // Only folders that are there.
            p.favorites.retain(|d| d.is_dir());
            p.recent.retain(|d| d.is_dir());
            let standard = places::standard();
            let mut c = shared().places.lock().unwrap_or_else(|e| e.into_inner());
            let changed = *c.places != p || *c.standard != standard;
            *c = PlacesCache { places: Arc::new(p), standard: Arc::new(standard), read: Some(Instant::now()), reading: false };
            drop(c);
            if changed {
                ask(FolderAsk::Refresh);
            }
        });
    }
    c.places.clone()
}

/// The Go menu always has Home, even before its first disk read finishes.
pub(crate) fn standard_places() -> Arc<Vec<(String, PathBuf)>> {
    shared().places.lock().unwrap_or_else(|e| e.into_inner()).standard.clone()
}

/// The places were changed here (a favourite added): read again.
pub fn places_changed() {
    shared().places.lock().unwrap_or_else(|e| e.into_inner()).read = None;
    ask(FolderAsk::Refresh);
}

/// Copies `clip` to the clipboard ([`clip_item`]).
pub fn copy_clip(clip: olo_kit_base::clipboard::Clip) {
    olo_kit::clipboard::write(clip_item(clip));
}

/// `clip` (each form's type and data) as the clipboard holds it. Its first
/// text form, with the others that share its data, goes as one text,
/// offered as those types again, so a field of Tracker's own pastes it as
/// another program's does.
pub fn clip_item(clip: olo_kit_base::clipboard::Clip) -> ClipboardItem {
    let mut text: Option<(std::sync::Arc<[u8]>, Option<String>)> = None;
    let mut entries = Vec::new();
    for (mime, bytes) in clip {
        if olo_kit::clipboard::TEXT_TYPES.contains(&mime.as_str()) {
            let (first, utf8) = text.get_or_insert_with(|| (bytes.clone(), std::str::from_utf8(&bytes).ok().map(str::to_owned)));
            if utf8.is_some() && std::sync::Arc::ptr_eq(first, &bytes) {
                continue;
            }
        }
        entries.push(ClipboardEntry::Data(ClipboardData { mime, bytes }));
    }
    entries.extend(text.and_then(|(_, t)| t).map(|t| ClipboardEntry::String(olo_kit::ClipboardString::new(t))));
    ClipboardItem::from_entries(entries)
}

/// Open With ▸ an app (`open-with:ID`; Always: and make it the kind's,
/// `always-open-with:ID`), or Other… (`open-with-other`: a window to
/// choose any app).
pub fn open_with(cmd: &str, entries: &[Entry]) {
    let Some(kind) = crate::folder::open_with_kind(entries) else { return };
    let (cmd, entries) = (cmd.to_owned(), entries.to_vec());
    // The links looked at as they are now, on a thread (as Open does): a
    // link that can't be opened has nothing for the app to open, and is
    // said, with any others, once; the rest are opened all the same.
    std::thread::spawn(move || {
        let (fine, unopened) = fs::reachable(entries);
        if let Some(why) = fs::cannot_open_text(&unopened) {
            fs::cannot_open(why);
        }
        let mut paths = Vec::with_capacity(fine.len());
        for e in fine {
            let Some(remote) = fs::rex_path(&e.path) else {
                paths.push(e.path);
                continue;
            };
            // Open With and its Other… chooser hand local paths to
            // applications. Use the same cached copy as Open.
            match crate::remote::read_to_cache(&remote) {
                Ok(local) => paths.push(local),
                Err(why) => ask(FolderAsk::Said(olo_kit::tr!("Couldn’t open “{}”: {}", e.label(), why))),
            }
        }
        if !paths.is_empty() {
            olo_kit::open_with::run(&cmd, kind, paths);
        }
    });
}

/// Empty Trash, asked over the window it was chosen in (`origin`: what it
/// couldn't remove is said over that window too).
pub fn confirm_empty_trash(cx: &mut WindowCx, origin: u64) {
    if !olo_kit::tracker::can_empty_trash() {
        return;
    }
    let _ = open_alert(cx, "Empty Trash", "trash-full", "Are you sure you want to permanently remove all items from the Trash?", &["Cancel", "Empty Trash"], move |choice, _| {
        if *choice == Some(1) {
            ask(FolderAsk::Job { kind: JobKind::EmptyTrash, sources: Vec::new(), dest: None, origin: Some(origin) });
        }
    });
}

/// The buttons of the alert that says what an emptying left: OK, and
/// before it Show Folder where something couldn't be put back (the folder
/// it is in, which the Trash doesn't show).
fn leftovers_buttons(left: &Leftovers) -> &'static [&'static str] {
    if left.show.is_some() { &["Show Folder", "OK"] } else { &["OK"] }
}

/// What an emptying couldn't remove (or a move couldn't let go of), said
/// where the person is looking: a warning alert over the window it was
/// chosen in. (It was a
/// notification: from the app in front that is filed as read, with no
/// banner, so nobody saw it — QA 028.)
pub fn say_leftovers(cx: &mut WindowCx, left: Leftovers) {
    let show = left.show.clone();
    let _ = open_alert(cx, left.title, "warning", &left.message, leftovers_buttons(&left), move |choice, _| {
        if let (Some(0), Some(dir)) = (choice, &show) {
            ask(FolderAsk::Open { path: dir.clone(), from: None });
        }
    });
}

/// [`say_leftovers`] where the window it was chosen in is gone: the
/// program's own alert.
pub fn say_leftovers_alone(left: Leftovers) {
    let show = left.show.clone();
    let _ = open_app_alert(left.title, "warning", &left.message, leftovers_buttons(&left), move |choice| {
        if let (Some(0), Some(dir)) = (choice, &show) {
            ask(FolderAsk::Open { path: dir.clone(), from: None });
        }
    });
}

/// An item's new state on disk (Some(None): gone) by its folder's
/// changes; None if they don't touch it.
pub fn now_on_disk(changes: &[watch::Change], path: &Path, reread: &mut Vec<PathBuf>) -> Option<Option<Entry>> {
    changes.iter().find_map(|c| match c {
        watch::Change::Item { path: p, entry, .. } if p == path => Some(entry.clone()),
        watch::Change::Rescan(d) if path.parent() == Some(d.as_path()) => {
            reread.push(path.to_owned());
            None
        }
        _ => None,
    })
}

fn clipping_file_name(text: &str) -> String {
    // Bound word/character scanning strictly to the characters the filename can
    // actually use (40 chars across up to 6 words) so a single multi-MB word
    // never allocates a multi-MB intermediate string.
    let mut name = String::with_capacity(48);
    let mut words = 0usize;
    let mut in_word = false;
    let mut count = 0usize;
    for ch in text.chars() {
        if ch.is_whitespace() {
            if in_word {
                in_word = false;
                if words >= 6 {
                    break;
                }
            }
            continue;
        }
        if !in_word {
            if words > 0 {
                if count >= 40 {
                    break;
                }
                name.push(' ');
                count += 1;
            }
            words += 1;
            in_word = true;
        }
        if ch != '/' && !ch.is_control() {
            if count >= 40 {
                break;
            }
            name.push(ch);
            count += 1;
        }
    }
    let trimmed = name.trim_matches(['.', ' ']);
    let base = if trimmed.is_empty() { "Clipping" } else { trimmed };
    format!("{base} clipping.txt")
}

fn link_clipping_file_name(url: &str, title: &str) -> String {
    let site = url.split_once("://").map_or(url, |(_, r)| r).split(['/', '?', '#']).next().unwrap_or("").trim_start_matches("www.");
    let words = if title.trim().is_empty() || title.trim() == url { site } else { title };
    let mut name: String = words.chars().filter(|c| *c != '/' && !c.is_control()).take(40).collect();
    name = name.trim_matches(['.', ' ']).to_owned();
    if name.is_empty() {
        name = "Link".into();
    }
    olo_kit::tr!("{} link clipping.txt", name)
}

/// Owned payload handed off from UI paste/drop to the background
/// `tracker-paste` worker without scanning or copying large buffers on the UI
/// looper.
pub enum PendingRemoteSave {
    /// Already-named binary payload (e.g. `image/*` or `named_file`).
    Exact { name: String, data: Vec<u8> },
    /// Raw text clipping bytes (UTF-8 normalization, blank check, and exact
    /// filename generation run on the worker thread; `preview_name` is derived
    /// from at most the first 4 KiB on the UI thread).
    Text { preview_name: String, data: Vec<u8> },
    /// Raw `text/x-moz-url` bytes (decoded on the worker thread).
    MozUrl { preview_name: String, data: Vec<u8> },
}

impl PendingRemoteSave {
    pub fn preview_name(&self) -> &str {
        match self {
            Self::Exact { name, .. } => name,
            Self::Text { preview_name, .. } | Self::MozUrl { preview_name, .. } => preview_name,
        }
    }

    pub fn raw_len(&self) -> usize {
        match self {
            Self::Exact { data, .. } | Self::Text { data, .. } | Self::MozUrl { data, .. } => data.len(),
        }
    }

    /// Resolve final `(filename, bytes)` on the worker thread, returning `None`
    /// for whitespace-only text clippings.
    pub fn materialize(self) -> Option<(String, Vec<u8>)> {
        match self {
            Self::Exact { name, data } => Some((name, data)),
            Self::MozUrl { data, .. } => {
                if let Some((url, title)) = olo_kit_base::files::moz_url(&data) {
                    return Some((link_clipping_file_name(&url, &title), format!("{url}\n").into_bytes()));
                }
                Self::Text { preview_name: String::new(), data }.materialize()
            }
            Self::Text { data, .. } => match String::from_utf8(data) {
                Ok(text) => (!text.trim().is_empty()).then(|| (clipping_file_name(&text), text.into_bytes())),
                Err(err) => {
                    let text = String::from_utf8_lossy(err.as_bytes()).into_owned();
                    (!text.trim().is_empty()).then(|| (clipping_file_name(&text), text.into_bytes()))
                }
            },
        }
    }
}

fn bounded_text_preview_name(data: &[u8]) -> String {
    let prefix = &data[..data.len().min(4096)];
    let sample = String::from_utf8_lossy(prefix);
    clipping_file_name(&sample)
}

/// Prepare a clipboard paste for a remote `rex://` folder without scanning or
/// copying the owned `data` buffer on the UI thread.
pub fn prepare_remote_paste(mime: &str, data: Vec<u8>) -> Option<PendingRemoteSave> {
    if let Some(kind) = mime.strip_prefix("image/") {
        let ext = match kind.trim_start_matches("x-") {
            "jpeg" | "jpg" | "pjpeg" => "jpg",
            "svg+xml" => "svg",
            "vnd.microsoft.icon" | "icon" => "ico",
            other => other,
        };
        let ext: String = ext.chars().filter(|c| c.is_ascii_alphanumeric()).take(8).collect();
        let file_name = olo_kit::tr!("Pasted Picture.{}", if ext.is_empty() { "img" } else { &ext });
        return Some(PendingRemoteSave::Exact { name: file_name, data });
    }
    if mime.starts_with("text/") || mime == "UTF8_STRING" {
        if data.is_empty() {
            return None;
        }
        let preview_name = bounded_text_preview_name(&data);
        return Some(PendingRemoteSave::Text { preview_name, data });
    }
    None
}

fn prepare_remote_drop(mime: &str, data: Vec<u8>) -> Option<PendingRemoteSave> {
    if let Some(name) = olo_kit::dropped::named_file(mime) {
        return Some(PendingRemoteSave::Exact { name, data });
    }
    if data.is_empty() {
        return None;
    }
    if mime == "text/x-moz-url" {
        return Some(PendingRemoteSave::MozUrl { preview_name: "Link clipping.txt".into(), data });
    }
    let preview_name = bounded_text_preview_name(&data);
    Some(PendingRemoteSave::Text { preview_name, data })
}

/// Owned version of [`dropped_into`] so folder drops move `drop.data` into a
/// background remote save job with zero UI-thread payload copy.
pub fn dropped_into_owned(mut drop: Dropped, paths: Vec<PathBuf>, dest: PathBuf, origin: Option<u64>, cx: &mut WindowCx) -> Result<Vec<String>, String> {
    if drop.mime == olo_kit_base::promise::MIME {
        claim_promise(&drop.data, &dest);
        return Ok(Vec::new());
    }
    let wants_link = drop.types.iter().any(|t| t == olo_kit::dnd::LINK_TYPE);
    let is_deskbar_app_link = wants_link && drop.mime == "text/uri-list" && drop.action != DragAction::Ask;
    if !is_deskbar_app_link && (drop.mime != "text/uri-list" || paths.is_empty()) && fs::is_remote(&dest) {
        let data = std::mem::take(&mut drop.data);
        if let Some(save) = prepare_remote_drop(&drop.mime, data) {
            ask(FolderAsk::RemoteSave { dir: dest, save, origin });
        }
        return Ok(Vec::new());
    }
    dropped_into(&drop, paths, dest, origin, cx)
}

/// What was dropped on folder `dest` (in window `origin`, whose `cx`
/// this is) goes into it: files moved or copied (a job), or asked about
/// (a menu where they fell); an application dragged out of Deskbar, a
/// link to it; a picture, a link or text, a file of it. The links made
/// (their names), or why it couldn't be done.
pub fn dropped_into(drop: &Dropped, paths: Vec<PathBuf>, dest: PathBuf, origin: Option<u64>, cx: &mut WindowCx) -> Result<Vec<String>, String> {
    dropped_into_with_job(drop, paths, dest, origin, cx, move |kind, sources, dest| ask(FolderAsk::Job { kind, sources, dest: Some(dest), origin }))
}

/// Handle a drop as in [`dropped_into`], letting the desktop reserve
/// icon positions when a copy or move starts, including from the menu.
pub fn dropped_into_with_job(
    drop: &Dropped,
    paths: Vec<PathBuf>,
    dest: PathBuf,
    origin: Option<u64>,
    cx: &mut WindowCx,
    start: impl Fn(JobKind, Vec<PathBuf>, PathBuf) + 'static,
) -> Result<Vec<String>, String> {
    if drop.mime == olo_kit_base::promise::MIME {
        claim_promise(&drop.data, &dest);
        return Ok(Vec::new());
    }
    let wants_link = drop.types.iter().any(|t| t == olo_kit::dnd::LINK_TYPE);
    // An application dragged out of Deskbar: a link to it, named as
    // the application is.
    if wants_link && drop.mime == "text/uri-list" && drop.action != DragAction::Ask {
        let mut names = Vec::new();
        let mut failed = None;
        for p in &paths {
            match fs::app_link_into(p, &dest) {
                Ok(to) => names.extend(to.file_name().map(|n| n.to_string_lossy().into_owned())),
                Err(e) => {
                    failed = Some(olo_kit::tr!("Couldn’t create a link: {}", e));
                    break;
                }
            }
        }
        ask(FolderAsk::ReloadAll);
        return match failed {
            Some(e) => Err(e),
            None => Ok(names),
        };
    }
    if drop.mime != "text/uri-list" || paths.is_empty() {
        // A file offered by its contents (a picture from a web page),
        // else text or a link: a clipping file, as BeOS made.
        if fs::is_remote(&dest) {
            if let Some(save) = prepare_remote_drop(&drop.mime, drop.data.clone()) {
                ask(FolderAsk::RemoteSave { dir: dest, save, origin });
            }
            return Ok(Vec::new());
        }
        let saved = if let Some(name) = olo_kit::dropped::named_file(&drop.mime) {
            Some(fs::save_new_recorded(&dest, &name, &drop.data))
        } else if let Some((url, title)) = (drop.mime == "text/x-moz-url").then(|| olo_kit_base::files::moz_url(&drop.data)).flatten() {
            Some(fs::link_clipping_recorded(&dest, &url, &title))
        } else {
            let text = String::from_utf8_lossy(&drop.data).into_owned();
            (!text.trim().is_empty()).then(|| fs::clipping_recorded(&dest, &text))
        };
        return match saved {
            Some(Ok(p)) => {
                ask(FolderAsk::Made("Drop".into(), vec![p]));
                ask(FolderAsk::ReloadAll);
                Ok(Vec::new())
            }
            Some(Err(e)) => Err(olo_kit::tr!("Couldn’t save what was dropped: {}", e)),
            None => Ok(Vec::new()),
        };
    }
    // Nothing goes into itself.
    if let Some(p) = paths.iter().find(|p| (fs::is_remote(p) || p.is_dir()) && fs::starts_with_dir(&dest, p)) {
        let name = fs::leaf_name(p);
        return Err(olo_kit::tr!("“{}” can’t go inside itself.", name));
    }
    let any_remote = fs::is_remote(&dest) || paths.iter().any(|p| fs::is_remote(p));
    let job = move |kind: JobKind, mut paths: Vec<PathBuf>, dest: PathBuf| {
        // Both Move Here and a direct move leave files already in this
        // folder out of the job and its desktop placement.
        if kind == JobKind::Move {
            paths.retain(|p| fs::parent_of(p).as_deref() != Some(dest.as_path()));
        }
        if !paths.is_empty() {
            start(kind, paths, dest);
        }
    };
    match drop.action {
        DragAction::Ask => {
            // The menu for a secondary-button drop, where it fell.
            let same = paths.iter().all(|p| fs::parent_of(p).as_deref() == Some(dest.as_path()));
            let mut menu = Menu::new("").item("Move Here", "move").enabled(!same).item("Copy Here", "copy");
            if !any_remote {
                menu = menu.item("Create Link Here", "link");
            }
            let menu = menu.separator().item("Cancel", "cancel");
            menu::context_menu(cx, menu, drop.position, move |cmd, _| {
                let (paths, dest) = (paths.clone(), dest.clone());
                match cmd {
                    "move" => job(JobKind::Move, paths, dest),
                    "copy" => job(JobKind::Copy, paths, dest),
                    "link" if !any_remote => {
                        let mut made = Vec::new();
                        for p in &paths {
                            match fs::link_into(p, &dest) {
                                Ok(link) => made.push(fs::recorded_link(link)),
                                Err(e) => {
                                    let _ = open_app_alert("Tracker", "about", &olo_kit::tr!("Couldn’t create a link: {}", e), &["OK"], |_| {});
                                    break;
                                }
                            }
                        }
                        ask(FolderAsk::Made(if made.len() == 1 { "Create Link" } else { "Create Links" }.into(), made));
                        ask(FolderAsk::ReloadAll);
                    }
                    _ => {}
                }
            });
        }
        DragAction::Move => job(JobKind::Move, paths, dest),
        DragAction::Copy => job(JobKind::Copy, paths, dest),
    }
    Ok(Vec::new())
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq)]
pub struct SavedFolder {
    pub path: PathBuf,
    /// Raw Unix byte fallback when `path` is non-UTF-8.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path_bytes: Option<Vec<u8>>,
    /// Deepest open directory in Column View (independent of active selection),
    /// so in-place upgrades restore open columns even when nothing is selected
    /// inside the deepest pane. Older saved states omit this field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub location: Option<PathBuf>,
    /// Raw Unix byte fallback when `location` is non-UTF-8 (JSON cannot encode
    /// arbitrary `OsStr` bytes in a `PathBuf` string).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub location_bytes: Option<Vec<u8>>,
    pub size: (u32, u32),
    pub view: ViewMode,
    pub sort: (SortKey, bool),
    /// `sort` was chosen (else Olo's own order: as before it was kept).
    #[serde(default)]
    pub own_sort: bool,
    pub selected: Vec<PathBuf>,
    /// Raw Unix byte fallback for any non-UTF-8 entries of `selected`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub selected_bytes: Vec<Vec<u8>>,
}

impl SavedFolder {
    /// Lossless root directory path for upgrade restoration.
    pub fn root_path(&self) -> PathBuf {
        #[cfg(unix)]
        if let Some(bytes) = &self.path_bytes {
            use std::os::unix::ffi::OsStringExt;
            return PathBuf::from(std::ffi::OsString::from_vec(bytes.clone()));
        }
        self.path.clone()
    }

    /// Lossless deepest open directory for Column View restoration.
    pub fn location_path(&self) -> Option<PathBuf> {
        #[cfg(unix)]
        if let Some(bytes) = &self.location_bytes {
            use std::os::unix::ffi::OsStringExt;
            return Some(PathBuf::from(std::ffi::OsString::from_vec(bytes.clone())));
        }
        self.location.clone()
    }

    /// Lossless selected paths for upgrade restoration.
    pub fn selected_paths(&self) -> Vec<PathBuf> {
        let mut out = self.selected.clone();
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStringExt;
            for bytes in &self.selected_bytes {
                out.push(PathBuf::from(std::ffi::OsString::from_vec(bytes.clone())));
            }
        }
        out
    }
}

/// Hidden files are listed (every window's).
pub fn hidden() -> bool {
    shared().hidden.load(Ordering::Relaxed)
}
