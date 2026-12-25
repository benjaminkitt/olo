//! Quick Look: Space on a selected item previews it at once, in a window
//! that follows the selection (arrow keys step through the folder, Space
//! or Escape closes). The previews come from `olo-preview`; this adds the
//! footer (what it is, rotate, pop out to Viewer, Open) and the keys.
//! Rotating a picture (⌘L / ⌘R, or the footer's buttons) saves it at
//! once, as Quick Look does on the Mac; anything more is Viewer's job.

use std::{
    path::PathBuf,
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

use olo_kit::{
    Bounds, Child, ClickEvent, Cx, Element, FocusHandle, FontWeight, InteractiveElement as _, IntoElement as _, KeyDownEvent, Menu, Messenger, MouseButton, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, Painter, ParentElement as _, PathBuilder, Pixels, Point, Styled as _, View, WindowCx, WindowOptions, canvas, div, icons, point, px, size,
    style::{self, Align},
    theme,
    widgets::Button,
};
use olo_kit_base::metrics as m;
pub use olo_preview::edit::EditEvent;
use olo_preview::{
    Body, Item,
    edit::{Editor, Op},
    kit::{PreviewEvent, PreviewView},
};
use olo_theme::mix;

use crate::{
    FolderAsk, ToHub,
    fs::{self, Entry},
    items,
    ops::CancelWake,
    to_hub,
};

/// The bar along the bottom: what the item is, pop out, and Open.
pub const FOOTER: f32 = m::CONTROL_HEIGHT + 2.0 * m::TIGHT + 2.0;

/// Quick Look's window title: `"name — host"` for remote `rex://` items (matching
/// Tracker's folder window tab) and `"name"` for local items.
pub fn window_title(entry: &Entry) -> String {
    match fs::rex_path(&entry.path) {
        Some(rp) if !rp.is_local() => format!("{} — {}", entry.name, rp.host),
        _ => entry.label().to_owned(),
    }
}

/// Quick Look's window: a panel over the window whose selection it shows,
/// never one of Tracker's tabs, so it's as big as what it shows wants.
pub fn window_options(title: String) -> WindowOptions {
    WindowOptions::new(title, 480.0, 360.0).min_size(320.0, 200.0).child().dialog()
}

fn item_at(e: &Entry, local_path: PathBuf) -> Item {
    Item { path: local_path, name: e.label().to_owned(), is_dir: e.is_dir, size: e.size, modified: e.modified, kind: e.kind, icon: items::icon_of(e).to_string() }
}

fn item(e: &Entry) -> Item {
    item_at(e, e.path.clone())
}

/// What Quick Look's window is told.
pub enum QuickMsg {
    /// Another item (of window `.0`'s), in the same window.
    Show(u64, Entry, u64),
    /// A remote file fetched to a local cache copy for preview.
    RemoteReady(u64, Result<PathBuf, String>),
    /// A remote folder listed and converted into a preview body off the UI thread.
    RemoteListing(u64, Result<Body, String>),
    /// The opener label ("Open with …") resolved off the UI thread for `generation`.
    OpenerReady(u64, Option<String>),
    /// A reply from the picture editor for this load generation.
    Edited(u64, EditEvent),
    /// A drag out of it is over.
    DragOver,
    Close,
}

/// Opener labels that need zero filesystem or desktop-entry I/O. Anything else
/// is looked up on a worker thread and applied via [`QuickMsg::OpenerReady`].
fn fast_opener_name(entry: &Entry) -> Option<Option<String>> {
    if entry.broken {
        return Some(None);
    }
    let fmt = entry.mode & 0o170000;
    if fmt != 0 && fmt != 0o100000 && !entry.is_dir {
        return Some(None);
    }
    match entry.kind {
        fs::Kind::Folder => Some(Some("Tracker".into())),
        fs::Kind::Executable | fs::Kind::Application => Some(None),
        _ => None,
    }
}

fn apply_opener_if_current(current_gen: u64, slot: &mut Option<String>, pending: &mut bool, msg_gen: u64, opener: Option<String>) -> bool {
    if msg_gen != current_gen {
        return false;
    }
    let changed = *slot != opener || *pending;
    *slot = opener;
    *pending = false;
    changed
}

/// Pure editability check using `entry`'s already-known kind and extension
/// (never calling `Item::stat` on the UI thread).
fn is_editable_entry(entry: &Entry) -> bool {
    if entry.is_dir || entry.broken || entry.downloading.is_some() || fs::is_remote(&entry.path) || entry.kind != fs::Kind::Image {
        return false;
    }
    olo_preview::edit::save_format(&entry.path).is_some()
}

type OpenerSlot = Arc<(Mutex<(Option<(u64, Entry)>, bool)>, Condvar)>;

/// One bounded single-slot worker per Quick Look window resolving `fs::opener_name`
/// off the UI thread so rapid arrow stepping never accumulates threads.
struct OpenerWorker {
    inner: OpenerSlot,
}

impl OpenerWorker {
    fn new(to: Messenger<QuickMsg>) -> Self {
        let inner = Arc::new((Mutex::new((None::<(u64, Entry)>, false)), Condvar::new()));
        let shared = inner.clone();
        std::thread::spawn(move || {
            let (lock, cv) = &*shared;
            loop {
                let job = {
                    let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
                    loop {
                        if st.1 {
                            return;
                        }
                        if let Some(job) = st.0.take() {
                            break job;
                        }
                        st = cv.wait(st).unwrap_or_else(|e| e.into_inner());
                    }
                };
                let opener = fs::opener_name(&job.1);
                to.send(QuickMsg::OpenerReady(job.0, opener));
            }
        });
        Self { inner }
    }

    fn request(&self, generation: u64, entry: Entry) {
        let (lock, cv) = &*self.inner;
        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
        if !st.1 {
            st.0 = Some((generation, entry));
            cv.notify_one();
        }
    }

    fn cancel_pending(&self) {
        let (lock, _) = &*self.inner;
        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
        st.0 = None;
    }

    fn shutdown(&self) {
        let (lock, cv) = &*self.inner;
        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
        st.0 = None;
        st.1 = true;
        cv.notify_all();
    }
}

impl Drop for OpenerWorker {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// How an entry should be loaded in Quick Look: local files/folders load
/// straight from disk; remote `rex://` items stay pending until Rex fetches
/// them (never invoking local `std::fs` on `rex://…`, which flashed "This
/// file is no longer there." before the remote copy arrived).
#[derive(Debug, Clone, PartialEq, Eq)]
enum LoadSource {
    Local(PathBuf),
    RemoteFile(fs::RexPath),
    RemoteDir(fs::RexPath),
}

fn load_source(entry: &Entry) -> LoadSource {
    if let Some(rp) = fs::rex_path(&entry.path) {
        if let Some(local) = rp.local_path() {
            return LoadSource::Local(local);
        }
        return if entry.is_dir { LoadSource::RemoteDir(rp) } else { LoadSource::RemoteFile(rp) };
    }
    LoadSource::Local(entry.path.clone())
}

fn remote_listing_body(entries: Vec<Entry>) -> Body {
    const MAX_ITEMS: usize = 5000;
    let total = entries.len();
    let mut items: Vec<olo_preview::archive::Item> =
        entries.into_iter().map(|e| olo_preview::archive::Item { name: e.name, is_dir: e.is_dir, size: if e.is_dir { 0 } else { e.size }, mode: e.mode }).collect();
    items.sort_by_cached_key(|a| (!a.is_dir, a.name.to_lowercase()));
    items.truncate(MAX_ITEMS);
    let note = format!("Folder, {total} item{}", if total == 1 { "" } else { "s" });
    Body::Listing { items, note }
}

pub struct QuickLook {
    /// The folder or Find window (or the desktop) whose selection shows.
    pub source: u64,
    pub entry: Entry,
    generation: u64,
    pub preview: Child<PreviewView>,
    /// Cancels any in-flight remote Rex fetch/listing on retarget or window close.
    remote_cancel: Arc<AtomicBool>,
    remote_wake: Arc<CancelWake>,
    /// "Open with …": who opens the entry (looked up once per item on a worker).
    opener: Option<String>,
    /// True while `opener_worker` is resolving the opener for `self.generation`
    /// (suppresses pop-out button jump during initial load and retarget).
    opener_pending: bool,
    opener_worker: OpenerWorker,
    /// Rotating the picture (made at the first turn).
    editor: Option<Editor>,
    /// The entry is a picture that can be written back.
    editable: bool,
    /// The last rotation couldn't be saved.
    failed: Option<String>,
    /// What the picture is ("JPEG image"), kept for the note as it turns.
    what: String,
    /// Its preview has come (or failed): the window's size follows it.
    pub shown: bool,
    awake: bool,
    press: Option<Point<Pixels>>,
    /// Has the keyboard (its keys: Space, Escape, the arrows).
    focus: FocusHandle,
}

impl QuickLook {
    /// Start loading `entry` (`generation` tells its updates apart). The
    /// window shows once its preview has come and it has its size, or
    /// after a moment with a spinner if that is slow.
    pub fn new(source: u64, entry: Entry, generation: u64, cx: &mut Cx<Self>) -> QuickLook {
        cx.hold_commit(olo_preview::SLOW);
        let src = load_source(&entry);
        let preview = match &src {
            LoadSource::Local(local) => {
                let it = item_at(&entry, local.clone());
                cx.new_view(|cx| PreviewView::new(it, generation, false, cx))
            }
            LoadSource::RemoteFile(_) | LoadSource::RemoteDir(_) => {
                let it = item(&entry);
                cx.new_view(|cx| PreviewView::new_pending(it, generation, false, cx))
            }
        };
        cx.subscribe(&preview, |q: &mut QuickLook, e: &PreviewEvent, cx| {
            if *e == PreviewEvent::Shown {
                q.shown = true;
                q.fit(cx);
            }
            cx.invalidate();
        });
        let remote_cancel = Arc::new(AtomicBool::new(false));
        let remote_wake = Arc::new(CancelWake::new());
        Self::spawn_remote(src, generation, remote_cancel.clone(), remote_wake.clone(), cx);
        // Dragging the picture out where it doesn't pan: the file.
        let me = cx.view_ref();
        preview.update(cx, |p, cx| {
            p.quick_look(cx);
            p.image_view().update(cx, move |v, _| {
                v.on_drag_out(move |cx| {
                    me.update(cx, |q, cx| {
                        let d = q.drag(point(px(16.0), px(16.0)));
                        items::start(cx, u64::MAX, d, || QuickMsg::DragOver);
                    });
                })
            });
        });
        let opener_worker = OpenerWorker::new(cx.messenger());
        let (opener, opener_pending) = match fast_opener_name(&entry) {
            Some(v) => (v, false),
            None => {
                opener_worker.request(generation, entry.clone());
                (None, true)
            }
        };
        let editable = is_editable_entry(&entry);
        let focus = FocusHandle::new();
        focus.focus(cx);
        // (A field in the preview gives the keyboard back here.)
        preview.update(cx, {
            let focus = focus.clone();
            move |p, cx| p.keyboard_home(focus, cx)
        });
        QuickLook {
            source,
            entry,
            generation,
            preview,
            remote_cancel,
            remote_wake,
            opener,
            opener_pending,
            opener_worker,
            editor: None,
            editable,
            failed: None,
            what: String::new(),
            shown: false,
            awake: false,
            press: None,
            focus,
        }
    }

    fn spawn_remote(src: LoadSource, generation: u64, cancel: Arc<AtomicBool>, wake: Arc<CancelWake>, cx: &mut Cx<Self>) {
        match src {
            LoadSource::Local(_) => {}
            LoadSource::RemoteFile(rp) => {
                let to = cx.messenger();
                std::thread::spawn(move || {
                    let res = crate::rex::read_to_cache_cancellable(&rp, &cancel, Some(&wake));
                    if !cancel.load(Ordering::Acquire) {
                        to.send(QuickMsg::RemoteReady(generation, res));
                    }
                });
            }
            LoadSource::RemoteDir(rp) => {
                let to = cx.messenger();
                std::thread::spawn(move || {
                    let res = crate::rex::list_cancellable(&rp, false, &cancel, Some(&wake)).map(|list| remote_listing_body(list.entries));
                    if !cancel.load(Ordering::Acquire) {
                        to.send(QuickMsg::RemoteListing(generation, res));
                    }
                });
            }
        }
    }

    /// Show another item in the same window (what's shown stays until it
    /// comes, so stepping through a folder doesn't flash).
    pub fn retarget(&mut self, source: u64, entry: Entry, generation: u64, cx: &mut Cx<Self>) {
        self.remote_cancel.store(true, Ordering::Release);
        self.remote_wake.wake();
        self.remote_cancel = Arc::new(AtomicBool::new(false));
        self.remote_wake = Arc::new(CancelWake::new());
        self.source = source;
        self.generation = generation;
        let src = load_source(&entry);
        match &src {
            LoadSource::Local(local) => {
                let it = item_at(&entry, local.clone());
                self.preview.update(cx, |p, cx| p.retarget(it, generation, cx));
            }
            LoadSource::RemoteFile(_) | LoadSource::RemoteDir(_) => {
                let it = item(&entry);
                self.preview.update(cx, |p, cx| p.begin_pending(it, generation, cx));
                Self::spawn_remote(src, generation, self.remote_cancel.clone(), self.remote_wake.clone(), cx);
            }
        }
        match fast_opener_name(&entry) {
            Some(v) => {
                self.opener_worker.cancel_pending();
                self.opener = v;
                self.opener_pending = false;
            }
            None => {
                // Show neutral "Open" while resolving the new file's opener so
                // a live button never labels an image with the prior file's app.
                self.opener = None;
                self.opener_pending = true;
                self.opener_worker.request(generation, entry.clone());
            }
        }
        // A rotation still being written finishes on its own thread.
        self.editor = None;
        self.failed = None;
        self.editable = is_editable_entry(&entry);
        cx.set_window_title(window_title(&entry));
        self.entry = entry;
        cx.invalidate();
    }

    /// The window takes the size that suits what is shown, within its
    /// screen, and shows (if it was waiting to).
    fn fit(&mut self, cx: &mut Cx<Self>) {
        if !cx.is_fullscreen() {
            let (w, h) = self.ideal_size(screen(cx), cx);
            cx.resize_window(size(px(w as f32), px(h as f32)));
        }
        cx.release_commit();
    }

    /// Turn the picture a quarter and save it in place; the result comes
    /// back to [`QuickLook::edited`].
    pub fn rotate(&mut self, right: bool, cx: &mut Cx<Self>) {
        if !self.editable {
            return;
        }
        if self.editor.is_none() {
            let Some(Body::Image { full, .. }) = self.preview.read(cx).body() else { return };
            let full = *full;
            self.what = self.preview.read(cx).note().split(", ").next().unwrap_or_default().to_owned();
            let (to, generation) = (cx.messenger(), self.generation);
            self.editor = Some(Editor::new(self.entry.path.clone(), (full[0] as u32, full[1] as u32), move |ev| {
                to.send(QuickMsg::Edited(generation, ev));
            }));
        }
        let e = self.editor.as_mut().expect("made");
        e.push(if right { Op::RotateRight } else { Op::RotateLeft });
        self.failed = e.save(self.entry.path.clone()).err().map(|reason| format!("“{}” couldn't be saved: {reason}", self.entry.path.file_name().unwrap_or_default().to_string_lossy()));
        cx.invalidate();
    }

    /// Apply a current editor reply. True when the picture turned.
    fn edited(&mut self, event: EditEvent, cx: &mut Cx<Self>) -> bool {
        let Some(e) = &mut self.editor else { return false };
        e.handle(&event);
        let turned = match event {
            EditEvent::Shown { image, full, .. } => {
                let note = format!("{}, {} × {}", self.what, full[0] as u32, full[1] as u32);
                self.preview.update(cx, |p, cx| p.show_edited(image, full, note, cx));
                true
            }
            EditEvent::Saved { .. } => false,
            EditEvent::SaveFailed { to, reason, .. } => {
                self.failed = Some(format!("“{}” couldn't be saved: {reason}", to.file_name().unwrap_or_default().to_string_lossy()));
                false
            }
            EditEvent::Failed(why) => {
                self.failed = Some(why);
                false
            }
        };
        cx.invalidate();
        turned
    }

    /// A rotation is being worked out or written.
    fn busy(&self) -> bool {
        self.editor.as_ref().is_some_and(|e| e.busy || e.saving)
    }

    /// The window size that suits what is shown, within the screen and
    /// the room a window that fits what it shows has (`screen_room`: past
    /// it, the Frame would scroll it, its picture laid out to nothing).
    pub fn ideal_size(&self, screen: Option<(u32, u32)>, cx: &WindowCx) -> (u32, u32) {
        let p = self.preview.read(cx);
        let (w, h) = p.ideal_size(screen, FOOTER, Some(olo_kit::screen_room()));
        // Room for the note beside the rotate buttons.
        let min = if self.editable && p.is_image() { 460 } else { 0 };
        (w.max(min.min(screen.map_or(u32::MAX, |s| s.0))), h)
    }

    /// Dragging the item out, the pointer `hotspot` into its icon.
    fn drag(&self, hotspot: Point<Pixels>) -> items::Drag {
        let e = &self.entry;
        items::Drag { paths: vec![e.path.clone()], icon: items::icon_of(e).to_owned(), size: 32.0, hotspot, ask: false, name: e.label().to_owned() }
    }

    /// Opens what it shows (a folder's window, a file by what opens its
    /// kind), and goes.
    fn open(&mut self, cx: &mut Cx<Self>) {
        if self.entry.is_dir {
            to_hub(FolderAsk::Open { path: self.entry.path.clone(), from: None });
        } else {
            fs::open(&self.entry);
        }
        cx.close_window();
    }

    fn key_down(&mut self, e: &KeyDownEvent, cx: &mut Cx<Self>) {
        let k = &e.keystroke;
        // A video or a sound: `>` a speed faster, `<` slower (its
        // transport's speed button lists them).
        if let Some(by) = olo_preview::kit::speed_key(k)
            && self.preview.read(cx).playback_rate().is_some()
        {
            self.preview.update(cx, |p, cx| p.step_playback_rate(by, cx));
            cx.stop_propagation();
            return;
        }
        let command = k.modifiers.control || k.modifiers.platform;
        let media = self.preview.read(cx).has_media_time();
        // (Find's field or a table's search has the keyboard: ← → Home and
        // End move in it, ↑ and ↓ do nothing, the page keys still scroll.)
        let field = self.preview.read(cx).field_focused(cx);
        let plain = !command && !k.modifiers.alt && !k.modifiers.shift;
        match k.key.as_str() {
            "space" | "escape" if plain => cx.close_window(),
            "enter" if plain => self.open(cx),
            "up" | "down" if plain && field => {}
            "left" | "right" | "home" | "end" if field => return,
            // A video or a sound: ← and → move its time by 10 s, ↑ and ↓ go
            // to the next file.
            "left" if plain && media => {
                self.preview.update(cx, |p, cx| p.skip(-PreviewView::SKIP_SECS, cx));
            }
            "right" if plain && media => {
                self.preview.update(cx, |p, cx| p.skip(PreviewView::SKIP_SECS, cx));
            }
            // The arrows are Tracker's, whatever is shown: the file before
            // or after. The page keys, Home and End move in what's shown.
            "left" | "up" if plain => to_hub(ToHub::LookStep(-1)),
            "right" | "down" if plain => to_hub(ToHub::LookStep(1)),
            "pageup" | "pagedown" if plain => {
                let forward = k.key == "pagedown";
                self.preview.update(cx, move |p, cx| p.scroll_page(forward, cx));
            }
            "home" | "end" if plain => {
                let end = k.key == "end";
                self.preview.update(cx, move |p, cx| p.scroll_end(end, cx));
            }
            "f" if plain => cx.toggle_fullscreen(),
            "l" | "r" if command => self.rotate(k.key == "r", cx),
            _ => return,
        }
        cx.stop_propagation();
    }
}

impl QuickLook {
    /// Edit's commands, as what it shows has them now.
    fn menus(&self, cx: &WindowCx) -> Vec<Menu> {
        let (text, selected, finding, picture_text) = {
            let p = self.preview.read(cx);
            (p.has_text(), p.has_text_selection(cx), p.finding(cx), p.has_picture_text(cx))
        };
        let mut edit = Menu::new("Edit").item(if selected { "Copy" } else { "Copy File" }, "copy").key("c");
        // (The text in a picture, once read: all of it selected too.)
        if picture_text && !text {
            edit = edit.item("Select All", "select-all").key("a");
        }
        if text {
            edit = edit.item("Select All", "select-all").key("a").separator().find_items(finding);
        }
        let preview = self.preview.read(cx);
        if preview.shows_picture() {
            vec![edit, preview.image_view().read(cx).zoom_menu()]
        } else if let Some(size) = preview.plain_text_size() {
            let view = Menu::new("View")
                .item("Bigger Text", "bigger")
                .key("=")
                .enabled(size < MAX_TEXT)
                .item("Smaller Text", "smaller")
                .key("-")
                .enabled(size > MIN_TEXT)
                .separator()
                .item("Default Text Size", "default-size")
                .key("0")
                .checked(size == style::MONO_SIZE);
            vec![edit, view]
        } else {
            vec![edit]
        }
    }
}

const MIN_TEXT: f32 = 8.0;
const MAX_TEXT: f32 = 48.0;

impl View for QuickLook {
    type Message = QuickMsg;

    fn message(&mut self, message: QuickMsg, cx: &mut Cx<Self>) {
        match message {
            QuickMsg::Show(source, entry, generation) => self.retarget(source, entry, generation, cx),
            QuickMsg::RemoteReady(generation, res) => {
                if generation != self.generation {
                    return;
                }
                match res {
                    Ok(local) => {
                        let it = item_at(&self.entry, local);
                        self.preview.update(cx, |p, cx| p.retarget(it, generation, cx));
                    }
                    Err(why) => {
                        // Show the remote fetch error on the preview card itself
                        // (stopping the loading spinner and emitting Shown to size/commit).
                        self.preview.update(cx, |p, cx| p.show_failed(generation, why, cx));
                    }
                }
                cx.invalidate();
            }
            QuickMsg::RemoteListing(generation, res) => {
                if generation != self.generation {
                    return;
                }
                match res {
                    Ok(body) => {
                        self.preview.update(cx, |p, cx| p.show_body(generation, body, cx));
                    }
                    Err(why) => {
                        self.preview.update(cx, |p, cx| p.show_failed(generation, why, cx));
                    }
                }
                cx.invalidate();
            }
            QuickMsg::OpenerReady(generation, opener) => {
                if apply_opener_if_current(self.generation, &mut self.opener, &mut self.opener_pending, generation, opener) {
                    cx.invalidate();
                }
            }
            QuickMsg::Edited(generation, event) => {
                if generation == self.generation && self.edited(event, cx) {
                    self.fit(cx);
                }
            }
            QuickMsg::DragOver => self.press = None,
            QuickMsg::Close => cx.close_window(),
        }
    }

    fn window_closing(&mut self, cx: &mut Cx<Self>) {
        self.remote_cancel.store(true, Ordering::Release);
        self.remote_wake.wake();
        self.opener_worker.shutdown();
        self.preview.update(cx, |p, cx| p.stop(cx));
        to_hub(ToHub::LookClosed);
    }

    /// Its menu's commands (it has no bar: their keys, the command
    /// palette and agents choose them).
    fn command(&mut self, command: &str, cx: &mut Cx<Self>) -> bool {
        match command {
            // What's selected of a text; with nothing selected (and for
            // a picture, a film, anything else), the file itself, as
            // Tracker's Copy copies it: pasted into a folder it's a copy,
            // into an app that takes files it's the file.
            "copy" => {
                if self.preview.read(cx).has_text_selection(cx) {
                    self.preview.read(cx).copy(cx);
                } else {
                    crate::copy_clip(olo_kit_base::clipboard::files(std::slice::from_ref(&self.entry.path), false));
                }
            }
            "zoom-in" | "zoom-out" | "zoom-100" | "zoom-fit" if self.preview.read(cx).shows_picture() => {
                self.preview.update(cx, |p, cx| p.image_view().update(cx, |v, cx| v.zoom_command(command, cx)));
            }
            "bigger" | "smaller" | "default-size" => {
                let Some(size) = self.preview.read(cx).plain_text_size() else { return false };
                let to = match command {
                    "bigger" => (size + 1.0).min(MAX_TEXT),
                    "smaller" => (size - 1.0).max(MIN_TEXT),
                    _ => style::MONO_SIZE,
                };
                self.preview.update(cx, |p, cx| p.size_text(to, cx));
            }
            "select-all" => self.preview.update(cx, |p, cx| p.select_all(cx)),
            "find" => {
                // (Its window is as wide as what it shows: wide enough
                // for the find bar, while that's open.)
                let had = cx.viewport_size();
                if !cx.is_fullscreen() && f32::from(had.width) < olo_kit::widgets::find_bar::MIN_WIDTH {
                    cx.resize_window(size(px(olo_kit::widgets::find_bar::MIN_WIDTH), had.height));
                }
                self.preview.update(cx, |p, cx| p.open_find(cx));
            }
            "find-again" => self.preview.update(cx, |p, cx| p.find_step(false, cx)),
            "find-previous" => self.preview.update(cx, |p, cx| p.find_step(true, cx)),
            _ => return false,
        }
        cx.invalidate();
        true
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        self.focus.focus_if_none(cx);
        // Edit's commands, with no bar to show them: their keys, the
        // command palette and agents.
        olo_kit::menu::offer(self, cx, |v, cx| v.menus(cx));
        // The screen stays awake while a video plays.
        let playing = self.preview.read(cx).playing_video();
        if playing != self.awake {
            self.awake = playing;
            cx.set_keep_awake(playing);
        }
        let p = theme::palette();
        let label = match &self.opener {
            Some(app) => olo_kit::tr!("Open with {}", app),
            None => "Open".into(),
        };
        // Pop out (to the Viewer) is a square button showing a window with
        // an arrow; rotate left and right are for pictures that can be
        // saved.
        let pw = m::CONTROL_HEIGHT + 4.0;
        // (Not for a broken link or while opener resolution is still in flight.)
        let pop = !self.entry.is_dir && !self.entry.broken && !self.opener_pending && self.opener.as_deref() != Some("Viewer");
        let rotate = self.editable && self.preview.read(cx).is_image();
        let note = match &self.failed {
            Some(why) => why.clone(),
            None if self.busy() => "Rotating…".into(),
            None => self.preview.read(cx).note(),
        };
        let preview = self.preview.read(cx);
        let percent = if preview.shows_picture() {
            let image = preview.image_view().read(cx);
            (!image.fitted()).then(|| format!(" · {}", image.percent()))
        } else {
            None
        };
        let icon = items::icon_of(&self.entry).to_owned();
        let info = canvas(move |g, b| {
            let p = theme::palette();
            // Level with the note's capitals, on the device grid.
            let r = style::snap_centred(g, point(b.left() + px(8.0), b.center().y), 16.0, 16.0);
            icons::paint(g, r, &icon);
            let x = r.right() + px(m::MARK_GAP);
            let note_ink = style::c(olo_theme::readable(mix(p.panel_text, p.panel_background, 0.38), p.panel_background, 4.8));
            // Keep the zoom visible when a long note needs an ellipsis.
            let font = style::ui_font(FontWeight::NORMAL);
            let note = match &percent {
                Some(suffix) => {
                    let space = b.right() - x - style::text_width(suffix.clone(), style::PLAIN_SIZE, font.clone());
                    let start = style::fit(g, note.clone().into(), style::PLAIN_SIZE, &font, space.max(px(0.0)));
                    format!("{start}{suffix}")
                }
                None => note.clone(),
            };
            let at = style::label_fit(g, x, b.center().y, Align::Left, note.clone(), style::PLAIN_SIZE, style::ui_font(FontWeight::NORMAL), note_ink, (b.right() - x).max(px(0.0)));
            olo_kit::agent::record(g, olo_kit::agent::Node::label(note.clone(), at));
        })
        .size_full();
        // The icon is the item: drag it out, as a document's proxy icon.
        let grab = div()
            .absolute()
            .left_0()
            .top_0()
            .bottom_0()
            .w(px(20.0))
            .on_mouse_down(MouseButton::Left, cx.listener(|q: &mut QuickLook, ev: &MouseDownEvent, _| q.press = Some(ev.position)))
            .on_window_mouse_up(cx.listener(|q: &mut QuickLook, _: &MouseUpEvent, _| q.press = None))
            .on_drag_move(cx.listener(|q: &mut QuickLook, ev: &MouseMoveEvent, cx| {
                let Some(at) = q.press.filter(|_| ev.pressed_button == Some(MouseButton::Left)) else { return };
                if (ev.position - at).magnitude() < 3.0 {
                    return;
                }
                q.press = None;
                let d = q.drag(point(px(8.0), px(8.0)));
                items::start(cx, u64::MAX, d, || QuickMsg::DragOver);
            }));
        let mut buttons = div().flex().flex_row().items_center().gap(px(m::SPACING));
        if rotate {
            let mut rot = div().flex().flex_row().items_center().gap(px(m::TIGHT));
            for (right, label, key) in [(false, "Rotate Left", "l"), (true, "Rotate Right", "r")] {
                let key = olo_kit::keys::Shortcut::command(olo_kit::keys::evdev(key)).label();
                let tip = format!("{} ({key})", olo_kit::words::of_text(label));
                rot = rot.child(olo_kit::tip::on(
                    div()
                        .relative()
                        .child(Button::new("").min_width(pw).on_click(cx.listener(move |q: &mut QuickLook, _: &ClickEvent, cx| q.rotate(right, cx))))
                        .child(canvas(move |g, b| rotate_glyph(g, b, right, &theme::palette())).absolute().inset_0()),
                    if right { "rotate-right" } else { "rotate-left" },
                    tip,
                ));
            }
            buttons = buttons.child(rot);
        }
        if pop {
            buttons = buttons.child(olo_kit::tip::on(
                div()
                    .relative()
                    .child(Button::new("").min_width(pw).on_click(cx.listener(|q: &mut QuickLook, _: &ClickEvent, cx| {
                        // (As it is now, on a worker: a link to nothing since
                        // it was listed said so, not handed to Viewer.)
                        fs::open_in_viewer_checked(&q.entry);
                        cx.close_window();
                    })))
                    .child(canvas(|g, b| pop_out_glyph(g, b, &theme::palette())).absolute().inset_0()),
                "pop-out",
                "Open in Viewer",
            ));
        }
        let label_w = style::text_width(label.clone(), style::PLAIN_SIZE, style::ui_font(FontWeight::NORMAL));
        // Its secondary button: Open With ▸ the kind's apps.
        let open_button = div()
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|q: &mut QuickLook, ev: &MouseDownEvent, cx| {
                    let Some(menu) = crate::folder::open_with_menu(std::slice::from_ref(&q.entry)) else { return };
                    let me = cx.view_ref();
                    olo_kit::menu::context_menu(cx, Menu::new("").submenu(menu), ev.position, move |cmd, cx| {
                        let cmd = cmd.to_owned();
                        me.update(cx, move |q, cx| {
                            crate::open_with(&cmd, std::slice::from_ref(&q.entry));
                            cx.close_window();
                        });
                    });
                }),
            )
            .child(Button::new(label).min_width((f32::from(label_w) + 28.0).max(80.0)).on_click(cx.listener(|q: &mut QuickLook, _: &ClickEvent, cx| q.open(cx))));
        buttons = buttons.child(open_button);
        let edge = canvas(move |g, b| {
            style::fill_rect(g, b, style::c(p.panel_background));
            style::hline(g, b.left(), b.right(), b.top(), style::shade(&p, p.panel_background, 1.2));
            let lit = b.top() + style::hairline(g);
            style::hline(g, b.left(), b.right(), lit, style::c(p.shine));
        })
        .absolute()
        .inset_0();
        let footer = div().h(px(FOOTER)).w_full().relative().child(edge).child(
            div()
                .absolute()
                .left(px(m::SPACING))
                .right(px(m::SPACING))
                .top(px(m::TIGHT + 2.0))
                .bottom(px(m::TIGHT))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(m::SPACING))
                .child(div().flex_1().h_full().relative().child(info).child(grab))
                .child(buttons),
        );
        div()
            .size_full()
            .flex()
            .flex_col()
            .track_focus(&self.focus)
            .on_key_down(cx.listener(|q: &mut QuickLook, e: &KeyDownEvent, cx| q.key_down(e, cx)))
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .relative()
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(|q: &mut Self, e: &MouseDownEvent, cx| {
                            let p = q.preview.read(cx);
                            if p.shows_picture() {
                                let mut menu = p.image_view().read(cx).zoom_menu();
                                olo_kit::menu::resolve(std::slice::from_mut(&mut menu), false);
                                olo_kit::menu::context_menu(cx, menu, e.position, olo_kit::menu::on_command);
                            }
                        }),
                    )
                    .child(&self.preview),
            )
            .child(footer)
            .into_any_element()
    }
}

/// A three-quarter circle with an arrowhead, turning left or right.
fn rotate_glyph(window: &mut Painter, r: Bounds<Pixels>, right: bool, p: &olo_theme::Palette) {
    let ink = style::c(p.control_text);
    let o = point(r.center().x, r.center().y + px(0.5));
    let flip = if right { 1.0 } else { -1.0 };
    // From the top, round the far side and back up to the near one.
    let mut path = PathBuilder::stroke(style::hairline(window));
    for k in 0..=24 {
        let a = -std::f32::consts::FRAC_PI_2 - flip * (k as f32 / 24.0) * 1.5 * std::f32::consts::PI;
        let pt = point(o.x + px(5.0 * a.cos()), o.y + px(5.0 * a.sin()));
        if k == 0 { path.move_to(pt) } else { path.line_to(pt) }
    }
    if let Ok(path) = path.build() {
        window.paint_path(path, ink);
    }
    // The arrowhead at the top, pointing the way it turns.
    let tip = point(o.x + px(flip * 2.5), o.y - px(5.0));
    let mut head = PathBuilder::fill();
    head.move_to(point(tip.x - px(flip * 3.0), tip.y - px(3.0)));
    head.line_to(tip);
    head.line_to(point(tip.x - px(flip * 3.0), tip.y + px(3.0)));
    head.close();
    if let Ok(head) = head.build() {
        window.paint_path(head, ink);
    }
}

/// A small window frame with an arrow leaving its top-right corner, its
/// lines on whole device pixels.
fn pop_out_glyph(window: &mut Painter, r: Bounds<Pixels>, p: &olo_theme::Palette) {
    let ink = style::c(p.control_text);
    let o = point(style::snap_coord(window, r.center().x - px(6.0)), style::snap_coord(window, r.center().y - px(5.0)));
    let h = |window: &mut Painter, x0: f32, x1: f32, y: f32| style::hline(window, o.x + px(x0), o.x + px(x1), o.y + px(y), ink);
    let v = |window: &mut Painter, x: f32, y0: f32, y1: f32| style::vline(window, o.x + px(x), o.y + px(y0), o.y + px(y1), ink);
    // The frame, open at the top-right where the arrow leaves.
    v(window, 0.0, 3.0, 12.0);
    h(window, 0.0, 9.0, 11.0);
    v(window, 8.0, 7.0, 12.0);
    h(window, 0.0, 5.0, 3.0);
    // The arrow.
    h(window, 7.0, 12.0, 0.0);
    v(window, 11.0, 0.0, 5.0);
    let w = style::hairline(window);
    window.paint_segment(point(o.x + px(4.0) + w / 2.0, o.y + px(7.0) + w / 2.0), point(o.x + px(11.0) + w / 2.0, o.y + w / 2.0), w, false, ink);
}

/// The screen a window is on (or the smallest, before it's on one).
pub fn screen(cx: &WindowCx) -> Option<(u32, u32)> {
    let size = |b: &Bounds<Pixels>| (f32::from(b.size.width) as u32, f32::from(b.size.height) as u32);
    cx.display_bounds().map(|b| size(&b)).or_else(|| olo_kit::displays().iter().map(size).min_by_key(|a| a.0 * a.1))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::{Kind, Shown};

    fn entry(path: &str, name: &str, is_dir: bool, size: u64) -> Entry {
        Entry {
            path: PathBuf::from(path),
            name: name.to_owned(),
            is_dir,
            is_link: false,
            broken: false,
            size,
            modified: None,
            mode: if is_dir { 0o755 } else { 0o644 },
            kind: if is_dir { Kind::Folder } else { Kind::Text },
            app_icon: None,
            downloading: None,
            leads_out: None,
            ident: None,
            launcher: None,
            shown: Shown::default(),
        }
    }

    /// Ends a test that would wait for ever.
    const HANG_GUARD: std::time::Duration = std::time::Duration::from_secs(75);

    #[test]
    fn quick_look_copies_the_folder_after_showing_selected_text() {
        let _lint = olo_kit::lint::Lint::new();
        let dir = tempfile::tempdir().unwrap();
        let text = dir.path().join("notes.txt");
        let folder = dir.path().join("Folder");
        std::fs::write(&text, "words from the previous file").unwrap();
        std::fs::create_dir(&folder).unwrap();
        let text = entry(text.to_str().unwrap(), "notes.txt", false, 28);
        let folder = entry(folder.to_str().unwrap(), "Folder", true, 0);
        let window = olo_kit::open_window(olo_kit::WindowOptions::new("Quick Look", 480., 320.), move |cx| QuickLook::new(1, text, 1, cx));
        olo_kit::lint::until_drawn(&window, "the plain text", |q, cx| q.preview.read(cx).has_text());

        let (tx, rx) = std::sync::mpsc::channel();
        window.update(move |q, cx| {
            q.command("select-all", cx);
            let label = q.menus(cx)[0].find_action("copy").unwrap().english.clone();
            let text = q.preview.read(cx).selected_text(cx);
            let _ = tx.send((label, text));
            q.retarget(1, folder, 2, cx);
        });
        let (label, text) = rx.recv_timeout(HANG_GUARD).unwrap();
        assert_eq!(label.as_ref(), "Copy");
        assert_eq!(text, "words from the previous file");
        olo_kit::lint::until_drawn(&window, "the folder listing", |q, cx| matches!(q.preview.read(cx).body(), Some(olo_preview::Body::Listing { .. })));

        let (tx, rx) = std::sync::mpsc::channel();
        window.update(move |q, cx| {
            let label = q.menus(cx)[0].find_action("copy").unwrap().english.clone();
            let selected = q.preview.read(cx).has_text_selection(cx);
            q.command("select-all", cx);
            let _ = tx.send((label, selected, q.preview.read(cx).selected_text(cx)));
        });
        let (label, selected, text) = rx.recv_timeout(HANG_GUARD).unwrap();
        window.close();
        assert_eq!(label.as_ref(), "Copy File");
        assert!(!selected && text.is_empty());
    }

    /// Sent after a key, through the app as Quick Look's steps are: every
    /// step the key asked for has reached the app before it.
    struct Heard;

    /// Quick Look's arrows go through Tracker's files whatever is shown (a
    /// picture, a text, a formatted document, a folder's or an archive's
    /// listing, a table). None of those takes the keyboard from Quick
    /// Look, not even when a row or a line is clicked. Page Down, Home and
    /// End move in what's shown. Find's field and a table's search keep
    /// their own keys while they have the keyboard; a press on the rows,
    /// Escape or a step gives it back, and the choice of columns beside
    /// the search leaves the arrows to Quick Look. Another file starts at
    /// its top with none of its rows chosen; a plain text or list shown
    /// again keeps its scroll.
    #[test]
    fn quick_look_arrows_go_through_the_files_and_the_page_keys_move_in_what_is_shown() {
        // (In a program of its own: what Quick Look sends the app reaches
        // it only from a program the test starts, and one runs a process.)
        if olo_kit::lint::own_program("quicklook::tests::quick_look_arrows_go_through_the_files_and_the_page_keys_move_in_what_is_shown").is_some() {
            return;
        }
        let (tx, heard) = std::sync::mpsc::channel();
        let ended = olo_kit::lint::program_that_ends(move |app| {
            olo_kit::message_handler(app, move |message, _| {
                if let Some(ToHub::LookStep(by)) = message.downcast_ref::<ToHub>() {
                    let _ = tx.send(Some(*by));
                } else if message.is::<Heard>() {
                    let _ = tx.send(None);
                }
            });
        });
        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| dir.path().join(name);
        std::fs::write(path("short.txt"), "one\ntwo\n").unwrap();
        std::fs::write(path("long.txt"), (1..=120).map(|i| format!("line {i}\n")).collect::<String>()).unwrap();
        std::fs::write(path("longer.txt"), (1..=150).map(|i| format!("entry {i}\n")).collect::<String>()).unwrap();
        std::fs::write(path("notes.md"), "# Notes\n\nA paragraph.\n").unwrap();
        std::fs::write(path("table.csv"), std::iter::once("name,count\n".to_owned()).chain((1..=100).map(|i| format!("row {i},{i}\n"))).collect::<String>()).unwrap();
        std::fs::create_dir(path("folder")).unwrap();
        for i in 1..=4 {
            std::fs::write(path("folder").join(format!("file {i}.txt")), "x").unwrap();
        }
        let mut picture = png::Encoder::new(std::fs::File::create(path("picture.png")).unwrap(), 4, 4);
        picture.set_color(png::ColorType::Rgba);
        picture.write_header().unwrap().write_image_data(&[128; 64]).unwrap();
        let (cancel, mut progress) = (std::sync::atomic::AtomicBool::new(false), |_: &olo_archive::Progress| {});
        olo_archive::compress(&[path("folder")], olo_archive::Format::Zip, &path("archive.zip"), None, &olo_archive::Control::new(&cancel, &mut progress)).unwrap();
        let at = move |name: &str| {
            let p = path(name);
            let mut e = entry(p.to_str().unwrap(), name, p.is_dir(), 1);
            e.kind = olo_preview::Item::stat(&p).unwrap().kind;
            e
        };
        let first = at("short.txt");
        let window = olo_kit::open_window(olo_kit::WindowOptions::new("Quick Look", 480.0, 320.0), move |cx| QuickLook::new(1, first, 1, cx));
        let generation = std::cell::Cell::new(1);
        // Tracker's selection moving to `name`: shown once it's loaded.
        let show = |name: &str| {
            let (e, g) = (at(name), generation.get() + 1);
            generation.set(g);
            // (Its own body come, not the last file's, which stays shown
            // till it does.)
            window.update(move |q, cx| {
                q.shown = false;
                q.retarget(1, e, g, cx);
            });
            olo_kit::lint::until_drawn(&window, name, move |q, cx| {
                let p = q.preview.read(cx);
                q.shown && p.generation == g && p.body().is_some()
            });
            // (At the size it asked for it.)
            olo_kit::lint::settle(&window);
            println!("shown: {name}");
        };
        // What the app heard from Quick Look as a key was pressed: the
        // steps it asked for.
        type Pressed = Box<dyn FnOnce(&mut olo_kit::WindowCx) -> std::sync::mpsc::Receiver<()> + Send>;
        let ask = |f: Pressed| {
            let (tx, rx) = std::sync::mpsc::channel();
            window.with(move |cx| {
                let _ = tx.send(f(cx));
            });
            rx.recv_timeout(HANG_GUARD).unwrap().recv_timeout(HANG_GUARD).unwrap();
        };
        let steps = || {
            olo_kit::lint::drawn(&window, |_| olo_kit::proxy().send(Heard));
            let steps = std::iter::from_fn(|| heard.recv_timeout(HANG_GUARD).expect("the app heard nothing")).collect::<Vec<isize>>();
            println!("steps: {steps:?}");
            steps
        };
        let press = |key: &'static str| {
            ask(Box::new(move |cx: &mut olo_kit::WindowCx| cx.headless_key(key)));
            steps()
        };
        // (What's pressed is drawn first: a table's rows come a frame after
        // its file.)
        let middle = |name: &'static str| {
            let named = move |n: &olo_kit_base::commands::UiNode| n.name.as_deref().is_some_and(|t| t.starts_with(name)) || n.role == name;
            olo_kit::lint::until_drawn(&window, name, move |_, cx| olo_kit::agent::tree(cx).nodes.iter().any(named));
            let node = olo_kit::lint::nodes(&window).into_iter().find(|n| named(n)).unwrap_or_else(|| panic!("nothing drawn named {name}"));
            olo_kit::point(olo_kit::px(node.x + node.width / 2.0), olo_kit::px(node.y + node.height / 2.0))
        };
        let button = |at, down: bool| ask(Box::new(move |cx: &mut olo_kit::WindowCx| cx.headless_button(at, olo_kit::MouseButton::Left, down)));
        let click = |name: &'static str| {
            let at = middle(name);
            for down in [true, false] {
                button(at, down);
            }
            steps()
        };
        // What the window drew, read once it has drawn all it owes.
        let seen = || olo_kit::lint::drawn(&window, |cx| olo_kit::agent::tree(cx).nodes);
        let drawn = |text: &str| seen().iter().any(|n| n.name.as_deref() == Some(text));
        let field = || seen().into_iter().find(|n| n.role == "TextInput").map(|n| n.value.unwrap_or_default());
        let bar = || seen().into_iter().find(|n| n.role == "ScrollBar" && n.height > n.width).and_then(|n| n.value?.parse::<f32>().ok());

        // Every kind: ↓ the next file, ↑ the one before.
        for name in ["picture.png", "short.txt", "notes.md", "folder", "archive.zip", "table.csv", "long.txt"] {
            show(name);
            assert_eq!((press("down"), press("up")), (vec![1], vec![-1]), "↓ and ↑ on {name}");
        }
        // A text: a line clicked keeps no keyboard. Page Down scrolls,
        // End goes to the foot, and ↓ still steps.
        assert_eq!(click("line 3"), Vec::<isize>::new());
        assert_eq!(press("down"), vec![1], "↓ after a line of the text was clicked");
        assert_eq!((press("pagedown"), drawn("line 1")), (vec![], false), "Page Down on 120 lines");
        assert_eq!((press("end"), drawn("line 120")), (vec![], true), "End on 120 lines");
        assert_eq!(press("down"), vec![1], "↓ at the text's foot");
        // Find has the keyboard: ↓ is nothing, Page Down still scrolls,
        // Escape closes Find and gives the keyboard back.
        assert_eq!((press("home"), drawn("line 1")), (vec![], true));
        window.update(|q, cx| q.preview.update(cx, |p, cx| p.open_find(cx)));
        olo_kit::lint::until_drawn(&window, "Find's field to have the keyboard", |q, cx| q.preview.read(cx).field_focused(cx));
        assert_eq!((press("down"), field()), (vec![], Some(String::new())), "↓ in Find's field");
        assert_eq!((press("pagedown"), drawn("line 1")), (vec![], false), "Page Down in Find's field");
        assert_eq!((press("escape"), field()), (vec![], None), "Escape in Find's field");
        assert_eq!(press("down"), vec![1], "↓ once Find has closed");
        // The next text starts at its top, whatever the last was scrolled
        // to; a plain text shown again keeps its scroll.
        assert_eq!((press("end"), drawn("line 120")), (vec![], true), "End on 120 lines again");
        show("longer.txt");
        assert_eq!((drawn("entry 1"), bar()), (true, Some(0.0)), "the next text after End in the last");
        assert_eq!((press("end"), drawn("entry 150")), (vec![], true), "End on 150 lines");
        show("longer.txt");
        assert!(drawn("entry 150"), "the same text shown again stays at its foot");

        // A folder's listing: a row clicked is chosen and keeps no keyboard.
        show("folder");
        assert_eq!(click("file 2"), Vec::<isize>::new());
        assert!(seen().iter().any(|n| n.role == "Row" && n.selected == Some(true)), "the row clicked is chosen");
        assert_eq!(press("down"), vec![1], "↓ after a row of the listing was clicked");
        let chosen = || seen().into_iter().filter(|n| n.role == "Row" && n.selected == Some(true)).map(|n| n.name).collect::<Vec<_>>();
        // The chosen row pressed again and held while the next listing
        // comes: let go there, it chooses nothing in it.
        let held = middle("file 2");
        button(held, true);
        show("archive.zip");
        button(held, false);
        assert_eq!(chosen(), Vec::<Option<String>>::new(), "the next listing has none of the last one's rows chosen, a press held across");

        // A table: a row clicked, then ↓ steps and Page Down scrolls.
        show("table.csv");
        assert_eq!(click("row 2"), Vec::<isize>::new());
        assert_eq!(press("down"), vec![1], "↓ after a row of the table was clicked");
        assert_eq!(press("pagedown"), Vec::<isize>::new());
        assert!(bar().is_some_and(|at| at > 0.0), "Page Down moved the table's rows: {:?}", bar());
        // Its search, typed in: ↓ is nothing there. A row pressed takes the
        // keyboard back and leaves the rows found as they are.
        assert_eq!(click("TextInput"), Vec::<isize>::new());
        assert_eq!((press("7->7"), press("down"), field()), (vec![], vec![], Some("7".to_owned())), "7 then ↓ in the table's search");
        let found = seen().iter().filter(|n| n.role == "Row").count();
        assert!(found < 30, "the rows with a 7 in them, not all 100: {found}");
        assert_eq!(click("row 7"), Vec::<isize>::new());
        assert_eq!(field(), Some("7".to_owned()), "the search as it was typed");
        assert_eq!(press("down"), vec![1], "↓ after a row was pressed while searching");
        // Escape in the search clears it and lets it go; the next Escape
        // is Quick Look's, and puts it away.
        assert_eq!(click("TextInput"), Vec::<isize>::new());
        assert_eq!((press("escape"), field()), (vec![], Some(String::new())), "Escape in the table's search");
        assert!(seen().iter().filter(|n| n.role == "Row").count() > 30, "every row back");
        assert_eq!(press("down"), vec![1], "↓ once Escape has left the search");
        // Tab from the search to the choice of columns beside it: the
        // arrows are Quick Look's again.
        assert_eq!((click("TextInput"), press("tab")), (vec![], vec![]));
        assert!(seen().iter().any(|n| n.role == "ComboBox" && n.focused), "Tab took the keyboard to the choice of columns");
        assert_eq!(press("down"), vec![1], "↓ on the choice of columns");
        // Shown after another file, the table has no row chosen and starts
        // at its top.
        assert_eq!((click("row 3"), chosen().len()), (vec![], 1), "a row of the table chosen");
        assert_eq!(press("pagedown"), Vec::<isize>::new());
        assert!(bar().is_some_and(|at| at > 0.0), "the table's rows scrolled: {:?}", bar());
        show("long.txt");
        show("table.csv");
        assert_eq!((chosen(), bar()), (vec![], Some(0.0)), "the table shown after another file");
        ask(Box::new(|cx: &mut olo_kit::WindowCx| cx.headless_key("escape")));
        ended.recv_timeout(HANG_GUARD).expect("the second Escape put Quick Look away");
    }

    #[test]
    fn quick_look_never_enlarges_on_zoom_out_and_fits_the_next_file() {
        use olo_preview::{Bitmap, Body};
        let _lint = olo_kit::lint::Lint::new();
        let sample = |name: &str| item(&entry(name, name, false, 1));
        let picture = || Body::Image { image: Arc::new(Bitmap::from_rgba_premultiplied([3200, 1], vec![255; 3200 * 4])), full: [20000.0, 6.0], note: String::new() };
        let window = olo_kit::open_window(olo_kit::WindowOptions::new("Quick Look", 400.0, 300.0), move |cx| {
            let mut v = PreviewView::new_pending(sample("first.png"), 1, false, cx);
            v.quick_look(cx);
            v.show_body(1, picture(), cx);
            v
        });
        let nodes = olo_kit::lint::drawn(&window, |cx| olo_kit::agent::tree(cx).nodes);
        assert!(nodes.iter().any(|n| n.role == "Image" && n.value.as_deref() == Some("2% (fit)")));
        let (tx, rx) = std::sync::mpsc::channel();
        window.update(move |v, cx| {
            let first = v.image_view().update(cx, |view, cx| {
                let dimmed = !view.zoom_menu().find_action("zoom-out").unwrap().enabled;
                view.zoom_command("zoom-out", cx);
                let stayed = view.fitted();
                view.zoom_command("zoom-in", cx);
                (dimmed, stayed, view.scale())
            });
            v.begin_pending(sample("next.png"), 2, cx);
            v.show_body(2, picture(), cx);
            let _ = tx.send((first, v.image_view().read(cx).fitted()));
        });
        let result = rx.recv_timeout(olo_kit::lint::DRAWN_GUARD).unwrap();
        window.close();
        assert_eq!(result, ((true, true, 0.05), true));
    }

    #[test]
    fn quick_look_ignores_picture_replies_from_an_earlier_visit_to_the_same_file() {
        let _lint = olo_kit::lint::Lint::new();
        let dir = tempfile::tempdir().unwrap();
        let picture = |name: &str| {
            let path = dir.path().join(name);
            let mut png = png::Encoder::new(std::fs::File::create(&path).unwrap(), 30, 10);
            png.set_color(png::ColorType::Rgba);
            png.write_header().unwrap().write_image_data(&[128; 30 * 10 * 4]).unwrap();
            let mut e = entry(path.to_str().unwrap(), name, false, 1);
            e.kind = Item::stat(&path).unwrap().kind;
            e
        };
        let (first, other) = (picture("first.png"), picture("other.png"));
        let entry = first.clone();
        let window = olo_kit::open_window(olo_kit::WindowOptions::new("Quick Look", 480.0, 320.0), move |cx| QuickLook::new(1, entry, 1, cx));
        let loaded = |generation| {
            olo_kit::lint::until_drawn(&window, "picture loaded", move |q, cx| {
                let p = q.preview.read(cx);
                q.shown && p.generation == generation && matches!(p.body(), Some(Body::Image { .. }))
            });
        };
        let rotate_and_hold = |times| {
            let (tx, rx) = std::sync::mpsc::channel();
            window.update(move |q, cx| {
                q.editor = Some(Editor::new(q.entry.path.clone(), (30, 10), move |ev| {
                    let _ = tx.send(ev);
                }));
                for _ in 0..times {
                    q.rotate(true, cx);
                }
            });
            let deadline = std::time::Instant::now() + HANG_GUARD;
            let mut replies = Vec::new();
            loop {
                let event = rx.recv_timeout(deadline.saturating_duration_since(std::time::Instant::now())).unwrap();
                let done = matches!(&event, EditEvent::Saved { id, .. } if *id + 1 == times);
                assert!(!matches!(event, EditEvent::Failed(_) | EditEvent::SaveFailed { .. }));
                replies.push(event);
                if done {
                    return replies;
                }
            }
        };
        loaded(1);
        let retired = rotate_and_hold(2);
        window.update(move |q, cx| q.retarget(1, other, 2, cx));
        loaded(2);
        let entry = first.clone();
        window.update(move |q, cx| q.retarget(1, entry, 3, cx));
        loaded(3);
        let current = rotate_and_hold(1);
        let (observed, rx) = std::sync::mpsc::channel();
        window.update(move |q, cx| {
            let shown = |q: &QuickLook, cx: &WindowCx| match q.preview.read(cx).body() {
                Some(Body::Image { full, .. }) => (*full, q.busy()),
                _ => panic!("picture preview expected"),
            };
            for ev in current {
                q.message(QuickMsg::Edited(3, ev), cx);
            }
            let before = shown(q, cx);
            for ev in retired {
                q.message(QuickMsg::Edited(1, ev), cx);
            }
            observed.send((before, shown(q, cx))).unwrap();
        });
        let (current, after_retired) = rx.recv_timeout(HANG_GUARD).unwrap();
        assert_eq!(current, ([10.0, 30.0], false));
        assert_eq!(after_retired, current, "a late rotation must neither replace the picture nor leave it on Rotating");
        window.close();
    }

    #[test]
    fn remote_entries_stay_pending_instead_of_probing_local_disk() {
        let remote_file = entry("rex://dev-box/home/dev/README.md", "README.md", false, 512);
        assert_eq!(load_source(&remote_file), LoadSource::RemoteFile(fs::RexPath::new("dev-box", "/home/dev/README.md")));
        assert_eq!(window_title(&remote_file), "README.md — dev-box");

        let remote_dir = entry("rex://dev-box/home/dev/src", "src", true, 0);
        assert_eq!(load_source(&remote_dir), LoadSource::RemoteDir(fs::RexPath::new("dev-box", "/home/dev/src")));
        assert_eq!(window_title(&remote_dir), "src — dev-box");

        // `rex://local/…` resolves directly to its local path.
        let local_uri = entry("rex://local/etc/hosts", "hosts", false, 128);
        assert_eq!(load_source(&local_uri), LoadSource::Local(PathBuf::from("/etc/hosts")));
        assert_eq!(window_title(&local_uri), "hosts");

        let plain_local = entry("/etc/hosts", "hosts", false, 128);
        assert_eq!(load_source(&plain_local), LoadSource::Local(PathBuf::from("/etc/hosts")));
        assert_eq!(window_title(&plain_local), "hosts");
    }

    #[test]
    fn remote_folder_listing_sorts_dirs_first_and_formats_count() {
        let mut exec = entry("rex://dev-box/home/dev/deploy.sh", "deploy.sh", false, 100);
        exec.mode = 0o755;
        let Body::Listing { items, note } = remote_listing_body(vec![
            exec,
            entry("rex://dev-box/home/dev/src", "src", true, 0),
            entry("rex://dev-box/home/dev/Alpha.md", "Alpha.md", false, 42),
            entry("rex://dev-box/home/dev/docs", "docs", true, 0),
        ]) else {
            panic!("expected Body::Listing");
        };
        let names: Vec<&str> = items.iter().map(|i| i.name.as_str()).collect();
        assert_eq!(names, ["docs", "src", "Alpha.md", "deploy.sh"]);
        assert_eq!(items[3].mode, 0o755);
        assert_eq!(note, "Folder, 4 items");

        let Body::Listing { note: one, .. } = remote_listing_body(vec![entry("rex://dev-box/a", "a", false, 1)]) else {
            panic!("expected Body::Listing");
        };
        assert_eq!(one, "Folder, 1 item");
    }

    #[test]
    fn opener_lookup_is_deferred_for_files_and_guarded_by_generation() {
        let dir = entry("rex://dev-box/home/dev/src", "src", true, 0);
        assert_eq!(fast_opener_name(&dir), Some(Some("Tracker".into())));

        let mut broken = entry("rex://dev-box/home/dev/dangling", "dangling", false, 0);
        broken.broken = true;
        assert_eq!(fast_opener_name(&broken), Some(None));

        let file = entry("rex://dev-box/home/dev/photo.png", "photo.png", false, 128);
        assert_eq!(fast_opener_name(&file), None);

        let mut slot: Option<String> = None;
        let mut pending = true;
        // Stale generation is ignored and keeps pending intact.
        assert!(!apply_opener_if_current(5, &mut slot, &mut pending, 4, Some("StyledEdit".into())));
        assert_eq!(slot, None);
        assert!(pending);
        // Matching generation updates the opener label and clears pending.
        assert!(apply_opener_if_current(5, &mut slot, &mut pending, 5, Some("Viewer".into())));
        assert_eq!(slot.as_deref(), Some("Viewer"));
        assert!(!pending);
        // Redundant same value with pending already cleared reports no change.
        assert!(!apply_opener_if_current(5, &mut slot, &mut pending, 5, Some("Viewer".into())));

        // Pure editability check works without filesystem stat.
        let mut png = entry("/tmp/photo.png", "photo.png", false, 128);
        png.kind = Kind::Image;
        assert!(is_editable_entry(&png));
        let mut svg = entry("/tmp/icon.svg", "icon.svg", false, 128);
        svg.kind = Kind::Image;
        assert!(!is_editable_entry(&svg));
        let mut remote_png = entry("rex://dev-box/home/dev/photo.png", "photo.png", false, 128);
        remote_png.kind = Kind::Image;
        assert!(!is_editable_entry(&remote_png));
        // Active `.crdownload` image download must not be marked editable.
        let mut crdl = entry("/var/tmp/photo.png.crdownload", "photo.png.crdownload", false, 128);
        crdl.kind = Kind::Image;
        crdl.downloading = Some(Some(256));
        assert!(!is_editable_entry(&crdl));
        // Special non-regular file (FIFO) returns Some(None) immediately without invoking worker.
        let mut fifo = entry("/var/tmp/pipe", "pipe", false, 0);
        fifo.mode = 0o010600;
        assert_eq!(fast_opener_name(&fifo), Some(None));
        assert_eq!(crate::fs::opener_name(&fifo), None);
    }
}
