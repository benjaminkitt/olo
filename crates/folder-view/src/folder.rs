//! A folder window: its menu bar, the folder shown as icons, mini icons,
//! a list or columns, and the count along the bottom. Its window's own
//! view, on a looper of its own: it lists its folder (on workers),
//! selects, takes the keyboard, drags out, takes what's dropped on it,
//! edits a name; what opens other windows or changes files it asks of
//! the app ([`crate::FolderAsk`]), which tells it what happened
//! ([`FolderMsg`]).

use std::{
    cell::RefCell,
    collections::BTreeSet,
    path::{Path, PathBuf},
    rc::Rc,
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use olo_kit::{
    Bounds, Child, ClickEvent, CursorStyle, Cx, DropAccept, DropOffer, Dropped, Element, FocusHandle, FontWeight, Hsla, InteractiveElement as _, IntoElement as _, KeyDownEvent, Menu, MenuBar,
    Messenger, Modifiers, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, Painter, ParentElement as _, PathBuilder, Pixels, Point, ScrollHandle, SharedString, Styled as _, View, WindowCx,
    canvas, div, menu, metrics as m, point, px, size,
    style::{self, Align},
    theme,
    widgets::{
        Button, SCROLL_BAR, ScrollView, TextField, TextFieldEvent,
        list::{Cell, Column, ColumnListView, ListModel},
        open_alert, text_field,
    },
};
use olo_kit_base::list::{ListState, Mods, SelectionBand, TypeSelect};
use olo_theme::mix;

use olo_files::progress::CancelWake;

use crate::{
    FolderAsk, JobKind, SavedFolder, ViewMode, WinInfo, ask, columns,
    fs::{self, Entry},
    items::{self, DropTarget, Look, Rename, Spring},
    model::{Loader, Order, Pane, PendingSelection, RexListing, SortKey},
    watch,
};

mod embedded;
use embedded::Hosted;
pub use embedded::NewFolderWindow;

/// How long after a click on a selected item's name editing starts (a
/// double-click within it opens the item instead), as on BeOS.
const EDIT_DELAY: Duration = Duration::from_millis(600);
/// How far a press moves before it's a drag.
const DRAG_SLOP: f32 = 3.0;
/// Navigator bar geometry: 32 pt bar (symmetric 6 pt top/bottom margins around
/// 22 × 20 pt bevelled Back / Forward / Up / Refresh buttons and the sunken
/// path well 6 pt from them, snapping every horizontal edge to whole device
/// pixels at 1×, 1.5×, and 2×).
const NAV_HEIGHT: f32 = 32.0;
const NAV_BTN_W: f32 = 22.0;
const NAV_BTN_H: f32 = 20.0;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum NavBtn {
    Back,
    Forward,
    Up,
    Refresh,
    Home,
    QuickLook,
    Info,
}

/// Delay before showing a pending spinner for a slow inline address submission
/// (fast local lookups finish in < 1 ms without flashing a spinner).
const PATH_PENDING_DELAY: Duration = Duration::from_millis(150);
const PATH_SPINNER_TICK: Duration = Duration::from_millis(60);

/// Inline location edit inside the Navigator bar's path well.
pub(crate) struct PathEdit {
    field: Child<TextField>,
    /// Location the edit began from (so switching views before pressing Enter
    /// resolves relative paths against the folder the user started editing).
    base: PathBuf,
    /// Remote host prefix kept in the left status prefix while editing a
    /// `rex://` path (typing `/other/dir` or `~/other` stays on this host;
    /// typing a full `rex://host/…` or `file://…` switches).
    remote_host: Option<String>,
    /// Inline error shown in red on the focus ring and status bar while keeping
    /// the typed text in place for quick correction.
    error: Option<String>,
    /// True while a submitted target is resolving/verifying on the bounded
    /// per-window resolver worker.
    pending: bool,
    /// A folder already open in another window can change while the
    /// resolver lists it. The reply will tell us its canonical path.
    changed: BTreeSet<PathBuf>,
    /// True once a slow submission has crossed `PATH_PENDING_DELAY`, showing
    /// a neutral ¾-arc spinner inside the well and `"Opening…"` in the count bar.
    pending_shown: bool,
    /// Instant the pending spinner started showing (drives smooth paint-time
    /// rotation via `g.paint_again_within` without a separate UI timer loop).
    pending_since: Option<Instant>,
}

/// Result of resolving a local path submitted in the inline Navigator address
/// bar on a worker thread.
pub enum LocalResolution {
    Dir(PathBuf),
    File { parent: PathBuf, item: PathBuf, hidden: bool },
    Missing,
}

/// Verified destination folder listing fetched on the inline address resolver
/// worker so the window never replaces its current folder until the target can
/// actually be listed. A change during the listing can require a refresh.
pub struct VerifiedListing {
    pub dir: PathBuf,
    pub entries: Vec<Entry>,
    pub sorted_order: crate::model::Order,
    pub free_bytes: Option<u64>,
    pub omitted_names: u64,
    pub host_state: Option<crate::remote::HostState>,
    pub select: Option<PathBuf>,
}

/// Outcome of resolving and verifying a path submitted in the Navigator address bar.
pub enum AddressOutcome {
    Ready(VerifiedListing),
    SelectInCurrent { parent: PathBuf, item: PathBuf },
    HiddenFile(String),
    MissingLocal(PathBuf),
    MissingRemote { host: String, resolved: String },
    Error(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct PathResolveJob {
    edit_gen: u64,
    target: PathBuf,
    hidden: bool,
    current_loc: PathBuf,
    current_healthy: bool,
    allow_same_dir_shortcut: bool,
}

struct InFlightResolve {
    target: PathBuf,
    hidden: bool,
    cancel: Arc<AtomicBool>,
    wake: Arc<CancelWake>,
}

struct PathResolverState {
    in_flight: Option<InFlightResolve>,
    queued: Option<PathResolveJob>,
    closed: bool,
    spawned: bool,
}

type PostResolve = Box<dyn FnOnce(bool) + Send>;
type ResolveRunner = Arc<dyn Fn(PathResolveJob, Arc<AtomicBool>, Arc<CancelWake>) -> Option<PostResolve> + Send + Sync>;

/// One bounded, single-slot inline address resolver per folder window:
/// - Allocates at most one worker thread for the lifetime of the window.
/// - Coalesces duplicate submissions matching the in-flight or queued `(target, hidden)`.
/// - Retains only the newest queued target while a previous call is blocked.
/// - Cancels and wakes in-flight remote Rex calls on re-submission, edit, or close.
pub(crate) struct PathResolver {
    inner: Arc<(Mutex<PathResolverState>, Condvar)>,
    runner: ResolveRunner,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SubmitOutcome {
    Scheduled,
    Coalesced,
}

/// One Open With lookup at a time per window. Newer locations replace
/// the remaining kinds. No work waits behind these lookups on the path
/// resolver, and closing the window drops the queue.
#[derive(Default)]
struct OpenWithQueue(Mutex<Option<BTreeSet<String>>>);

impl OpenWithQueue {
    fn start(self: &Arc<Self>, kinds: BTreeSet<String>) {
        if self.0.lock().unwrap_or_else(|e| e.into_inner()).replace(kinds).is_some() {
            return;
        }
        let queue = Arc::downgrade(self);
        olo_kit::pool::run(move || {
            while let Some(queue) = queue.upgrade() {
                let kind = {
                    let mut pending = queue.0.lock().unwrap_or_else(|e| e.into_inner());
                    let Some(kind) = pending.as_mut().and_then(BTreeSet::pop_first) else {
                        *pending = None;
                        return;
                    };
                    kind
                };
                drop(queue);
                #[cfg(test)]
                tests::pause(&tests::LOOKING_UP_APPS);
                olo_xdg::open::warm([kind]);
            }
        })
        .detach();
    }
}

impl PathResolver {
    fn new(to: Messenger<FolderMsg>) -> Self {
        let apps = Arc::new(OpenWithQueue::default());
        Self::with_runner(move |job, cancel, wake| {
            let apps = apps.clone();
            if let Some(kinds) = apps.0.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
                kinds.clear();
            }
            let (outcome, warm_kinds) = resolve_and_verify(&job, &cancel, &wake);
            let to = to.clone();
            let cancel_post = cancel.clone();
            Some(Box::new(move |has_queued: bool| {
                to.send(FolderMsg::AddressResolved { edit_gen: job.edit_gen, hidden: job.hidden, outcome });
                if !has_queued && !warm_kinds.is_empty() && !cancel_post.load(Ordering::Acquire) {
                    apps.start(warm_kinds);
                }
            }))
        })
    }

    fn with_runner<F>(runner: F) -> Self
    where
        F: Fn(PathResolveJob, Arc<AtomicBool>, Arc<CancelWake>) -> Option<PostResolve> + Send + Sync + 'static,
    {
        Self { inner: Arc::new((Mutex::new(PathResolverState { in_flight: None, queued: None, closed: false, spawned: false }), Condvar::new())), runner: Arc::new(runner) }
    }

    fn submit(&self, job: PathResolveJob) -> SubmitOutcome {
        let (lock, cv) = &*self.inner;
        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
        if st.closed {
            return SubmitOutcome::Coalesced;
        }
        // Coalesce duplicate Enter presses matching an already-queued job.
        if let Some(queued) = &st.queued
            && queued.target == job.target
            && queued.hidden == job.hidden
        {
            return SubmitOutcome::Coalesced;
        }
        // Coalesce duplicate Enter presses for the exact same active target.
        if st.queued.is_none()
            && let Some(active) = &st.in_flight
            && active.target == job.target
            && active.hidden == job.hidden
            && !active.cancel.load(Ordering::Acquire)
        {
            return SubmitOutcome::Coalesced;
        }
        if let Some(active) = &st.in_flight {
            active.cancel.store(true, Ordering::Release);
            active.wake.wake();
        }
        st.queued = Some(job);
        let need_spawn = !st.spawned;
        if need_spawn {
            st.spawned = true;
        }
        cv.notify_one();
        drop(st);
        if need_spawn {
            let shared = self.inner.clone();
            let runner = self.runner.clone();
            std::thread::spawn(move || {
                let (lock, cv) = &*shared;
                loop {
                    let (job, cancel, wake) = {
                        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
                        loop {
                            if st.closed {
                                st.in_flight = None;
                                return;
                            }
                            if let Some(job) = st.queued.take() {
                                let cancel = Arc::new(AtomicBool::new(false));
                                let wake = Arc::new(CancelWake::new());
                                st.in_flight = Some(InFlightResolve { target: job.target.clone(), hidden: job.hidden, cancel: cancel.clone(), wake: wake.clone() });
                                break (job, cancel, wake);
                            }
                            st = cv.wait(st).unwrap_or_else(|e| e.into_inner());
                        }
                    };
                    let post = runner(job, cancel.clone(), wake);
                    let (should_run, has_queued) = {
                        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
                        st.in_flight = None;
                        (!cancel.load(Ordering::Acquire) && !st.closed, st.queued.is_some())
                    };
                    if let Some(finish) = post
                        && should_run
                    {
                        finish(has_queued);
                    }
                }
            });
        }
        SubmitOutcome::Scheduled
    }

    pub(crate) fn cancel_active(&self) {
        let (lock, _) = &*self.inner;
        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
        st.queued = None;
        if let Some(active) = &st.in_flight {
            active.cancel.store(true, Ordering::Release);
            active.wake.wake();
        }
    }

    fn shutdown(&self) {
        let (lock, cv) = &*self.inner;
        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
        st.closed = true;
        st.queued = None;
        if let Some(active) = &st.in_flight {
            active.cancel.store(true, Ordering::Release);
            active.wake.wake();
        }
        cv.notify_all();
    }
}

impl Drop for PathResolver {
    fn drop(&mut self) {
        self.shutdown();
    }
}

static NEXT_RENAME: AtomicU64 = AtomicU64::new(1);

/// What a folder window is told: by its workers, by the app, by itself
/// later.
pub enum FolderMsg {
    /// A folder listed (asked as request `generation`).
    Listed {
        path: PathBuf,
        generation: u64,
        result: Result<Vec<Entry>, String>,
        free_bytes: Option<u64>,
        host_state: Option<crate::remote::HostState>,
        /// Remote folder and number of names the host couldn't show.
        resolved: Option<(PathBuf, u64)>,
    },
    /// Local free space refreshed off the UI thread after listing or incremental
    /// disk changes (`generation` guards against stale directory listings and
    /// `seq` guards single-flight watcher refreshes).
    FreeSpace {
        path: PathBuf,
        generation: Option<u64>,
        seq: Option<u64>,
        free_bytes: Option<u64>,
    },
    /// A new remote folder created off the UI thread, ready to rename in place.
    Created {
        dir: PathBuf,
        result: Result<(PathBuf, Option<Entry>), String>,
    },
    /// A path submitted in the inline Navigator address bar, resolved and
    /// verified (including initial destination listing) on the window's bounded
    /// resolver worker.
    AddressResolved {
        edit_gen: u64,
        hidden: bool,
        outcome: AddressOutcome,
    },
    /// Changes seen on disk.
    Changed(Arc<Vec<watch::Change>>),
    /// List everything again (hidden files shown or not, now).
    Reload(bool),
    /// These, selected (as their listing brings them in).
    Select(Vec<PathBuf>),
    /// Files returned by a completed Rex Undo or Redo.
    ReloadPutBack {
        hidden: bool,
        items: Vec<(PathBuf, PutBackIdentity)>,
    },
    /// Follow the renamed item if the window still shows that selection.
    Renamed {
        attempt: u64,
        old: PathBuf,
        new: PathBuf,
        fuse: Option<Box<fs::FuseFile>>,
    },
    /// Tracker is opening a rename warning or has closed it.
    RenameWarning(bool),
    /// The user dismissed Tracker’s alert for this rename.
    RetryRename {
        attempt: u64,
        path: PathBuf,
        typed: String,
    },
    /// A Rex file link must check this source again, even for an open folder.
    RevealFrom {
        folder: PathBuf,
        host: String,
        files: Vec<PathBuf>,
    },
    /// A rename was refused: the item's name field again, with what was
    /// typed in it.
    EditNameAgain(PathBuf, String),
    /// An Empty Trash chosen here left something: said over this window.
    Leftovers(crate::Leftovers),
    /// Opened from this folder's window: Back goes there.
    CameFrom(PathBuf),
    /// Goes to a folder in this window (a link opened here found one:
    /// `fs::open_files`).
    GoTo(PathBuf),
    /// Empty Trash asked here, as its File menu asks it, for another
    /// program (`olo-tracker --empty-trash`).
    AskEmptyTrash,
    /// Something it shows that isn't its own changed (Undo's name, the
    /// places, a backup's marks, a thumbnail): shown again.
    Refresh,
    /// Quick Look's arrows: the selection a step on, and shown there.
    Step(isize),
    /// What a Paste found on the clipboard, for the folder asked in.
    Pasted(PathBuf, Option<(String, Vec<u8>)>),
    PasteDone(Result<(), String>),
    FilesPasted {
        win: u64,
        from: PathBuf,
        dest: PathBuf,
        /// Its host's, as it was asked ([`crate::Holder::connection_of`]).
        connection: Option<u64>,
        paths: Vec<PathBuf>,
        /// Cut, to be moved.
        cut: bool,
    },
    /// A drag out of it is over.
    DragOver,
    /// Forward (its tab chosen from a notification), with a token.
    Activate(Option<String>),
    Close,
}

/// A view held in a pane of another app's window (the Armada app's file manager over a
/// host's home), not a window of its own: no menu bar of its own (its window's carries
/// what it does), its title and path the window's, and kept within one folder.
#[derive(Clone, Debug, PartialEq)]
pub struct InPane {
    /// The folder it is kept within (`armada://HOST/~`): Home goes there, and an address
    /// elsewhere is said not to be shown here.
    pub within: PathBuf,
    /// `within`'s full path on its host (`/home/sam`): a full path typed inside it is taken
    /// as from it.
    pub within_full: String,
    /// Whether its app changes files there (a new folder, a name, a drop, the Trash):
    /// where not, nothing in the view asks it to.
    pub changes: bool,
    /// Take incoming file copies while all of the other edit commands are off.
    pub incoming_files: bool,
    /// Whether its app shows what is selected there (Quick Look, Get Info).
    pub looks: bool,
    /// Whether its app finds files there (Edit ▸ Find…).
    pub finds: bool,
    /// Its host's name as the person knows it, in the navigator's chip (its address has
    /// the host's id).
    pub host: String,
}

/// What a view held in a pane ([`InPane`]) never asks of its app while it changes nothing.
const PANE_CHANGES: &[&str] = &["new-folder", "rename", "duplicate", "undo", "redo", "trash", "restore", "empty-trash", "cut", "copy", "paste", "paste-into", "go-trash", "upload"];

/// Where a pane's Trash is, in the folder it is kept within (the freedesktop Trash of its
/// host's account).
const PANE_TRASH: &str = ".local/share/Trash/files";

/// What only a window of its own on this computer does (its own windows, this computer's
/// places, Tracker's and Rex's own windows): never asked in a pane.
const PANE_NEVER: &[&str] = &[
    "new",
    "new-window",
    "open-new-window",
    "group-windows",
    "terminal",
    "terminal-selected",
    "rex",
    "rex-selected",
    "go-desktop",
    "go-root",
    "favorite-on",
    "favorite-off",
    "navigator",
    "link",
    "older-versions",
    "remote-delete",
];

type ContextCommand = Rc<dyn Fn(&mut FolderWin, &str, &mut Cx<FolderWin>)>;

/// A file and a folder can have the same path in successive listings.
/// A device and file number from Rex belong to one connection.
#[derive(Clone, PartialEq, Eq)]
pub(super) struct EntryIdentity {
    directory: bool,
    link: bool,
    kind: fs::Kind,
    ident: Option<(u64, u64)>,
    endpoint: Option<Arc<str>>,
}

impl From<&Entry> for EntryIdentity {
    fn from(e: &Entry) -> Self {
        Self { directory: e.is_dir, link: e.is_link, kind: e.kind, ident: e.ident, endpoint: e.shown.rex_endpoint().cloned() }
    }
}

/// Rex supplied these fields when Tracker verified the move.
#[derive(Clone, PartialEq, Eq)]
pub struct PutBackIdentity {
    pub endpoint: Arc<str>,
    pub file: (u64, u64),
    pub changed: Option<(i64, u32)>,
}

impl std::fmt::Debug for PutBackIdentity {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("PutBackIdentity")
    }
}

impl PutBackIdentity {
    pub(super) fn matches(&self, entry: &Entry) -> bool {
        // Older listings can lack the change time. Only a time recorded
        // after the move is comparable because rename changes it.
        entry.shown.rex_endpoint() == Some(&self.endpoint) && entry.ident == Some(self.file) && self.changed.zip(entry.shown.rex_changed()).is_none_or(|(a, b)| a == b)
    }
}

/// The hosted window records the identity from the original listing.
/// Checking a saved selection never needs a second filesystem lookup.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SavedIdentity {
    directory: bool,
    link: bool,
    kind: String,
    ident: (u64, u64),
}

impl SavedIdentity {
    fn of(entry: &Entry) -> Option<Self> {
        // Rex file numbers belong to one host connection.
        if fs::RexPath::is_rex(&entry.path) {
            return None;
        }
        let EntryIdentity { directory, link, kind, ident, .. } = EntryIdentity::from(entry);
        Some(Self { directory, link, kind: kind.name().to_owned(), ident: ident? })
    }

    pub(super) fn matches(&self, entry: &Entry) -> bool {
        let id = EntryIdentity::from(entry);
        id.ident == Some(self.ident) && id.directory == self.directory && id.link == self.link && id.kind.name() == self.kind
    }
}

pub struct FolderWin {
    pub path: PathBuf,
    hosted: Option<Hosted>,
    /// Held in a pane of another app's window, not a window of its own.
    pub pane: Option<InPane>,
    /// The folders it showed, the one it was opened from first, and which
    /// it shows now (Go ▸ Back and Forward, the mouse's back and forward
    /// buttons: in this window, as Haiku's Tracker navigates in one).
    pub history: Vec<PathBuf>,
    pub at: usize,
    pub entries: Vec<Entry>,
    pub view: ViewMode,
    pub list: ListState,
    /// Its folder's order (`sorts`: the one chosen for it, else Olo's).
    pub sort: Order,
    language: &'static str,
    launcher_generation: u64,
    /// Changed on disk while being listed: list again when it lands.
    pub dirty: bool,
    pub error: Option<String>,
    /// The item whose name is being edited in place.
    pub editing: Option<Rename>,
    pub(super) rename_warning: bool,
    edit_row: Option<usize>,
    // Leave the view where the person scrolled until the next edit.
    pub(super) name_changed: bool,
    /// A click on an already-selected item's name starts editing it after
    /// a moment, unless a double-click (open) follows.
    pub pending_edit: Option<(PathBuf, Instant)>,
    /// Column view: the columns after the root, which column has the
    /// keyboard (0 is the root).
    pub panes: Vec<Pane>,
    pub active: usize,
    /// What the columns' scroll last brought into view (active column,
    /// columns, preview): scrolling follows the keyboard only when that
    /// changes.
    pub col_focus: Option<(usize, usize, bool)>,
    /// Whether hidden files are listed (Tracker-wide; kept for new columns).
    pub hidden: bool,
    pub loader: Loader,
    /// Listing requests: the last one made, the one the root waits for,
    /// and how many items the root's listing has found so far.
    pub generation: u64,
    pub root_generation: u64,
    pub loading: bool,
    pub listed: Arc<AtomicU64>,
    /// Items to select once their folder's listing brings them in, by
    /// folder.
    pub pending_select: Vec<(PathBuf, PendingSelection)>,
    /// Selections made in code, to scroll into view: (column, row).
    pub show: Vec<(usize, usize)>,

    /// The app's number for this window.
    pub id: u64,
    /// The window's surface, as last drawn (which workspace it's on),
    /// and its size (kept for an upgrade).
    pub surface: Option<u32>,
    pub size: (u32, u32),
    pub focus: FocusHandle,
    scroll: ScrollHandle,
    geo: RefCell<IconGeo>,
    press: Option<Press>,
    band: Option<(Point<Pixels>, SelectionBand)>,
    /// Where the band reaches now (in the window).
    band_at: Point<Pixels>,
    pub typing: TypeSelect,
    pub spring: Spring,
    /// Where what's dragged over it would go: the column and item it
    /// would be dropped on (None: into the column's folder), if it's
    /// taken there.
    pub dropping: Option<(usize, Option<usize>)>,
    list_model: ListModel,
    pub cols: columns::Cols,
    pub(crate) path_said: bool,
    /// Last location reflected in the window title & agent path (follows
    /// Columns view's deepest open subfolder so tab title and path well agree).
    shown_loc: PathBuf,
    /// The keyboard goes back to the view (a name's edit ended).
    focus_after_edit: bool,
    /// The view the keyboard was last given to.
    focused_view: Option<ViewMode>,
    /// Bumped whenever the items change (`names` follows it).
    pub stamp: u64,
    names: (u64, Rc<[SharedString]>),
    polling: bool,
    /// Free bytes reported by the root folder's last listing worker (local or remote).
    pub free_bytes: Option<u64>,
    pub omitted_names: u64,
    /// Debounce timestamp for async local free-space refreshes after watcher events.
    free_refresh_at: Option<Instant>,
    /// True while a trailing free-space refresh timer is scheduled for bursts of edits.
    free_refresh_pending: bool,
    /// True while a watcher-driven `statvfs` worker is already in flight for this window.
    free_refresh_in_flight: bool,
    /// True when another watcher change arrived while a `statvfs` worker was in flight.
    free_refresh_queued: bool,
    /// Monotonic sequence number for watcher-driven free-space measurements.
    free_refresh_seq: u64,
    /// Connection state of a remote host, shown as the Navigator's live status light.
    pub remote_state: Option<crate::remote::HostState>,
    nav_hover: Option<NavBtn>,
    nav_press: Option<NavBtn>,
    /// Inline address-bar edit in the Navigator path well.
    pub(crate) path_edit: Option<PathEdit>,
    /// Bumped on every submitted inline address or folder change so stale
    /// async path resolution replies are ignored.
    pub(crate) path_edit_gen: u64,
    /// Single-slot bounded worker resolving and verifying inline address edits.
    pub(crate) path_resolver: PathResolver,
    /// What the app was last told of this window.
    told: Option<WinInfo>,
}

/// The icon view's grid as last laid out; with where its content is (in
/// the window: it scrolls) and what of it shows when asked for
/// (`FolderWin::icon_geo`).
#[derive(Default, Clone, Copy)]
struct IconGeo {
    origin: Point<Pixels>,
    view: Bounds<Pixels>,
    cols: usize,
    cell: (f32, f32),
    inset: f32,
    /// From the left to the first column: the room past the columns
    /// shared by both sides in the icon view (`inset` and the rest on the
    /// right, the grid sat off to the left: Gemini's look, 2026-11-28).
    inset_x: f32,
}

impl IconGeo {
    /// Item `i`'s cell, in the window.
    fn cell_at(&self, i: usize) -> Bounds<Pixels> {
        let (c, r) = (i % self.cols.max(1), i / self.cols.max(1));
        Bounds { origin: point(self.origin.x + px(self.inset_x + c as f32 * self.cell.0), self.origin.y + px(self.inset + r as f32 * self.cell.1)), size: size(px(self.cell.0), px(self.cell.1)) }
    }

    /// The item whose cell `p` is in, of `n`.
    fn index_at(&self, p: Point<Pixels>, n: usize) -> Option<usize> {
        let (x, y) = (f32::from(p.x - self.origin.x) - self.inset_x, f32::from(p.y - self.origin.y) - self.inset);
        if x < 0.0 || y < 0.0 || self.cols == 0 {
            return None;
        }
        let (c, r) = ((x / self.cell.0.max(1.0)) as usize, (y / self.cell.1.max(1.0)) as usize);
        (c < self.cols).then_some(r * self.cols + c).filter(|i| *i < n)
    }
}

/// A press in the icon view: where (in the window and the content), with
/// what, on which item, and what it has become.
struct Press {
    at: Point<Pixels>,
    button: MouseButton,
    item: Option<usize>,
    /// The item was selected before (a click then selects it alone, on
    /// release, so a drag takes the whole selection).
    was_selected: bool,
    on_label: bool,
    mods: Modifiers,
    dragging: bool,
    /// The second press of a double click: it opens at its release,
    /// unless dragged.
    opens: bool,
}

pub fn mods(m: &Modifiers) -> Mods {
    Mods { command: m.control || m.platform, shift: m.shift }
}

impl FolderWin {
    pub fn new(id: u64, path: PathBuf, view: ViewMode, hidden: bool, cx: &mut Cx<Self>) -> Self {
        Self::new_for_reveal(id, path, view, hidden, None, cx)
    }

    /// A file link from Rex can name the connection for the initial
    /// listing. Keep only the ordinary path in the window and its history.
    pub fn new_for_reveal(id: u64, path: PathBuf, view: ViewMode, hidden: bool, source: Option<(String, Vec<PathBuf>)>, cx: &mut Cx<Self>) -> Self {
        let loader = Loader { to: cx.messenger() };
        let path_resolver = PathResolver::new(cx.messenger());
        let list_model = ListModel::new(true);
        let sort = crate::sorts::of(&path);
        let mut w = FolderWin {
            history: vec![path.clone()],
            at: 0,
            path,
            entries: Vec::new(),
            view,
            list: ListState { multiple: true, ..Default::default() },
            sort,
            language: olo_kit::words::current().code,
            launcher_generation: olo_xdg::experimental::generation(),
            dirty: false,
            error: None,
            editing: None,
            rename_warning: false,
            edit_row: None,
            name_changed: false,
            pending_edit: None,
            panes: Vec::new(),
            active: 0,
            col_focus: None,
            hidden,
            loader,
            generation: 0,
            root_generation: 0,
            loading: true,
            listed: Arc::default(),
            pending_select: Vec::new(),
            show: Vec::new(),
            id,
            surface: None,
            size: (560, 380),
            focus: FocusHandle::new(),
            scroll: ScrollHandle::new(),
            geo: RefCell::default(),
            press: None,
            band: None,
            band_at: Point::default(),
            typing: TypeSelect::default(),
            spring: Spring::default(),
            dropping: None,
            list_model,
            cols: columns::Cols::default(),
            path_said: false,
            shown_loc: PathBuf::new(),
            focus_after_edit: false,
            focused_view: None,
            stamp: 0,
            names: (u64::MAX, Rc::from(Vec::new())),
            polling: false,
            free_bytes: None,
            omitted_names: 0,
            free_refresh_at: None,
            free_refresh_pending: false,
            free_refresh_in_flight: false,
            free_refresh_queued: false,
            free_refresh_seq: 0,
            remote_state: None,
            nav_hover: None,
            nav_press: None,
            path_edit: None,
            path_edit_gen: 0,
            path_resolver,
            told: None,
            pane: None,
            hosted: None,
        };
        w.request_from(None, source);
        w
    }

    /// A view held in a pane of another app's window ([`InPane`]), at `path`.
    pub fn in_pane(id: u64, path: PathBuf, view: ViewMode, hidden: bool, pane: InPane, cx: &mut Cx<Self>) -> Self {
        let mut w = Self::new(id, path, view, hidden, cx);
        w.pane = Some(pane);
        w
    }

    /// The name the navigator's chip gives the host of `rex`: a pane's host as its window
    /// names it.
    fn host_shown(&self, rex: &fs::RexPath) -> String {
        self.pane.as_ref().map_or_else(|| rex.host.clone(), |p| p.host.clone())
    }

    /// What a pane offers in its window's menu of it (Olo Agent Armada's Files menu): each
    /// item's command `prefix` and the view's own, for the window to hand back to
    /// [`Self::run`]; what it can't do there now dimmed, the view and Show Hidden Files
    /// checked as they are. `upload` puts the window's own items (Upload…) after the
    /// Trash's, and `note` says under the first item that changes files why they're off.
    pub fn pane_menu(&self, title: &str, prefix: &str, upload: impl FnOnce(Menu) -> Menu, note: Option<String>) -> Menu {
        let c = |command: &str| format!("{prefix}{command}");
        let has_sel = !self.current().1.selected.is_empty();
        let one = self.current().1.selected.len() == 1;
        let (changes, looks) = self.pane.as_ref().map_or((false, false), |p| (p.changes, p.looks));
        let dir = self.current_dir();
        let (in_trash, trash_top) = match self.pane_trash() {
            Some(trash) => (fs::starts_with_dir(&dir, &trash), dir == trash),
            None => (false, false),
        };
        let mut menu = Menu::new(title.to_owned()).item("New Folder", c("new-folder")).shift_key("n").enabled(changes && !in_trash);
        if let Some(note) = note {
            menu = menu.note(note);
        }
        menu = menu
            .separator()
            .item("Open", c("open"))
            .key("o")
            .enabled(has_sel)
            .item("Open Parent", c("parent"))
            .key("up")
            .separator()
            .item("Quick Look", c("quick-look"))
            .key("y")
            .enabled(looks && one)
            .item("Get Info", c("info"))
            .key("i")
            .enabled(looks)
            .separator()
            .item("Edit Name", c("rename"))
            .key("e")
            .enabled(changes && one && !in_trash)
            .item("Duplicate", c("duplicate"))
            .key("d")
            .enabled(changes && has_sel && !in_trash)
            .separator();
        menu = if in_trash {
            menu.item("Restore", c("restore")).enabled(changes && has_sel && trash_top).item("Empty Trash…", c("empty-trash")).enabled(changes && olo_kit::tracker::can_empty_trash())
        } else {
            menu.item("Move to Trash", c("trash")).enabled(changes && has_sel)
        };
        upload(menu.separator())
            .separator()
            .item("Back", c("back"))
            .key("[")
            .enabled(self.can_go(-1))
            .item("Forward", c("forward"))
            .key("]")
            .enabled(self.can_go(1))
            .item("Edit Location", c("edit-location"))
            .shift_key("g")
            .item("Home", c("go-home"))
            .item("Trash", c("go-trash"))
            .enabled(changes)
            .separator()
            .item("Icon View", c("view-icons"))
            .key("1")
            .checked(self.view == ViewMode::Icons)
            .enabled(!self.fixed_view())
            .item("Mini Icon View", c("view-mini"))
            .key("2")
            .checked(self.view == ViewMode::MiniIcons)
            .enabled(!self.fixed_view())
            .item("List View", c("view-list"))
            .key("3")
            .checked(self.view == ViewMode::List)
            .enabled(!self.fixed_view())
            .item("Column View", c("view-columns"))
            .key("4")
            .checked(self.view == ViewMode::Columns)
            .enabled(!self.fixed_view())
            .separator()
            .item("Show Hidden Files", c("hidden"))
            .checked(self.hidden)
            .item("Refresh", c("reload"))
    }

    /// Where a pane's Trash is (none where it is no pane, or one that changes nothing).
    pub fn pane_trash(&self) -> Option<PathBuf> {
        let pane = self.pane.as_ref().filter(|p| p.changes)?;
        Some(PANE_TRASH.split('/').fold(pane.within.clone(), |dir, name| fs::join_name(&dir, name)))
    }

    /// Whether Cut, Copy and Paste have something to act on in a pane that changes files, for
    /// its window's Edit menu (whether anything is there to paste is the window's to say).
    /// Nothing is cut from its Trash or pasted there, as its items' own menu has it.
    pub fn pane_clipboard(&self) -> (bool, bool, bool) {
        let takes = self.pane_takes_items();
        let copy = self.pane.as_ref().is_some_and(|p| p.changes) && !self.current().1.selected.is_empty();
        (copy && takes, copy, takes)
    }

    /// Whether the folder a pane shows is one to put items in: any but its Trash's, where an
    /// item goes only by Move to Trash, with the record Restore reads.
    pub fn pane_takes_items(&self) -> bool {
        !self.pane_trash().is_some_and(|trash| fs::starts_with_dir(&self.current_dir(), &trash))
    }

    /// Whether its location is being edited (its Navigator's field takes Edit's commands).
    pub fn editing_location(&self) -> bool {
        self.path_edit.is_some()
    }

    /// Gives the keyboard where a click in it would leave it, once it is drawn: a name's or
    /// the address's field being edited, else List view's list, else the view. For an app
    /// that shows it in another's place (Armada's file managers): the view's own first
    /// element is its root, and the keyboard given there was never its list's (a file shown
    /// selected in the colour of one without the keyboard, the arrows going nowhere).
    pub fn take_keyboard(&mut self, cx: &mut Cx<Self>) {
        if let Some(r) = &self.editing {
            r.field.focus(cx);
        } else if let Some(pe) = &self.path_edit {
            pe.field.focus(cx);
        } else if self.view == ViewMode::List {
            self.list_model.focus(cx);
        } else {
            self.focus.focus(cx);
        }
    }

    /// Whether it has the keyboard where [`Self::take_keyboard`] gives it.
    pub fn has_keyboard(&self, cx: &WindowCx) -> bool {
        if let Some(r) = &self.editing {
            r.field.is_focused(cx)
        } else if let Some(pe) = &self.path_edit {
            pe.field.is_focused(cx)
        } else if self.view == ViewMode::List {
            self.list_model.is_focused(cx)
        } else {
            self.focus.is_focused(cx)
        }
    }

    /// Whether it may ask its app to change files.
    pub fn may_change(&self) -> bool {
        self.pane.as_ref().is_none_or(|p| p.changes)
    }

    pub(crate) fn takes_file_copies(&self) -> bool {
        self.pane.as_ref().is_some_and(|p| p.incoming_files)
    }

    /// A file copy on the surrounding window, into the active folder.
    pub fn window_file_drop(&self, offer: &DropOffer) -> Option<DropAccept> {
        let dir = self.current_dir();
        (self.takes_file_copies() && !self.in_pane_trash(&dir)).then(|| items::incoming_copy(offer, &dir)).flatten()
    }

    /// Whether `path` is in a pane's Trash folder, or is it.
    fn in_pane_trash(&self, path: &Path) -> bool {
        self.pane_trash().and_then(|files| fs::parent_of(&files)).is_some_and(|trash| fs::starts_with_dir(path, &trash))
    }

    /// How what's dragged over item `over` of folder `dir` (or over the folder itself)
    /// would be taken, and the item it would go on. A pane takes its own host's items as
    /// Tracker takes files (moved, or copied with ⌥), and copies of this computer's. Only
    /// Move to Trash puts anything in its Trash, with a record of where it came from.
    pub(crate) fn drop_into(&self, o: &DropOffer, over: Option<(usize, &Entry, bool)>, dir: &Path) -> (Option<DropAccept>, Option<usize>) {
        if self.pane.is_none() {
            return items::item_drop(self.id, o, over, Some(dir));
        }
        let own = self.may_change() && items::of_its_host(o, dir);
        if !own && !self.takes_file_copies() || self.in_pane_trash(dir) || over.is_some_and(|(_, e, _)| e.is_dir && self.in_pane_trash(&e.path)) {
            return (None, None);
        }
        items::item_drop_with(self.id, o, over, Some(dir), !own)
    }

    /// Whether its items are dragged out: not from a pane that changes nothing, whose paths
    /// (`armada://…`) nothing they'd be dropped on knows. A press on a row that moves draws
    /// a band there, as it does past the rows.
    pub(crate) fn drags_out(&self) -> bool {
        self.may_change()
    }

    /// `target` (an address typed) as a pane keeps it: a full path inside its folder taken
    /// as from it; none where it is elsewhere.
    fn within_pane(&self, target: PathBuf) -> Option<PathBuf> {
        let Some(pane) = &self.pane else { return Some(target) };
        let target = match (fs::rex_path(&target), fs::rex_path(&pane.within)) {
            (Some(t), Some(w)) if t.host == w.host && t.scheme == w.scheme && t.path.starts_with('/') => {
                let full = pane.within_full.trim_end_matches('/');
                match t.path.strip_prefix(full) {
                    Some("") => pane.within.clone(),
                    Some(rest) if rest.starts_with('/') => fs::join_name(&pane.within, rest.trim_start_matches('/')),
                    _ => return None,
                }
            }
            _ => target,
        };
        fs::starts_with_dir(&target, &pane.within).then_some(target)
    }

    /// Opened from `from`'s window: Back goes there.
    pub fn came_from(&mut self, from: PathBuf) {
        if self.history.len() == 1 && from != self.path {
            self.history.insert(0, from);
            self.at = 1;
        }
    }

    const HISTORY_LIMIT: usize = 100;

    pub fn can_go(&self, by: isize) -> bool {
        self.at.checked_add_signed(by).is_some_and(|i| i < self.history.len())
    }

    /// Where it is: its folder, or in column view its deepest column's.
    pub fn location(&self) -> PathBuf {
        if self.view == ViewMode::Columns { self.panes.last().map_or_else(|| self.path.clone(), |p| p.path.clone()) } else { self.path.clone() }
    }

    /// A move into another folder by the person (in column view, a column
    /// opened or closed) kept in its history, the places after the one it
    /// was at forgotten, as a browser's. (Ben, 2026-11-07: "in column mode
    /// and go between columns/files the back/forward navigation doesn't
    /// seem to work": only the folder it was opened from was kept.)
    pub fn record_location(&mut self) {
        let here = self.location();
        if self.history.get(self.at) == Some(&here) {
            return;
        }
        self.path_edit_gen = self.path_edit_gen.wrapping_add(1);
        self.path_resolver.cancel_active();
        self.history.truncate(self.at + 1);
        self.history.push(here);
        if self.history.len() > Self::HISTORY_LIMIT {
            self.history.remove(0);
        }
        self.at = self.history.len() - 1;
    }

    /// Back (`by` −1) or Forward (+1) through the places it was: in this
    /// window, the folder it comes back out of selected. In column view,
    /// a place inside its folder is the columns opened down to it.
    pub fn go(&mut self, by: isize, cx: &mut Cx<Self>) {
        let Some(to) = self.at.checked_add_signed(by).filter(|&i| i < self.history.len()) else { return };
        self.end_path_edit(cx);
        let (from, path) = (self.location(), self.history[to].clone());
        self.at = to;
        if self.view == ViewMode::Columns && fs::starts_with_dir(&path, &self.path) {
            if self.editing.is_some() {
                self.end_rename(false, cx);
            }
            self.cols.end_press();
            self.path_edit_gen = self.path_edit_gen.wrapping_add(1);
            self.show_in_columns(&path, &from);
            cx.invalidate();
            return;
        }
        self.show_folder(path.clone(), cx);
        self.select_departed_folder(&from, &path);
    }

    fn select_departed_folder(&mut self, from: &Path, path: &Path) {
        // Back out of a folder inside it: that folder selected (except in
        // column view, where selecting a folder immediately opens its column
        // again and traps navigation).
        if self.view != ViewMode::Columns
            && let Some(segs) = fs::relative_components(from, path)
            && let Some(first) = segs.first()
        {
            self.pending_select.push((path.to_owned(), PendingSelection::Folder(fs::join_os(path, first))));
        }
    }

    /// Column view: the columns opened down to `dir` (inside its folder),
    /// each folder on the way selected in the column before, nothing in
    /// `dir`'s. Columns already showing the way stay; each other opens as
    /// the one before it is listed (`pending_select`).
    fn show_in_columns(&mut self, dir: &std::path::Path, from: &std::path::Path) {
        let Some(segs) = fs::relative_components(dir, &self.path) else { return };
        let mut way = vec![self.path.clone()];
        for c in segs {
            let next = fs::join_os(&way[way.len() - 1], &c);
            way.push(next);
        }
        let kept = self.panes.iter().zip(way.iter().skip(1)).take_while(|(p, d)| p.path == **d).count();
        self.panes.truncate(kept.min(way.len() - 1));
        self.pending_select.clear();
        // Nothing selected in `dir`'s own column, so no column after it:
        // the folder come back out of, selected, would open again (a
        // folder chosen in a column opens the next), as Finder's columns
        // don't.
        let _ = from;
        match way.len() {
            1 => self.list.selected.clear(),
            n => {
                if let Some(p) = self.panes.get_mut(n - 2) {
                    p.list.selected.clear();
                }
            }
        }
        // Keep commands in the last open column. As each listing
        // opens the next column, select_pending moves the focus there.
        self.active = self.panes.len();
        // If the parent has finished listing and no longer contains the
        // next folder, forget the rest of this path. A new folder with
        // the old name must not change the selection.
        for (k, step) in way.windows(2).enumerate() {
            self.pending_select.push((step[0].clone(), PendingSelection::History(step[1].clone())));
            if k <= self.panes.len() {
                self.select_pending(k, true);
                if k == self.panes.len() && !self.pending_select.iter().any(|(dir, _)| *dir == step[0]) {
                    self.active = k;
                    break;
                }
            }
        }
    }

    /// Show `path` in this window: listed afresh, sorted as it's sorted,
    /// nothing selected, the window titled for it.
    fn show_folder(&mut self, path: PathBuf, cx: &mut Cx<Self>) {
        self.omitted_names = 0;
        let same_remote_host = fs::rex_path(&self.path).zip(fs::rex_path(&path)).is_some_and(|(a, b)| a.same_host(&b));
        if !fs::is_remote(&path) {
            let places = path.clone();
            std::thread::spawn(move || crate::visited(&places));
            self.free_bytes = None;
            self.remote_state = None;
        } else {
            self.free_bytes = None;
            if !same_remote_host {
                self.remote_state = None;
            }
        }
        self.sort = crate::sorts::of(&path);
        self.path = path;
        self.entries.clear();
        self.list = ListState { multiple: true, ..Default::default() };
        self.list_model.state_mut().selected.clear();
        self.error = None;
        if self.editing.take().is_some() || self.path_edit.take().is_some() {
            self.focus_after_edit = true;
        }
        self.pending_edit = None;
        self.path_edit_gen = self.path_edit_gen.wrapping_add(1);
        self.path_resolver.cancel_active();
        self.cols.end_press();
        self.panes.clear();
        self.active = 0;
        self.col_focus = None;
        self.pending_select.clear();
        self.show.clear();
        self.scroll.set_offset(cx, Point::default());
        self.path_said = false;
        self.request(None);
        cx.invalidate();
    }

    /// Opens `e`: a folder in this window (`go_to`), a file by what opens
    /// its kind.
    pub fn open(&mut self, e: &Entry, cx: &mut Cx<Self>) {
        if e.is_link {
            let from = fs::OpenedFrom { win: self.id, path: self.path.clone(), folders: 0 };
            fs::open_files(std::slice::from_ref(e), Some(from));
        } else if e.is_dir {
            self.go_to(e.path.clone(), None, cx);
        } else {
            fs::open(e);
        }
    }

    /// Goes to folder `path` in this window (Ben, 2026-11-25: "when
    /// opening a folder it shouldn't open it in a new window it should
    /// take you to that folder in the current window you open it from"),
    /// where BeOS's Tracker opened a window a folder: a new place in its
    /// history, so Back comes back to where it was. `select`: what is
    /// selected there once it is listed (Open Parent: the folder it came
    /// out of). File ▸ New Window and Open in New Window still give a
    /// window of its own.
    pub fn go_to(&mut self, path: PathBuf, select: Option<PathBuf>, cx: &mut Cx<Self>) {
        if path == self.location() {
            return;
        }
        self.record_location();
        self.history.truncate(self.at + 1);
        self.history.push(path.clone());
        self.at = self.history.len() - 1;
        self.show_folder(path.clone(), cx);
        if let Some(select) = select {
            self.pending_select.push((path, PendingSelection::Items(vec![select])));
        }
    }

    /// Goes up one folder (Open Parent / Navigator Up button). In column view,
    /// closes the deepest open child column if one is open, or ascends Column 0
    /// to its parent WITHOUT re-selecting the child folder (selecting a folder
    /// in column view calls `follow()` and immediately re-opens that child
    /// column, trapping Up in an infinite loop).
    pub fn go_parent(&mut self, cx: &mut Cx<Self>) {
        self.end_path_edit(cx);
        match plan_parent(self.view, &self.path, self.panes.last().map(|p| p.path.as_path())) {
            ParentAction::PopPane => {
                if self.editing.is_some() {
                    self.end_rename(false, cx);
                }
                self.cols.end_press();
                self.record_location();
                self.panes.pop();
                let last = self.panes.len();
                if last > 0 {
                    self.panes[last - 1].first = false;
                }
                let parent_dir = self.column_at(last).0.to_owned();
                self.column_at(last).2.selected.clear();
                self.active = last;
                let kept: Vec<PathBuf> = self.watched().map(Path::to_owned).collect();
                retain_pending_after_pop(&mut self.pending_select, &kept, &parent_dir);
                self.path_edit_gen = self.path_edit_gen.wrapping_add(1);
                self.path_resolver.cancel_active();
                self.record_location();
                cx.invalidate();
            }
            ParentAction::GoTo { dir, select } => self.go_to(dir, select, cx),
            ParentAction::AtRoot => {}
        }
    }

    /// Starts editing the Navigator address bar inline in place of the display
    /// path well, pre-filled with the current location (selected for quick
    /// replacement or editing).
    pub(crate) fn begin_path_edit(&mut self, cx: &mut Cx<Self>) {
        if self.hosted.is_some() && !self.can_edit_location() {
            return;
        }
        self.pending_edit = None;
        self.path_edit_gen = self.path_edit_gen.wrapping_add(1);
        self.path_resolver.cancel_active();
        if self.editing.is_some() {
            self.leave_rename(cx);
        }
        self.cancel_rename_reply();
        if let Some(pe) = &mut self.path_edit {
            pe.error = None;
            pe.pending = false;
            pe.pending_shown = false;
            let len = pe.field.read(cx).text().len();
            pe.field.update(cx, move |f, cx| f.set_selection(0..len, cx));
            pe.field.focus(cx);
            cx.invalidate();
            return;
        }
        let loc = self.location();
        let (remote_host, initial) = match fs::rex_path(&loc) {
            Some(rex) => (Some(self.host_shown(&rex)), rex.path),
            None => (None, fs::display_path(&loc)),
        };
        let len = initial.len();
        let field = text_field(cx, |f| f.keeps_enter().font_size(style::SMALL_SIZE).name("Location").with_text(initial));
        field.update(cx, move |f, cx| f.set_selection(0..len, cx));
        field.focus(cx);
        cx.subscribe(&field, |f: &mut FolderWin, e: &TextFieldEvent, cx| match e {
            TextFieldEvent::Entered => f.commit_path_edit(cx),
            TextFieldEvent::Changed => {
                f.path_edit_gen = f.path_edit_gen.wrapping_add(1);
                f.path_resolver.cancel_active();
                if let Some(pe) = &mut f.path_edit {
                    let had_state = pe.error.take().is_some() || pe.pending || pe.pending_shown;
                    pe.pending = false;
                    pe.pending_shown = false;
                    if had_state {
                        cx.invalidate();
                    }
                }
            }
            TextFieldEvent::Typed(_) => {}
        });
        self.path_edit = Some(PathEdit { field, base: loc, remote_host, error: None, pending: false, changed: BTreeSet::new(), pending_shown: false, pending_since: None });
        cx.invalidate();
    }

    /// Leaves inline address-bar editing without navigating, returning keyboard
    /// focus to the folder view.
    pub(crate) fn end_path_edit(&mut self, cx: &mut Cx<Self>) {
        self.end_path_edit_inner(true, cx);
    }

    /// Leaves inline address-bar editing when focus moves away (e.g. via Tab
    /// or clicking toolbar buttons): restores List View focus if focus landed
    /// on the window root, while leaving focus on any newly focused control.
    fn end_path_edit_from_blur(&mut self, cx: &mut Cx<Self>) {
        let restore = self.view == ViewMode::List && self.focus.is_focused(cx);
        self.end_path_edit_inner(restore, cx);
    }

    fn end_path_edit_inner(&mut self, restore_focus: bool, cx: &mut Cx<Self>) {
        if self.path_edit.take().is_some() {
            self.path_edit_gen = self.path_edit_gen.wrapping_add(1);
            self.path_resolver.cancel_active();
            if restore_focus {
                self.focus_after_edit = true;
            }
            cx.invalidate();
        }
    }

    fn set_path_edit_error(&mut self, message: String, cx: &mut Cx<Self>) {
        if let Some(pe) = &mut self.path_edit {
            pe.pending = false;
            pe.pending_shown = false;
            pe.error = Some(message);
            pe.field.focus(cx);
            cx.invalidate();
        } else {
            self.error(message, cx);
        }
    }

    /// Navigates this window to the path typed in the inline Navigator address
    /// bar via this window's single bounded resolver worker: resolves and lists
    /// the destination off the UI thread before replacing the current folder,
    /// keeping the old folder and typed text intact on failure.
    fn commit_path_edit(&mut self, cx: &mut Cx<Self>) {
        self.submit_path_edit(true, cx);
    }

    fn submit_path_edit(&mut self, allow_same_dir_shortcut: bool, cx: &mut Cx<Self>) {
        let Some((raw, base)) = self.path_edit.as_ref().map(|pe| (pe.field.read(cx).text().to_owned(), pe.base.clone())) else { return };
        if raw.trim().is_empty() {
            self.end_path_edit(cx);
            return;
        }
        let loc = self.location();
        let Some(target) = resolve_address_input(&raw, &base) else {
            self.set_path_edit_error("That isn’t a valid location.".into(), cx);
            return;
        };
        let Some(target) = self.within_pane(target) else {
            self.set_path_edit_error(olo_kit::tr!("Only your home on this host can be shown here.").to_owned(), cx);
            return;
        };
        if target == loc && self.error.is_none() {
            self.end_path_edit(cx);
            return;
        }
        let next_gen = self.path_edit_gen.wrapping_add(1);
        let active_loading = match self.active_pane() {
            Some(p) => p.loading,
            None => self.loading,
        };
        let job = PathResolveJob { edit_gen: next_gen, target, hidden: self.hidden, current_loc: loc, current_healthy: self.error.is_none() && !active_loading, allow_same_dir_shortcut };
        if allow_same_dir_shortcut {
            if self.path_resolver.submit(job) == SubmitOutcome::Coalesced {
                return;
            }
        } else {
            self.path_resolver.cancel_active();
            self.path_resolver.submit(job);
        }
        self.path_edit_gen = next_gen;
        if let Some(pe) = &mut self.path_edit {
            pe.error = None;
            pe.pending = true;
            pe.changed.clear();
            pe.pending_shown = false;
            pe.pending_since = None;
        }
        cx.after_do(PATH_PENDING_DELAY, move |f, cx| f.show_path_pending(next_gen, cx));
        cx.invalidate();
    }

    fn show_path_pending(&mut self, edit_gen: u64, cx: &mut Cx<Self>) {
        let Some(pe) = &mut self.path_edit else { return };
        if self.path_edit_gen != edit_gen || !pe.pending {
            return;
        }
        pe.pending_shown = true;
        pe.pending_since = Some(Instant::now());
        cx.invalidate();
    }

    /// Transition cleanly to a destination folder that was already listed on the
    /// address resolver worker (avoiding a duplicate `list` / `readdir`).
    fn apply_verified_listing(&mut self, mut v: VerifiedListing, cx: &mut Cx<Self>) {
        let same_loc = v.dir == self.location();
        if same_loc && self.error.is_none() && v.select.is_none() {
            self.end_path_edit(cx);
            return;
        }
        let order = crate::sorts::of(&v.dir);
        if fs::refresh_launchers(&mut v.entries) || v.sorted_order != order {
            // Another window changed the order since the listing. Keep
            // the old location until the sorted result is still current.
            let (edit_gen, hidden) = (self.path_edit_gen, self.hidden);
            cx.work(
                move || {
                    #[cfg(test)]
                    tests::pause(&tests::REORDERING);
                    crate::model::sort_entries(&mut v.entries, order);
                    v.sorted_order = order;
                    AddressOutcome::Ready(v)
                },
                move |outcome| FolderMsg::AddressResolved { edit_gen, hidden, outcome },
            );
            return;
        }
        let dir = v.dir;
        if !same_loc {
            self.record_location();
            self.history.truncate(self.at + 1);
            self.history.push(dir.clone());
            self.at = self.history.len() - 1;
        }
        if !fs::is_remote(&dir) {
            let places = dir.clone();
            std::thread::spawn(move || crate::visited(&places));
        }
        self.sort = order;
        self.path = dir;
        self.stamp += 1;
        self.generation += 1;
        self.root_generation = self.generation;
        self.loading = false;
        self.dirty = false;
        self.error = None;
        self.free_bytes = v.free_bytes;
        self.omitted_names = v.omitted_names;
        self.remote_state = v.host_state;
        if self.path_edit.as_ref().is_some_and(|edit| edit.changed.contains(&self.path)) {
            // The shared watch stays in place, so there won't be another
            // Watched message to catch a change since this listing.
            self.request(None);
        } else if !fs::is_remote(&self.path) && self.free_bytes.is_none() {
            let dir_for_space = self.path.clone();
            let gen_for_space = self.root_generation;
            let to = self.loader.to.clone();
            std::thread::spawn(move || {
                let free_bytes = fs::folder_free_bytes(&dir_for_space);
                to.send(FolderMsg::FreeSpace { path: dir_for_space, generation: Some(gen_for_space), seq: None, free_bytes });
            });
        }
        self.entries = v.entries;
        self.list = ListState { multiple: true, ..Default::default() };
        self.list_model.state_mut().selected.clear();
        if self.editing.take().is_some() || self.path_edit.take().is_some() {
            self.focus_after_edit = true;
        }
        self.pending_edit = None;
        self.path_edit_gen = self.path_edit_gen.wrapping_add(1);
        self.path_resolver.cancel_active();
        self.cols.end_press();
        self.panes.clear();
        self.active = 0;
        self.col_focus = None;
        self.pending_select.clear();
        self.show.clear();
        self.scroll.set_offset(cx, Point::default());
        self.path_said = false;
        if let Some(item) = v.select {
            self.select_paths(std::slice::from_ref(&item));
        }
        cx.invalidate();
    }

    fn error(&self, message: String, cx: &mut Cx<Self>) {
        // (In a pane, its app's status line says it: the window isn't Tracker's.)
        if self.pane.is_some() {
            return ask(FolderAsk::Said(message));
        }
        let _ = open_alert(cx, "Tracker", "warning", &message, &["OK"], |_, _| {});
    }

    // A click, navigation or a focus change can end editing without
    // an explicit Return. Dismiss an unchanged rejected name quietly.
    pub(super) fn leave_rename(&mut self, cx: &mut Cx<Self>) {
        let commit = self.editing.as_ref().is_some_and(|r| !r.retry_unchanged(cx));
        self.end_rename(commit, cx);
    }

    /// Ends editing a name: renamed to what's in the field (`commit`), or
    /// left as it was.
    pub fn end_rename(&mut self, commit: bool, cx: &mut Cx<Self>) {
        let Some(r) = self.editing.take() else { return };
        if commit && !r.target_changed() {
            let rex = fs::RexPath::is_rex(&r.path);
            if !rex && fs::is_remote(&r.path) {
                let name = r.text(cx);
                ask(FolderAsk::Rename { win: Some(self.id), path: r.path, name });
            } else if let Some(name) = r.changed_text(cx) {
                let attempt = NEXT_RENAME.fetch_add(1, Ordering::Relaxed);
                let typed = name.trim();
                let (entries, list) = self.current();
                if let Some(entry) = list.single().and_then(|row| entries.get(row))
                    && entry.path == r.path
                    && (rex || r.ident.is_some() && r.ident == entry.ident)
                {
                    let dir = self.current_dir();
                    let ident = entry.ident;
                    let rex = rex.then(|| {
                        Box::new(RexListing {
                            generation: self.active_pane().map_or(self.root_generation, |p| p.generation),
                            endpoint: entry.shown.rex_endpoint().cloned(),
                            changed: entry.shown.rex_changed(),
                            link: entry.is_link,
                            directory: entry.is_dir,
                            checking: false,
                        })
                    });
                    self.pending_select.retain(|(d, _)| *d != dir);
                    self.pending_select.push((dir, PendingSelection::Rename { attempt, old: r.path.clone(), typed: typed.to_owned(), ident, rex, new: None, fuse: None }));
                }
                if rex {
                    crate::holder().rename_remote(self.id, r.path, name, attempt);
                } else {
                    let expected = r.ident.filter(|&(_, ino)| ino != 0);
                    crate::holder().rename_listed(self.id, r.path, name, attempt, expected, r.edits_label);
                }
            }
        }
        // The keyboard back to the view.
        self.focus_after_edit = true;
        cx.invalidate();
    }

    // A watch can remove the old row before the worker answers.
    // Only a matching, still pending edit may select or reopen a name.
    fn rename_reply(&mut self, attempt: u64, old: &Path, new: Option<PathBuf>, retry: Option<&str>, fuse: Option<Box<fs::FuseFile>>) -> bool {
        let Some(i) = self.pending_select.iter().position(|(_, request)| matches!(request, PendingSelection::Rename { attempt: sent, old: path, new: None, .. } if *sent == attempt && path == old))
        else {
            return false;
        };
        let (dir, PendingSelection::Rename { old, typed, ident, mut rex, .. }) = self.pending_select.remove(i) else { unreachable!() };
        if self.editing.is_some() || self.pending_edit.is_some() || self.path_edit.is_some() || dir != self.current_dir() {
            return false;
        }
        let (entries, list) = self.current();
        let still_selected = list.selected.len() == 1 && list.selected.first().and_then(|&i| entries.get(i)).is_some_and(|e| e.path == old && e.ident == ident);
        if let Some(source) = rex.as_mut() {
            let (generation, loading) = self.active_pane().map_or((self.root_generation, self.loading), |p| (p.generation, p.loading));
            let Some(entry) = list.single().and_then(|row| entries.get(row)) else { return false };
            if !still_selected
                || loading
                || source.generation != generation
                || self.remote_state != Some(crate::remote::HostState::Connected)
                || entry.shown.rex_endpoint() != source.endpoint.as_ref()
                || entry.is_link != source.link
                || entry.is_dir != source.directory
            {
                return false;
            }
            if let Some(new) = &new {
                if source.checking || fs::parent_of(new).as_ref() != Some(&dir) {
                    return false;
                }
            } else if ident.is_none()
                || source.endpoint.as_ref().is_none_or(|id| id.is_empty() || id.contains("|unverified"))
                || source.changed.is_none()
                || source.changed != entry.shown.rex_changed()
            {
                // A refused rename leaves ctime alone. A different file
                // can reuse the same name and inode before the reply.
                return false;
            } else if let Some(retry) = retry {
                // The host could have replaced the file while the warning
                // was open. Check the same column once after dismissal.
                if source.checking {
                    return false;
                }
                let Some(column) = self.column_of(&dir) else { return false };
                self.request(column.checked_sub(1));
                source.generation = self.generation;
                source.checking = true;
                self.pending_select.push((dir, PendingSelection::Rename { attempt, old, typed: retry.to_owned(), ident, rex, new: None, fuse: None }));
                return false;
            }
        }
        let removed = new.is_some() && list.selected.is_empty() && (new.as_ref() == Some(&old) || !entries.iter().any(|e| e.path == old));
        if !still_selected && !removed {
            return false;
        }
        if new.is_some() {
            let Some(k) = self.column_of(&dir) else { return false };
            self.pending_select.push((dir, PendingSelection::Rename { attempt, old, typed, ident, rex, new, fuse }));
            self.select_pending(k, false);
        }
        true
    }

    fn retry_name(&mut self, path: &Path, typed: String, cx: &mut Cx<Self>) {
        self.edit_name(path, cx);
        if let Some(r) = self.editing.as_mut().filter(|r| r.path == path) {
            r.retry(typed, cx);
        }
    }

    // A delayed click and an open name field belong to the item in the
    // active folder. A refresh can replace it or close its whole column.
    pub(super) fn rename_target(&self) -> Option<EntryIdentity> {
        let path = self.editing.as_ref().map(|r| &r.path).or_else(|| self.pending_edit.as_ref().map(|(path, _)| path))?;
        self.current().0.iter().find(|e| &e.path == path).map(EntryIdentity::from)
    }

    pub(super) fn check_rename(&mut self, previous: Option<EntryIdentity>) {
        if (self.editing.is_some() || self.pending_edit.is_some()) && (previous.is_none() || previous != self.rename_target()) {
            self.pending_edit = None;
            if self.editing.take().is_some() {
                self.focus_after_edit = true;
            }
        }
    }

    /// The menus' and the views' items as the window shows them now.
    pub fn item_menu(&self, can_paste: bool) -> Menu {
        let one = self.current().1.selected.len() == 1;
        let dir = self.current_dir();
        let remote = fs::is_remote(&dir);
        let in_trash = !remote && dir.starts_with(fs::trash_files());
        let selected = self.selected_entries();

        // Group 1: Open family (Opus, 2026-11-25: keep all Open… items together).
        let mut menu = crate::launchers::action_items(Menu::new("").item("Open", "open").key("o"), &selected);
        if selected.iter().any(|e| e.is_dir) {
            menu = menu.item("Open in New Window", "open-new-window");
        }
        if !remote {
            if one && selected.first().and_then(fs::running_app).is_some() {
                menu = menu.item("New Window", "new-window");
            }
            if one && !crate::holder().hosted() {
                menu = fs::grouping_item(menu, selected.first());
            }
            if let Some(open_with) = open_with_menu(&selected) {
                menu = menu.submenu(open_with);
            }
            if let Some(play) = play_on_menu(&selected) {
                menu = menu.submenu(play);
            }
            if selected.iter().all(|e| e.is_dir) {
                menu = menu.item("Open in Terminal", "terminal-selected");
                menu = menu.item("Open in Olo Rex Client", "rex-selected");
            }
        } else if selected.iter().all(|e| e.is_dir) {
            menu = menu.item("Show Host in Olo Rex Client", "rex-selected");
        }

        // Group 2: Inspect.
        menu = menu.separator().item("Quick Look", "quick-look").key("y").enabled(one).item("Get Info", "info").key("i");
        if !remote && crate::backups::on() {
            let file = one && selected.first().is_some_and(|e| !e.is_dir);
            menu = menu.item("Older Versions…", "older-versions").enabled(file);
        }

        // Group 3: Modify.
        menu = menu.separator().item("Edit Name", "rename").key("e").enabled(one).item("Duplicate", "duplicate").key("d");
        if !remote {
            menu = menu.item("Create Link", "link");
            if !in_trash {
                menu = crate::archives::menu_items(menu, &selected);
            }
        }

        // Group 4: Clipboard.
        menu = clipboard_items(menu.separator(), &selected, &dir, can_paste && !in_trash).separator();

        // Group 5: Remove / Restore.
        if remote {
            menu = menu.item("Delete…", "remote-delete");
        } else if !in_trash {
            menu = menu.item("Move to Trash", "trash").key("t");
        } else if dir == fs::trash_files() {
            // Items at the top of the Trash go back where they came from.
            menu = menu.item("Restore", "restore");
        }
        menu
    }

    pub fn background_menu(&self, can_paste: bool) -> Menu {
        let dir = self.current_dir();
        let remote = fs::is_remote(&dir);
        let in_trash = !remote && dir.starts_with(fs::trash_files());
        let mut menu = Menu::new("")
            .item("New Folder", "new-folder")
            .shift_key("n")
            .enabled(!in_trash)
            .item("Paste", "paste")
            .key("v")
            .enabled(can_paste && !in_trash)
            .separator()
            .item("Icon View", "view-icons")
            .key("1")
            .checked(self.view == ViewMode::Icons)
            .enabled(!self.fixed_view())
            .item("Mini Icon View", "view-mini")
            .key("2")
            .checked(self.view == ViewMode::MiniIcons)
            .enabled(!self.fixed_view())
            .item("List View", "view-list")
            .key("3")
            .checked(self.view == ViewMode::List)
            .enabled(!self.fixed_view())
            .item("Column View", "view-columns")
            .key("4")
            .checked(self.view == ViewMode::Columns)
            .enabled(!self.fixed_view())
            .separator()
            .item("Get Info", "info")
            .key("i");
        if remote {
            menu = menu.item("Refresh", "reload").key("r").item("Show Host in Olo Rex Client", "rex");
        } else {
            menu = menu.item("Open in Terminal", "terminal").item("Open in Olo Rex Client", "rex");
        }
        let can_parent = !matches!(plan_parent(self.view, &self.path, self.panes.last().map(|p| p.path.as_path())), ParentAction::AtRoot);
        menu.item("Open Parent", "parent").key("up").enabled(can_parent)
    }

    /// The menu bar's menus.
    /// `undo`: Edit ▸ Undo's and Redo's names, and whether there's a step
    /// for each (the app's history).
    fn menus(&self, cx: &WindowCx, can_paste: bool, places: &olo_kit_base::places::Places, undo: &[(String, bool); 2]) -> Vec<Menu> {
        let current = self.current().1;
        let has_sel = !current.selected.is_empty();
        let dir = self.current_dir();
        let remote = fs::is_remote(&dir);
        let in_trash = !remote && dir.starts_with(fs::trash_files());
        let editing_path = self.path_edit.as_ref();
        // ⌘N a new window, ⇧⌘N a new folder, as Finder has them (Ben,
        // 2026-11-04: "pressing super+n should open a new tracker window").
        // (Its settings: its own, and which app opens which files.)
        let mut file = Menu::new("File")
            .app_items(Some("tracker"))
            .item("New Window", "new")
            .key("n")
            .item("New Folder", "new-folder")
            .shift_key("n")
            .enabled(!in_trash)
            .separator()
            .item("Open", "open")
            .key("o")
            .enabled(has_sel && editing_path.is_none())
            .item("Open Parent", "parent")
            .key("up")
            .enabled(!matches!(plan_parent(self.view, &self.path, self.panes.last().map(|p| p.path.as_path())), ParentAction::AtRoot))
            .item("Get Info", "info")
            .key("i");
        if remote {
            file = file.item("Show Host in Olo Rex Client", "rex");
        } else {
            file = file.item("Open in Terminal", "terminal").item("Open in Olo Rex Client", "rex");
        }
        file = file
            .item("Quick Look", "quick-look")
            .key("y")
            .enabled(has_sel && editing_path.is_none())
            .item("Edit Name", "rename")
            .key("e")
            .enabled(current.selected.len() == 1 && editing_path.is_none())
            .item("Duplicate", "duplicate")
            .key("d")
            .enabled(has_sel && editing_path.is_none());
        if !remote {
            file = file.item("Create Link", "link").enabled(has_sel && editing_path.is_none());
            if has_sel && !in_trash && editing_path.is_none() {
                file = crate::archives::menu_items(file, &self.selected_entries());
            }
        }
        let mut file = if remote {
            file.separator().item("Delete…", "remote-delete").enabled(has_sel && editing_path.is_none())
        } else {
            file.separator().item("Move to Trash", "trash").key("t").enabled(has_sel && !in_trash && editing_path.is_none())
        };
        if in_trash {
            file = file
                .item("Restore", "restore")
                .enabled(has_sel && dir == fs::trash_files() && editing_path.is_none())
                .item("Empty Trash", "empty-trash")
                .enabled(olo_kit::tracker::can_empty_trash() && !fs::trash_is_empty());
        }
        let file = file.close_quit();
        let edit = if let Some(pe) = editing_path {
            let tf = pe.field.read(cx);
            let tf_sel = !tf.selection().is_empty();
            Menu::new("Edit")
                .item("Undo", "undo")
                .key("z")
                .enabled(tf.can_undo())
                .item("Redo", "redo")
                .shift_key("z")
                .enabled(tf.can_redo())
                .separator()
                .item("Cut", "cut")
                .key("x")
                .enabled(tf_sel)
                .item("Copy", "copy")
                .key("c")
                .enabled(tf_sel)
                .item("Paste", "paste")
                .key("v")
                .separator()
                .item("Select All", "select-all")
                .key("a")
                .item("Invert Selection", "invert")
                .key("s")
                .enabled(false)
                .separator()
                .item("Find…", "find")
                .key("f")
        } else {
            folder_history(undo)
                .separator()
                .item("Cut", "cut")
                .key("x")
                .enabled(has_sel)
                .item("Copy", "copy")
                .key("c")
                .enabled(has_sel)
                .item("Paste", "paste")
                .key("v")
                .enabled(can_paste)
                .separator()
                .item("Select All", "select-all")
                .key("a")
                .item("Invert Selection", "invert")
                .key("s")
                .separator()
                // (A query of the disk, BeOS's File ▸ Find…, where every app's
                // Find… is.)
                .item("Find…", "find")
                .key("f")
        };
        let sort = |k: SortKey| self.sort.is_some_and(|(s, _)| s == k);
        let window = Menu::new("View")
            .item("Icon View", "view-icons")
            .key("1")
            .checked(self.view == ViewMode::Icons)
            .enabled(!self.fixed_view())
            .item("Mini Icon View", "view-mini")
            .key("2")
            .checked(self.view == ViewMode::MiniIcons)
            .enabled(!self.fixed_view())
            .item("List View", "view-list")
            .key("3")
            .checked(self.view == ViewMode::List)
            .enabled(!self.fixed_view())
            .item("Column View", "view-columns")
            .key("4")
            .checked(self.view == ViewMode::Columns)
            .enabled(!self.fixed_view())
            .separator()
            .submenu(
                Menu::new("Sort By")
                    .item("Folders by Name, Files by Date", "sort-default")
                    .checked(self.sort.is_none())
                    .separator()
                    .item("Name", "sort-name")
                    .checked(sort(SortKey::Name))
                    .item("Size", "sort-size")
                    .checked(sort(SortKey::Size))
                    .item("Modified", "sort-modified")
                    .checked(sort(SortKey::Modified))
                    .item("Kind", "sort-kind")
                    .checked(sort(SortKey::Kind)),
            )
            .item("Show Navigator", "navigator")
            .checked(self.navigator_visible())
            .enabled(self.has_navigator())
            .item("Show Hidden Files", "hidden")
            .checked(self.hidden)
            .separator()
            .item("Refresh", "reload")
            .key("r");
        // The standard folders, favourites (this one added or taken away)
        // and recent folders, as every file panel has them.
        let here = self.current_dir();
        let mut favorites = Menu::new("Favorites");
        for d in places.favorites.iter() {
            favorites = favorites.item(olo_kit_base::places::label(d), format!("go-place:{}", d.display()));
        }
        // (Not the Trash: it has its place on the desktop, and its folder's
        // own name, "files", is no name a person knows it by. QA 001.)
        if !remote && !here.starts_with(fs::trash_files()) {
            if !places.favorites.is_empty() {
                favorites = favorites.separator();
            }
            let name = olo_kit_base::places::label(&here);
            favorites = if places.favorites.contains(&here) {
                favorites.item(olo_kit::tr!("Remove “{}” from Favorites", name), "favorite-off")
            } else {
                favorites.item(olo_kit::tr!("Add “{}” to Favorites", name), "favorite-on")
            };
        }
        let mut go = Menu::new("Go")
            // (Their keys the profile's: `app_keys`' tracker.back and .forward.)
            .item("Back", "back")
            .enabled(self.can_go(-1))
            .item("Forward", "forward")
            .enabled(self.can_go(1))
            .separator()
            .item("Edit Location", "edit-location")
            .item("Go to File or Folder…", "go-to")
            .shift_key("g")
            .separator();
        let home = fs::home();
        for (label, dir) in crate::standard_places().iter() {
            let cmd = if dir == &home { "go-home".to_owned() } else { format!("go-place:{}", dir.display()) };
            go = go.item(label.clone(), cmd);
        }
        go = go.item(fs::volume_label(), "go-root").item("Trash", "go-trash").separator().submenu(favorites);
        let recent: Vec<&PathBuf> = places.recent.iter().filter(|r| **r != here).collect();
        if !recent.is_empty() {
            let mut sub = Menu::new("Recent Folders");
            for r in recent {
                sub = sub.item(olo_kit_base::places::label(r), format!("go-place:{}", r.display()));
            }
            go = go.submenu(sub);
        }
        vec![file, edit, window, go]
    }

    /// What a pane that changes files offers on a right click (Tracker's own, less what
    /// only this computer has): on an item, what is done to it; on its background, a new
    /// folder, Paste, how it is shown and its window's Upload…. Each has the keys its
    /// window's own menu gives it ([`Self::pane_menu`]'s, and the window's Edit menu's).
    fn pane_change_menu(&self, on_item: bool, can_paste: bool) -> Menu {
        let looks = self.pane.as_ref().is_some_and(|p| p.looks);
        let selected = &self.current().1.selected;
        let (has_sel, one) = (!selected.is_empty(), selected.len() == 1);
        let dir = self.current_dir();
        let (in_trash, trash_top) = match self.pane_trash() {
            Some(trash) => (fs::starts_with_dir(&dir, &trash), dir == trash),
            None => (false, false),
        };
        if on_item {
            let menu = Menu::new("")
                .item("Open", "open")
                .keyed_as("files:open")
                .enabled(has_sel)
                .separator()
                .item("Quick Look", "quick-look")
                .keyed_as("files:quick-look")
                .enabled(looks && one)
                .item("Get Info", "info")
                .keyed_as("files:info")
                .enabled(looks)
                .separator()
                .item("Edit Name", "rename")
                .keyed_as("files:rename")
                .enabled(one && !in_trash)
                .item("Duplicate", "duplicate")
                .keyed_as("files:duplicate")
                .enabled(!in_trash)
                .separator()
                .item("Cut", "cut")
                .keyed_as("files.cut")
                .enabled(!in_trash)
                .item("Copy", "copy")
                .keyed_as("terminal.copy")
                .item("Paste", "paste")
                .keyed_as("terminal.paste")
                .enabled(can_paste && !in_trash)
                .separator();
            return if in_trash { menu.item("Restore", "restore").enabled(trash_top) } else { menu.item("Move to Trash", "trash") };
        }
        let menu = Menu::new("")
            .item("New Folder", "new-folder")
            .keyed_as("files:new-folder")
            .enabled(!in_trash)
            .item("Paste", "paste")
            .keyed_as("terminal.paste")
            .enabled(can_paste && !in_trash)
            .separator()
            .item("Icon View", "view-icons")
            .keyed_as("files:view-icons")
            .checked(self.view == ViewMode::Icons)
            .enabled(!self.fixed_view())
            .item("Mini Icon View", "view-mini")
            .keyed_as("files:view-mini")
            .checked(self.view == ViewMode::MiniIcons)
            .enabled(!self.fixed_view())
            .item("List View", "view-list")
            .keyed_as("files:view-list")
            .checked(self.view == ViewMode::List)
            .enabled(!self.fixed_view())
            .item("Column View", "view-columns")
            .keyed_as("files:view-columns")
            .checked(self.view == ViewMode::Columns)
            .enabled(!self.fixed_view())
            .separator();
        if in_trash { menu.item("Empty Trash…", "empty-trash").enabled(olo_kit::tracker::can_empty_trash()) } else { menu.item("Upload…", "upload").keyed_as("files.upload") }
    }

    /// What a pane that changes nothing offers on a right click: opening what is selected,
    /// on an item; how its folder is shown, on its background.
    fn pane_context_menu(&self, on_item: bool) -> Menu {
        if on_item {
            return Menu::new("").item("Open", "open").keyed_as("files:open").enabled(!self.current().1.selected.is_empty());
        }
        let menu = Menu::new("")
            .item("Icon View", "view-icons")
            .keyed_as("files:view-icons")
            .checked(self.view == ViewMode::Icons)
            .enabled(!self.fixed_view())
            .item("Mini Icon View", "view-mini")
            .keyed_as("files:view-mini")
            .checked(self.view == ViewMode::MiniIcons)
            .enabled(!self.fixed_view())
            .item("List View", "view-list")
            .keyed_as("files:view-list")
            .checked(self.view == ViewMode::List)
            .enabled(!self.fixed_view())
            .item("Column View", "view-columns")
            .keyed_as("files:view-columns")
            .checked(self.view == ViewMode::Columns)
            .enabled(!self.fixed_view())
            .separator()
            .item("Show Hidden Files", "hidden")
            .keyed_as("files:hidden")
            .checked(self.hidden);
        menu.separator().item("Refresh", "reload").keyed_as("files:reload")
    }

    /// Shows a context menu at `at`: the items' if `on_item`, else the
    /// folder's.
    pub fn context_menu(&self, on_item: bool, at: Point<Pixels>, cx: &mut Cx<Self>) {
        let can_paste = crate::can_paste();
        let mut menu = match (&self.pane, on_item) {
            (Some(pane), _) if !pane.changes => self.pane_context_menu(on_item),
            (Some(_), _) => self.pane_change_menu(on_item, can_paste),
            (_, true) => self.item_menu(can_paste),
            (_, false) => self.background_menu(can_paste),
        };
        if self.hosted.is_some() {
            menu.set_command_profile("olo.tracker");
            menu::resolve(std::slice::from_mut(&mut menu), false);
        } else if self.pane.is_some() {
            menu::resolve(std::slice::from_mut(&mut menu), olo_kit_base::keys::terminal_app());
        }
        let me = cx.view_ref();
        let command = self.context_command();
        menu::context_menu(cx, menu, at, move |cmd, cx| {
            let cmd = cmd.to_owned();
            let command = command.clone();
            me.update(cx, move |f, cx| command(f, &cmd, cx));
        });
    }

    fn context_command(&self) -> ContextCommand {
        let dir = self.current_dir();
        let (entries, list) = self.current();
        let selected: std::collections::HashMap<_, _> = list.selected.iter().filter_map(|&i| entries.get(i)).map(|e| (e.path.clone(), EntryIdentity::from(e))).collect();
        Rc::new(move |view, cmd, cx| {
            // A listing can change the selection or close this column
            // while its menu is open.
            let (entries, list) = view.current();
            if view.current_dir() == dir
                && list.selected.len() == selected.len()
                && list.selected.iter().all(|&i| entries.get(i).is_some_and(|e| selected.get(&e.path) == Some(&EntryIdentity::from(e))))
            {
                view.run(cmd, cx);
            }
        })
    }

    // ---- keyboard --------------------------------------------------------

    fn key_down(&mut self, e: &KeyDownEvent, cx: &mut Cx<Self>) {
        let k = &e.keystroke;
        if self.editing.is_some() {
            if k.key == "escape" {
                self.end_rename(false, cx);
                cx.stop_propagation();
            }
            return;
        }
        if self.path_edit.is_some() {
            let command = k.modifiers.control || k.modifiers.platform;
            if k.key == "escape" {
                self.end_path_edit(cx);
                cx.stop_propagation();
            } else if command && !k.modifiers.shift && !k.modifiers.alt && k.key == "l" {
                self.begin_path_edit(cx);
                cx.stop_propagation();
            }
            return;
        }
        // Alt's are the menus' (Windows' Alt+↑, Alt+Enter).
        if k.modifiers.alt {
            return;
        }
        let command = k.modifiers.control || k.modifiers.platform;
        if command {
            if k.key == "down" {
                self.run("open", cx);
                cx.stop_propagation();
            } else if !k.modifiers.shift && k.key == "l" {
                self.run("edit-location", cx);
                cx.stop_propagation();
            }
            return;
        }
        // Space is Quick Look, unless it goes on with a name being typed.
        let typing = match self.view {
            ViewMode::List => self.list_model.typing(),
            _ => self.typing.typing(),
        };
        if k.key == "space" && !typing {
            self.run("quick-look", cx);
            cx.stop_propagation();
            return;
        }
        match k.key.as_str() {
            "delete" if plain_extra("trash", "delete") => {
                if self.pane.is_some() {
                    self.run("trash", cx);
                } else if fs::is_remote(&self.current_dir()) {
                    self.run("remote-delete", cx);
                } else {
                    self.run("trash", cx);
                }
                cx.stop_propagation();
                return;
            }
            "f2" if plain_extra("rename", "f2") => {
                self.run("rename", cx);
                cx.stop_propagation();
                return;
            }
            _ => {}
        }
        match self.view {
            // The list takes its own keys.
            ViewMode::List => {}
            ViewMode::Columns => {
                if self.column_key(e, cx) {
                    cx.stop_propagation();
                }
            }
            ViewMode::Icons | ViewMode::MiniIcons => {
                if self.icon_key(e, cx) {
                    cx.stop_propagation();
                }
            }
        }
    }

    /// The icon views' keys: the arrows, Page Up and Down, Home and End
    /// move (with ⇧, grow or shrink the selection from the anchor), Return
    /// opens, typing selects.
    fn icon_key(&mut self, e: &KeyDownEvent, cx: &mut Cx<Self>) -> bool {
        let n = self.entries.len();
        if n == 0 {
            return false;
        }
        let k = &e.keystroke;
        let (cols, rows_in_view) = {
            let g = self.geo.borrow();
            (g.cols.max(1), ((f32::from(self.scroll.bounds().size.height) - 2.0 * g.inset) / g.cell.1.max(1.0)).floor().max(1.0) as isize)
        };
        let page = rows_in_view * cols as isize;
        let list = &self.list;
        let to = match k.key.as_str() {
            "left" => list.step(-1, n),
            "right" => list.step(1, n),
            "up" => list.step(-(cols as isize), n),
            "down" => list.step(cols as isize, n),
            "pageup" => list.step(-page, n),
            "pagedown" => list.step(page, n),
            "home" => Some(0),
            "end" => Some(n - 1),
            "enter" => {
                self.run("open", cx);
                return true;
            }
            _ => None,
        };
        let (to, extend) = match to {
            Some(t) => (Some(t), k.modifiers.shift),
            None => match k.key_char.as_deref().filter(|c| !c.chars().any(char::is_control)) {
                Some(typed) => {
                    let entries = &self.entries;
                    (self.typing.typed(typed, n, self.list.cursor(), |i| entries[i].label()), false)
                }
                None => (None, false),
            },
        };
        let Some(to) = to else { return k.key_char.is_some() };
        self.cancel_old_selection();
        self.list.move_to(to, extend);
        self.reveal_icon(to, 0.0, cx);
        cx.invalidate();
        true
    }

    /// Scrolls the icon view so item `i` shows, with `around` rows' room
    /// round it.
    fn reveal_icon(&self, i: usize, around: f32, cx: &mut WindowCx) {
        let g = *self.geo.borrow();
        if g.cols == 0 {
            return;
        }
        let view = f32::from(self.scroll.bounds().size.height);
        let top = g.inset + (i / g.cols) as f32 * g.cell.1;
        let (lo, hi) = (top - g.inset - around * g.cell.1, top + g.cell.1 + g.inset + around * g.cell.1);
        let now = -f32::from(self.scroll.offset().y);
        let to = if lo < now {
            lo
        } else if hi > now + view {
            hi - view
        } else {
            return;
        };
        let max = f32::from(self.scroll.max_offset().height);
        self.scroll.set_offset(cx, point(px(0.0), px(-to.clamp(0.0, max.max(0.0)))));
    }

    /// The icon view's look and grid.
    fn icon_look(&self) -> Look {
        if self.view == ViewMode::Icons { Look::Icons } else { Look::Mini }
    }

    /// The icon view's grid, with where its content is in the window now
    /// and what shows of it: from where it's scrolled to, not where it
    /// was last drawn (its rows are drawn only when they change).
    fn icon_geo(&self) -> IconGeo {
        let mut g = *self.geo.borrow();
        let view = self.scroll.bounds();
        g.origin = view.origin + self.scroll.offset();
        g.view = view;
        g
    }

    /// What shows of the icon view's content, in the content.
    fn icon_shown(&self) -> Bounds<Pixels> {
        let o = self.scroll.offset();
        Bounds { origin: point(-o.x, -o.y), size: self.scroll.bounds().size }
    }

    /// The outline round what shows while what's dragged over it would
    /// go into the folder, in the content.
    fn icon_outline(&self) -> Option<Bounds<Pixels>> {
        matches!(self.dropping, Some((_, None))).then(|| self.icon_shown())
    }

    /// The band being drawn, in the content, as far as it shows.
    fn icon_band(&self) -> Option<Bounds<Pixels>> {
        let (start, _) = self.band.as_ref().filter(|_| self.press.as_ref().is_some_and(|p| p.item.is_none() && p.button == MouseButton::Left))?;
        let o = self.icon_geo().origin;
        let now = point(self.band_at.x - o.x, self.band_at.y - o.y);
        let r = Bounds::from_corners(point(start.x.min(now.x), start.y.min(now.y)), point(start.x.max(now.x), start.y.max(now.y)));
        Some(r.intersect(&self.icon_shown()))
    }

    /// Row `row` of the icon view's grid (`cols` items of `look` in
    /// cells of `cell`, `inset` from the left), in `b`.
    #[allow(clippy::too_many_arguments)]
    fn paint_icon_row(&self, g: &mut Painter, b: Bounds<Pixels>, row: usize, look: Look, cols: usize, cell: (f32, f32), inset: f32) {
        let p = theme::palette();
        let drop_on = self.dropping.and_then(|(_, on)| on);
        for i in row * cols..((row + 1) * cols).min(self.entries.len()) {
            let e = &self.entries[i];
            let c = Bounds { origin: point(b.left() + px(inset + (i % cols) as f32 * cell.0), b.top()), size: size(px(cell.0), px(cell.1)) };
            let selected = self.list.selected.contains(&i);
            let l = items::layout_item(c, &e.shown().name, look, e.is_link);
            let editing = self.editing.as_ref().is_some_and(|r| r.path == e.path);
            // (A picture's icon is the picture, a video's a frame of it:
            // the big icons; the small ones are their kinds'.)
            let small = if look == Look::Icons { items::small(g, e) } else { None };
            items::paint_item(g, &l, items::icon_of(e), small.as_ref(), selected || drop_on == Some(i), false, !editing, e.faded(), &p);
            if let Some(done) = e.progress() {
                items::paint_progress(g, l.icon, done, &p);
            }
            if crate::backups::backed_up(&e.path) {
                items::paint_mark(g, l.icon, &l.name, &p);
            }
        }
    }

    /// What row `row` of the icon view shows, as a number that changes
    /// when it does: each of its items' look (`row_key`), whether it's
    /// selected, dropped on or being renamed.
    fn icon_row_key(&self, row: usize, look: Look, cols: usize) -> u64 {
        use std::hash::{Hash as _, Hasher as _};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        (look == Look::Icons, cols).hash(&mut h);
        let drop_on = self.dropping.and_then(|(_, on)| on);
        for i in row * cols..((row + 1) * cols).min(self.entries.len()) {
            let e = &self.entries[i];
            (row_key(e), self.list.selected.contains(&i), drop_on == Some(i), self.editing.as_ref().is_some_and(|r| r.path == e.path)).hash(&mut h);
            // (A row with a picture in it is drawn again as pictures are
            // made small: its own may be the one that came.)
            if look == Look::Icons && items::small_of(e).is_some() {
                crate::thumbs::made().hash(&mut h);
            }
        }
        h.finish()
    }

    /// Item `i` of the icon view, laid out where it is in the window.
    fn icon_layout(&self, i: usize) -> Option<items::ItemLayout> {
        let e = self.entries.get(i)?;
        Some(items::layout_item(self.icon_geo().cell_at(i), &e.shown().name, self.icon_look(), e.is_link))
    }

    /// The item of the icon view at `p` (on its icon or its label).
    fn icon_hit(&self, p: Point<Pixels>) -> Option<usize> {
        let i = self.icon_geo().index_at(p, self.entries.len())?;
        self.icon_layout(i).filter(|l| l.hit().contains(&p)).map(|_| i)
    }

    // ---- the icon views ----------------------------------------------------

    fn icon_press(&mut self, e: &MouseDownEvent, cx: &mut Cx<Self>) {
        if self.editing.is_some() {
            self.leave_rename(cx);
        }
        self.cancel_old_selection();
        self.end_path_edit(cx);
        self.focus.focus(cx);
        let pos = e.position;
        let hit = self.icon_hit(pos);
        let on_label = hit.and_then(|i| self.icon_layout(i)).is_some_and(|l| l.highlight().contains(&pos));
        let m = mods(&e.modifiers);
        // (A double click opens at its release, where it wasn't dragged:
        // a press that moves is a drag, the second of two quick ones too.
        // It opened at the press, so a name clicked and then dragged at
        // once opened its file, or did nothing, and never dragged: Ben,
        // 2026-11-17, "it always works if i drag by icon but only
        // sometimes if i drag by the name".)
        let opens = e.button == MouseButton::Left && e.click_count >= 2 && hit.is_some();
        if opens {
            self.pending_edit = None;
        }
        let was_selected = hit.is_some_and(|i| self.list.selected.contains(&i));
        match hit {
            Some(i) if !was_selected => {
                if m.command || m.shift {
                    self.list.selected.insert(i);
                    self.list.cursor = Some(i);
                } else {
                    self.list.select(i);
                }
            }
            Some(_) => {}
            None => {
                // A band: with ⇧ adding to what's selected, with ⌘ flipping
                // what it covers.
                if e.button == MouseButton::Left {
                    let origin = self.icon_geo().origin;
                    self.band = Some((point(pos.x - origin.x, pos.y - origin.y), self.list.band(m)));
                    self.band_at = pos;
                }
                if !(m.command || m.shift) {
                    self.list.selected.clear();
                }
            }
        }
        self.press = Some(Press { at: pos, button: e.button, item: hit, was_selected, on_label, mods: e.modifiers, dragging: false, opens });
        cx.invalidate();
    }

    fn icon_move(&mut self, e: &MouseMoveEvent, cx: &mut Cx<Self>) {
        let drags = self.drags_out();
        let Some(press) = &mut self.press else { return };
        if e.pressed_button.is_none() {
            return;
        }
        let moved = (e.position - press.at).magnitude() >= DRAG_SLOP as f64;
        match press.item {
            Some(i) if moved && !press.dragging && drags => {
                press.dragging = true;
                let ask = press.button == MouseButton::Right;
                let at = press.at;
                self.pending_edit = None;
                let Some(entry) = self.entries.get(i) else { return };
                let icon = self.icon_layout(i).map(|l| l.icon).unwrap_or_default();
                let d = items::Drag {
                    paths: self.selected_paths(),
                    icon: items::icon_of(entry).to_owned(),
                    size: f32::from(icon.size.width).max(items::MINI),
                    hotspot: point((at.x - icon.left()).clamp(px(0.0), icon.size.width), (at.y - icon.top()).clamp(px(0.0), icon.size.height)),
                    ask,
                    name: entry.shown().name.to_string(),
                };
                items::start(cx, self.id, d, || FolderMsg::DragOver);
                cx.invalidate();
            }
            None if press.button == MouseButton::Left => {
                self.band_to(e.position, cx);
                cx.invalidate();
            }
            _ => {}
        }
    }

    /// The band now reaches `now` (in the window): what it covers is
    /// selected (every item in the rows it crosses, not only those
    /// showing), and near the top or bottom it scrolls on.
    fn band_to(&mut self, now: Point<Pixels>, cx: &mut WindowCx) {
        let Some((start, base)) = self.band.clone() else { return };
        self.band_at = now;
        let look = self.icon_look();
        let g = self.icon_geo();
        let here = point(now.x - g.origin.x, now.y - g.origin.y);
        let r = Bounds::from_corners(point(start.x.min(here.x), start.y.min(here.y)), point(start.x.max(here.x), start.y.max(here.y)));
        let r = Bounds { origin: point(r.origin.x + g.origin.x, r.origin.y + g.origin.y), size: r.size };
        let (cols, n) = (g.cols.max(1), self.entries.len());
        let row = |y: Pixels| (f32::from(y - g.origin.y - px(g.inset)) / g.cell.1).floor().max(0.0) as usize;
        let range = (row(r.top()) * cols).min(n)..((row(r.bottom()) + 1) * cols).min(n);
        let mut covered = Vec::new();
        for i in range {
            let e = &self.entries[i];
            if items::layout_item(g.cell_at(i), &e.shown().name, look, e.is_link).hit().intersects(&r) {
                covered.push(i);
            }
        }
        let (view, cell_h) = (self.scroll.bounds(), g.cell.1);
        self.list.selected = base.over(covered);
        // Near or past the top or bottom: scroll on.
        let edge = px(cell_h / 4.0);
        let step = if now.y > view.bottom() - edge {
            f32::from((now.y - view.bottom() + edge) / 2.0).clamp(2.0, cell_h)
        } else if now.y < view.top() + edge {
            -f32::from((view.top() + edge - now.y) / 2.0).clamp(2.0, cell_h)
        } else {
            0.0
        };
        if step != 0.0 {
            let o = self.scroll.offset();
            let max = f32::from(self.scroll.max_offset().height);
            let to = (f32::from(o.y) - step).clamp(-max, 0.0);
            self.scroll.set_offset(cx, point(o.x, px(to)));
        }
    }

    fn icon_release(&mut self, e: &MouseUpEvent, cx: &mut Cx<Self>) {
        let Some(press) = self.press.take() else { return };
        self.band = None;
        if press.dragging {
            cx.invalidate();
            return;
        }
        if press.opens {
            self.pending_edit = None;
            if (e.position - press.at).magnitude() < DRAG_SLOP as f64
                && let Some(entry) = press.item.and_then(|i| self.entries.get(i)).cloned()
            {
                self.open(&entry, cx);
            }
            cx.invalidate();
            return;
        }
        match (press.button, press.item) {
            (MouseButton::Left, Some(i)) if press.was_selected => {
                // A plain click on the name of the only selected item edits
                // it, after a moment (a double-click can still open it).
                let plain = !(press.mods.control || press.mods.platform || press.mods.shift);
                if plain && press.on_label && self.list.selected.len() == 1 {
                    if let Some(entry) = self.entries.get(i) {
                        self.pending_edit = Some((entry.path.clone(), Instant::now()));
                        cx.after_do(EDIT_DELAY, |f, cx| f.edit_if_still_pending(cx));
                    }
                } else {
                    self.pending_edit = None;
                }
                self.list.click(i, mods(&press.mods));
            }
            (MouseButton::Right, item) => self.context_menu(item.is_some(), e.position, cx),
            _ => self.pending_edit = None,
        }
        cx.invalidate();
    }

    /// The moment after a click on a selected name passed with no double
    /// click: edit it, if it's still the one selected.
    fn edit_if_still_pending(&mut self, cx: &mut Cx<Self>) {
        let Some((path, at)) = self.pending_edit.take() else { return };
        if at.elapsed() >= EDIT_DELAY - Duration::from_millis(20) && self.list.selected.len() == 1 && self.selected_paths().first() == Some(&path) {
            self.edit_name(&path, cx);
            cx.invalidate();
        } else if at.elapsed() < EDIT_DELAY - Duration::from_millis(20) {
            // (A later click's moment: its own timer comes.)
            self.pending_edit = Some((path, at));
        }
    }

    fn icon_view(&mut self, cx: &mut Cx<Self>) -> Element {
        let look = self.icon_look();
        let (cell, inset) = if look == Look::Icons { (items::ICON_CELL, m::SPACING) } else { (items::MINI_CELL, m::TIGHT) };
        // As wide as the view less its bar (the window's width, before
        // it's been laid out).
        let view_w = {
            // (Measured, the scroll view's own, its bar left out already:
            // less the bar again, the grid sat off to the left.)
            let w = f32::from(self.scroll.bounds().size.width);
            if w > 0.0 { w } else { f32::from(cx.viewport_size().width) - SCROLL_BAR }
        };
        let cols = (((view_w - 2.0 * inset) / cell.0).floor() as usize).max(1);
        let rows = self.entries.len().div_ceil(cols);
        let height = rows as f32 * cell.1 + 2.0 * inset;
        // (Icons: the room past the columns shared by both sides, on a
        // device pixel. Mini icons start at the left, their names after.)
        let s = cx.scale_factor();
        let inset_x = if look == Look::Icons { (((view_w - cols as f32 * cell.0) / 2.0).max(inset) * s).floor() / s } else { inset };
        {
            let mut g = self.geo.borrow_mut();
            g.cols = cols;
            g.cell = cell;
            g.inset = inset;
            g.inset_x = inset_x;
        }
        // A selection made in code (Show in Tracker, a new item, one put
        // back after a reload): into view, with some of what's around it.
        let reveal = self.take_show();
        if let Some(row) = reveal
            && self.editing.is_none()
        {
            let around = ((f32::from(self.scroll.bounds().size.height) / cell.1 / 2.0).floor() - 1.0).max(0.0);
            self.reveal_icon(row, around, cx);
        }
        if self.editing.as_ref().is_some_and(|r| !self.entries.iter().any(|e| e.path == r.path)) {
            self.editing = None; // the item went away
        }
        // Editing a name: the field over its label, where it is in the
        // content (it scrolls with it).
        let field = self.editing.as_ref().and_then(|r| {
            let i = self.entries.iter().position(|e| e.path == r.path)?;
            let e = &self.entries[i];
            let c = Bounds { origin: point(px(inset_x + (i % cols) as f32 * cell.0), px(inset + (i / cols) as f32 * cell.1)), size: size(px(cell.0), px(cell.1)) };
            let l = items::layout_item(c, &e.shown().name, look, e.is_link);
            if reveal == Some(i) || self.name_changed {
                // A resize can add rows before the scroller knows its new
                // limits. Reveal the name after layout. A whole icon can
                // be taller than the view.
                let field = l.field(px(0.0));
                self.scroll.reveal_in_middle(cx, field.top() - px(m::TIGHT), field.bottom() + px(m::TIGHT));
            }
            Some(r.element_within(cx, &l, Point::default(), Some(c.right() - px(1.0))))
        });
        let ground = theme::palette().document_background;
        // The items a row of the grid at a time, each row drawn again only
        // when what it shows changes, and made as it comes into view: a
        // step of the selection draws the row it left and the one it's
        // on, a taller window only the rows it uncovers.
        let grid = olo_kit::uniform_rows(rows, px(cell.1), move |near| {
            near.map(|row| {
                olo_kit::view_canvas::<FolderWin>(move |f, g, b| f.paint_icon_row(g, b, row, look, cols, cell, inset_x))
                    .key_by::<FolderWin>(move |f| style::key((f.icon_row_key(row, look, cols), inset_x.to_bits())))
                    .id(row)
                    .w_full()
            })
            .collect()
        })
        // (A row is made of `look` and `cols`, and what its key says.)
        // (The inset too: kept, a row widened past it painted where its
        // clicks no longer went.)
        .row_key_by::<FolderWin>(move |f, row| style::key((f.icon_row_key(row, look, cols), inset_x.to_bits())))
        .absolute()
        .left(px(0.0))
        .top(px(inset));
        // Over them: the band, and the outline round what shows while
        // what's dragged over would go into the folder.
        let bits = |r: Option<Bounds<Pixels>>| r.map(|r| [r.origin.x, r.origin.y, r.size.width, r.size.height].map(|v| f32::from(v).to_bits()));
        let over = olo_kit::view_canvas::<FolderWin>(|f, g, b| {
            let p = theme::palette();
            let at = |r: Bounds<Pixels>| Bounds { origin: r.origin + b.origin, size: r.size };
            if let Some(r) = f.icon_outline() {
                items::outline(g, at(r), &p);
            }
            if let Some(r) = f.icon_band() {
                style::selection_band(g, at(r), &p);
            }
        })
        .key_by::<FolderWin>(move |f| style::key((bits(f.icon_outline()), bits(f.icon_band()))))
        .absolute()
        .inset_0();
        ScrollView::new(&self.scroll)
            .border(false)
            .background(ground)
            .child(
                div()
                    .relative()
                    .w_full()
                    .h(px(height))
                    .min_h_full()
                    .on_mouse_down(MouseButton::Left, cx.listener(|f: &mut FolderWin, e: &MouseDownEvent, cx| f.icon_press(e, cx)))
                    .on_mouse_down(MouseButton::Right, cx.listener(|f: &mut FolderWin, e: &MouseDownEvent, cx| f.icon_press(e, cx)))
                    // The pointer held down goes on being followed past the
                    // view's edge.
                    .on_drag_move(cx.listener(|f: &mut FolderWin, e: &MouseMoveEvent, cx| {
                        if f.press.is_some() {
                            f.icon_move(e, cx);
                        }
                    }))
                    .on_window_mouse_up(cx.listener(|f: &mut FolderWin, e: &MouseUpEvent, cx| f.icon_release(e, cx)))
                    .child(grid)
                    .child(over)
                    .children(field),
            )
            .into_any_element()
    }

    // ---- the list view -----------------------------------------------------

    fn list_view(&mut self, cx: &mut Cx<Self>) -> Element {
        // In Olo's own order (folders by name, files newest first: no one
        // column's) the header marks nothing; else the column the rows are
        // in order by, and its way (`header_sort`).
        let sort = header_sort(self.sort);
        let reveal = self.take_show().or(self.edit_row.filter(|_| self.name_changed));
        // The window's selection is the list's.
        {
            let mut st = self.list_model.state_mut();
            if st.selected != self.list.selected || st.anchor != self.list.anchor || st.cursor != self.list.cursor || st.sort != sort {
                st.selected = self.list.selected.clone();
                st.anchor = self.list.anchor;
                st.cursor = self.list.cursor;
                st.sort = sort;
            }
        }
        if let Some(row) = reveal {
            self.list_model.reveal(cx, row);
        }
        let cols = list_columns();
        // Names for typing to select, made again only when the items change.
        if self.names.0 != self.stamp {
            self.names = (self.stamp, self.entries.iter().map(|e| SharedString::from(e.label().to_owned())).collect());
        }
        let names = self.names.1.clone();
        if self.editing.as_ref().is_some_and(|r| !self.entries.iter().any(|e| e.path == r.path)) {
            self.editing = None; // the item went away
        }
        // Editing a name: the field over its name, inside the cell (a
        // longer name scrolls in it), as the name cell lays it out.
        let field = self.editing.as_ref().and_then(|r| {
            let row = self.entries.iter().position(|e| e.path == r.path)?;
            let e = &self.entries[row];
            let cell = self.list_model.cell_bounds(&cols, row, 0);
            let inset = px(m::CELL_INSET - m::TIGHT);
            let name = Bounds { origin: point(inset, px(0.0)), size: size(cell.size.width - inset, cell.size.height) };
            let l = items::layout_item(name, &e.shown().name, items::Look::Mini, e.is_link);
            let scroll = self.list_model.scroll();
            let visible = scroll.bounds().size.width;
            let width = if visible > px(0.0) { cell.size.width.min(visible) } else { cell.size.width };
            if reveal == Some(row) {
                scroll.reveal_across(cx, cell.left(), cell.left() + width);
            }
            Some((row, r.element_within(cx, &l, Point::default(), Some(width - px(1.0)))))
        });
        // What something dragged over it would go into: a folder's row
        // framed, or the rows outlined (the folder shown), as the other
        // views show it; drawn by the list, over its rows.
        self.list_model.mark_drop(self.dropping.map(|(_, on)| on));
        let list = ColumnListView::new(cx, "list", &self.list_model, cols, self.entries.len(), |f: &FolderWin, cell, g| {
            let Some(e) = f.entries.get(cell.row) else { return };
            let editing = f.editing.as_ref().is_some_and(|r| r.path == e.path);
            match cell.column {
                0 => name_cell(cell, g, e, !editing),
                1 => cell.text(g, e.size_text_within(f32::from(cell.bounds.size.width) - 2.0 * m::CELL_INSET)),
                2 => cell.text(g, e.modified_text()),
                _ => cell.text(g, e.shown().kind.clone()),
            }
        })
        .fit_columns()
        // (A row is drawn again only when what it shows changes: a step
        // of the selection draws two rows, not every one showing.)
        .row_key(|f: &FolderWin, row| f.entries.get(row).map_or(0, |e| style::key((dated_row_key(e), f.editing.as_ref().is_some_and(|r| r.path == e.path)))))
        .type_select(move |_, i| names.get(i).cloned().unwrap_or_default())
        .on_select(cx.listener(|f: &mut FolderWin, _: &(), cx| {
            f.cancel_old_selection();
            let s = f.list_model.state().clone();
            f.list.selected = s.selected;
            f.list.anchor = s.anchor;
            f.list.cursor = s.cursor;
            if f.editing.is_some() {
                f.leave_rename(cx);
            }
            f.end_path_edit(cx);
            cx.invalidate();
        }))
        .on_sort(cx.listener(|f: &mut FolderWin, _: &(), cx| {
            f.end_path_edit(cx);
            let Some((col, asc)) = f.list_model.state().sort else { return };
            let key = [SortKey::Name, SortKey::Size, SortKey::Modified, SortKey::Kind][col.min(3)];
            if f.sort != Some((key, asc)) {
                f.sort = Some((key, asc));
                crate::sorts::remember(&f.path, f.sort);
                f.resort();
                cx.invalidate();
            }
        }))
        .on_open(cx.listener(|f: &mut FolderWin, row: &usize, cx| {
            f.end_path_edit(cx);
            // What's selected, if it's one of them.
            if f.list.selected.contains(row) {
                f.run("open", cx);
            } else if let Some(e) = f.entries.get(*row).cloned() {
                f.open(&e, cx);
            }
        }))
        .on_context(cx.listener(|f: &mut FolderWin, (_, at): &(usize, Point<Pixels>), cx| {
            f.end_path_edit(cx);
            f.context_menu(true, *at, cx);
        }))
        // (Past its rows, the folder's own menu, as on an icon view's background.)
        .on_context_past_rows(cx.listener(|f: &mut FolderWin, at: &Point<Pixels>, cx| {
            f.end_path_edit(cx);
            f.cancel_old_selection();
            f.list.selected.clear();
            f.context_menu(false, *at, cx);
            cx.invalidate();
        }));
        let list = if self.drags_out() {
            list.on_drag(cx.listener(|f: &mut FolderWin, row: &usize, cx| {
                let paths: Vec<PathBuf> = f.list_model.state().selected.iter().filter_map(|&i| f.entries.get(i)).map(|e| e.path.clone()).collect();
                let Some(e) = f.entries.get(*row).cloned() else { return };
                let d = items::Drag {
                    paths,
                    icon: items::icon_of(&e).to_owned(),
                    size: items::MINI,
                    hotspot: point(px(items::MINI / 2.0), px(items::MINI / 2.0)),
                    ask: false,
                    name: e.shown().name.to_string(),
                };
                items::start(cx, f.id, d, || FolderMsg::DragOver);
            }))
        } else {
            list
        };
        match field {
            // Sorting, moving a column or scrolling leaves the name field in charge of typing.
            Some((row, field)) => list.over_cell(row, 0, field).into_any_element().keeps_focus(),
            None => list.into_any_element(),
        }
    }

    // ---- the window --------------------------------------------------------

    /// The Navigator bar directly under the menu bar (View ▸ Show Navigator):
    /// Back, Forward, and Up bevelled 22 × 20 pt buttons with unified BeOS/Haiku
    /// shafted arrows, a sunken path well 6 pt to their right (clickable to edit
    /// inline, with a quiet host prefix inside the well on remote `rex://`
    /// folders), and a Refresh button 6 pt past the well.
    fn navigator_bar(&self, cx: &mut Cx<Self>) -> Option<Element> {
        let controls = self.folder_layout().find("FolderNavigator")?;
        let loc = self.location();
        let remote = fs::rex_path(&loc);
        let can_back = self.can_go(-1);
        let can_fwd = self.can_go(1);
        let is_remote = remote.is_some();
        let remote_state = self.remote_state.clone();
        let is_connecting = matches!(remote_state, Some(crate::remote::HostState::Connecting | crate::remote::HostState::Reconnecting))
            || (is_remote && self.loading && self.error.is_none() && remote_state.is_none());
        let is_disconnected = is_remote && !is_connecting && !matches!(remote_state, Some(crate::remote::HostState::Connected));
        let parent_plan = plan_parent(self.view, &self.path, self.panes.last().map(|p| p.path.as_path()));
        // Popping an already-open column pane works locally in memory even when
        // the remote host is disconnected.
        let can_up = matches!(parent_plan, ParentAction::PopPane) || (!is_disconnected && !matches!(parent_plan, ParentAction::AtRoot));
        let can_refresh = !is_connecting && !self.loading;

        let nav_button = |btn: NavBtn, label: &'static str, tip: &'static str, enabled: bool, cmd: &'static str, cx: &mut Cx<Self>| -> Element {
            let hovered = enabled && self.nav_hover == Some(btn);
            let pressed = enabled && self.nav_press == Some(btn);
            let el = canvas(move |g, b| {
                let p = theme::palette();
                let bg = p.panel_background;
                let dark = p.mode == olo_theme::ThemeMode::Dark;
                let base = p.control_background;
                // Unified BeOS push-button geometry matching `widgets::Button`:
                // disabled buttons are flat (no bevel, muted frame, disabled glyph)
                // in BOTH light and dark modes so non-pressable arrows don't look live.
                let (top, bottom) = if !enabled {
                    let flat = style::c(mix(bg, base, if dark { 0.25 } else { 0.28 }));
                    (flat, flat)
                } else if pressed {
                    (style::shade(&p, base, 1.2), style::shade(&p, base, 1.12))
                } else if hovered {
                    if !dark { (style::c(mix(base, bg, 0.05)), style::c(mix(base, bg, 0.35))) } else { (style::tint(base, 0.7), style::shade(&p, base, 1.02)) }
                } else if !dark {
                    (style::c(mix(base, bg, 0.14)), style::c(mix(base, bg, 0.52)))
                } else {
                    (style::tint(base, 0.85), style::shade(&p, base, 1.06))
                };
                let border = if enabled {
                    style::shade(&p, bg, 1.6)
                } else if dark {
                    style::c(mix(bg, p.panel_text, 0.18))
                } else {
                    style::shade(&p, bg, 1.3)
                };
                let inner = style::inset(g, b, 1.0);
                style::vgradient(g, inner, top, bottom);
                style::frame_rect(g, b, border);
                if pressed {
                    style::bevel(g, inner, style::shade(&p, base, 1.35), style::shade(&p, base, 1.1));
                } else if enabled {
                    style::bevel(g, inner, style::c(p.shine), style::shade(&p, base, 1.2));
                }

                let ink = if enabled { style::c(p.control_text) } else { style::disabled_text(&p) };
                let scale = g.scale_factor();
                // Unified stroke across all four glyphs: 1px at 1×, 2px at 1.5×, 3px at 2×.
                let sw_px = (1.35 * scale).round().max(1.0);
                let sw = px(sw_px / scale);
                let align_axis = |v: Pixels| -> Pixels {
                    let p_val = (f32::from(v) * scale).round();
                    let snapped = if (sw_px as i32) % 2 == 1 { p_val + 0.5 } else { p_val };
                    px(snapped / scale)
                };
                let off = if pressed { style::hairline(g) } else { px(0.0) };
                let cx_pt = align_axis(b.center().x + off);
                let cy_pt = align_axis(b.center().y + off);
                match btn {
                    NavBtn::Back => {
                        let mut path = PathBuilder::stroke(sw);
                        path.move_to(point(cx_pt + px(3.5), cy_pt));
                        path.line_to(point(cx_pt - px(3.5), cy_pt));
                        path.move_to(point(cx_pt - px(0.5), cy_pt - px(3.0)));
                        path.line_to(point(cx_pt - px(3.5), cy_pt));
                        path.line_to(point(cx_pt - px(0.5), cy_pt + px(3.0)));
                        if let Ok(path) = path.build() {
                            g.paint_path(path, ink);
                        }
                    }
                    NavBtn::Forward => {
                        let mut path = PathBuilder::stroke(sw);
                        path.move_to(point(cx_pt - px(3.5), cy_pt));
                        path.line_to(point(cx_pt + px(3.5), cy_pt));
                        path.move_to(point(cx_pt + px(0.5), cy_pt - px(3.0)));
                        path.line_to(point(cx_pt + px(3.5), cy_pt));
                        path.line_to(point(cx_pt + px(0.5), cy_pt + px(3.0)));
                        if let Ok(path) = path.build() {
                            g.paint_path(path, ink);
                        }
                    }
                    NavBtn::Up => {
                        let mut path = PathBuilder::stroke(sw);
                        path.move_to(point(cx_pt, cy_pt + px(3.5)));
                        path.line_to(point(cx_pt, cy_pt - px(3.5)));
                        path.move_to(point(cx_pt - px(3.0), cy_pt - px(0.5)));
                        path.line_to(point(cx_pt, cy_pt - px(3.5)));
                        path.line_to(point(cx_pt + px(3.0), cy_pt - px(0.5)));
                        if let Ok(path) = path.build() {
                            g.paint_path(path, ink);
                        }
                    }
                    NavBtn::Home | NavBtn::Info | NavBtn::QuickLook => {
                        let icon = match btn {
                            NavBtn::Home => "home",
                            NavBtn::Info => "info",
                            _ => "page-view",
                        };
                        let glyph = style::snap_centred(g, point(b.center().x + off, b.center().y + off), 16., 16.);
                        olo_kit::icons::paint_faded(g, glyph, icon, if enabled { 1. } else { 0.45 });
                    }
                    NavBtn::Refresh => {
                        // 300° clockwise arc opening at top-right (2 o'clock → 12 o'clock),
                        // with the exact same open chevron head as ← → ↑ at 12 o'clock
                        // pointing clockwise (+X) so it reads unmistakably as Refresh at 1×–2×.
                        let r = 3.5_f32;
                        let a_start = -std::f32::consts::FRAC_PI_6; // 2 o'clock (-30°)
                        let a_end = 1.5 * std::f32::consts::PI; // 12 o'clock (270°)
                        let mut arc = PathBuilder::stroke(sw);
                        let steps = 20;
                        for s in 0..=steps {
                            let a = a_start + (s as f32 / steps as f32) * (a_end - a_start);
                            let pt = point(cx_pt + px(r * a.cos()), cy_pt + px(r * a.sin()));
                            if s == 0 {
                                arc.move_to(pt);
                            } else {
                                arc.line_to(pt);
                            }
                        }
                        // Open chevron centered on the 12 o'clock stroke endpoint pointing right.
                        let tx = cx_pt + px(0.5);
                        let ty = cy_pt - px(r);
                        arc.move_to(point(tx - px(2.2), ty - px(2.2)));
                        arc.line_to(point(tx, ty));
                        arc.line_to(point(tx - px(2.2), ty + px(2.2)));
                        if let Ok(path) = arc.build() {
                            g.paint_path(path, ink);
                        }
                    }
                }
                olo_kit::agent::record(g, olo_kit::agent::Node { role: "Button", name: Some(label.into()), bounds: b, enabled, clickable: enabled, ..Default::default() });
            })
            .w(px(NAV_BTN_W))
            .h(px(NAV_BTN_H))
            .cursor(if enabled { CursorStyle::PointingHand } else { CursorStyle::Arrow })
            .on_hover(cx.listener(move |f: &mut FolderWin, over: &bool, cx| {
                let next = if *over { Some(btn) } else { f.nav_hover.filter(|&h| h != btn) };
                if next != f.nav_hover {
                    f.nav_hover = next;
                    cx.invalidate();
                }
            }))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |f: &mut FolderWin, _: &MouseDownEvent, cx| {
                    if enabled {
                        f.nav_press = Some(btn);
                        cx.invalidate();
                    }
                }),
            )
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(move |f: &mut FolderWin, _: &MouseUpEvent, cx| {
                    if f.nav_press.take() == Some(btn) && enabled {
                        if f.hosted.is_some() {
                            if !f.otalk_command(cmd, cx) {
                                cx.invalidate();
                            }
                        } else {
                            f.run(cmd, cx);
                        }
                    } else {
                        cx.invalidate();
                    }
                }),
            );
            olo_kit::tip::on(el, format!("nav-{cmd}"), tip)
        };

        let mut location = controls.find("FolderLocation").map(|part| {
            let editable = part.flag("editable");
            let shown_path = fs::shown_place(&loc);
            let path_well: Element = if let Some(pe) = &self.path_edit {
                let scale = cx.scale_factor();
                let line_pt = style::line_pixels(scale) / scale;
                let bevel_inset = 2.0 * line_pt;
                let has_error = pe.error.is_some();
                let mut inner = div().absolute().inset(px(bevel_inset)).flex().flex_row().items_center();
                if let Some(host) = &pe.remote_host {
                    let regular = style::ui_font(FontWeight::NORMAL);
                    let est_well_w = (f32::from(cx.viewport_size().width) - 148.0).max(120.0);
                    let max_prefix_w = (est_well_w * 0.40).min(HOST_MAX_W);
                    let max_host_w = (max_prefix_w - (HOST_PAD_L + HOST_DOT_D + HOST_DOT_GAP + HOST_PAD_R)).max(24.0);
                    let host_fit = style::fit_with(&olo_kit::thread_text_system(), SharedString::from(host.clone()), style::SMALL_SIZE, &regular, px(max_host_w));
                    let host_w = f32::from(style::text_width(host_fit.clone(), style::SMALL_SIZE, regular));
                    let chip_w = (((HOST_PAD_L + HOST_DOT_D + HOST_DOT_GAP + host_w + HOST_PAD_R).max(24.0) + line_pt) * scale).round() / scale;
                    let chip = canvas(move |g, b| {
                        let p = theme::palette();
                        let line = style::hairline(g);
                        let div_x = style::snap_coord(g, b.right() - line);
                        let baseline = style::snap_coord(g, b.center().y + px(0.5 + style::SMALL_SIZE * style::CAP_HEIGHT / 2.0));
                        paint_remote_host_chip(g, Bounds::from_corners(b.origin, point(div_x, b.bottom())), div_x, baseline, &host_fit, is_connecting, is_disconnected, &p);
                    })
                    .flex_shrink_0()
                    .w(px(chip_w))
                    .h_full();
                    inner = inner.child(chip);
                }
                // `.pt(px(1.0))` shifts TextField's center down by 0.5 pt so the 14 pt
                // selection highlight sits symmetrically (1 pt above / 1 pt below) inside
                // the 16 pt cavity and matches display-mode text with zero vertical shift.
                inner = inner.child(div().flex_1().min_w_0().h_full().pt(px(1.0)).pl(px(NAV_TEXT_PAD_L)).pr(px(if pe.pending_shown { 2.0 } else { 5.0 })).child(&pe.field));
                if pe.pending_shown {
                    let started = pe.pending_since.unwrap_or_else(Instant::now);
                    let spinner = canvas(move |g, b| {
                        let phase = (started.elapsed().as_secs_f32() * 7.5) % std::f32::consts::TAU;
                        g.paint_again_within(PATH_SPINNER_TICK.as_secs_f64());
                        let p = theme::palette();
                        let dark = p.mode == olo_theme::ThemeMode::Dark;
                        let ink = style::c(if dark { olo_theme::rgb(0x8C, 0x9D, 0xB3) } else { olo_theme::rgb(0x5E, 0x6E, 0x84) });
                        let scale = g.scale_factor();
                        let sw = px((1.4 * scale).round().max(1.0) / scale);
                        let c = b.center();
                        let r = 4.0_f32;
                        let mut arc = PathBuilder::stroke(sw);
                        let steps = 18;
                        for s in 0..=steps {
                            let a = phase + (s as f32 / steps as f32) * 1.5 * std::f32::consts::PI;
                            let pt = point(c.x + px(r * a.cos()), c.y + px(r * a.sin()));
                            if s == 0 {
                                arc.move_to(pt);
                            } else {
                                arc.line_to(pt);
                            }
                        }
                        if let Ok(path) = arc.build() {
                            g.paint_path(path, ink);
                        }
                    })
                    .flex_shrink_0()
                    .w(px(16.0))
                    .h_full();
                    inner = inner.child(spinner);
                }
                let field_ref = pe.field.downgrade();
                olo_kit::control_canvas(move |g, b, state| {
                    let p = theme::palette();
                    style::fill_rect(g, style::inset(g, b, 2.0), style::c(p.document_background));
                    if has_error {
                        let d = style::snap(g, b);
                        let w = style::hairline(g);
                        style::bevel(g, d, style::tint(p.panel_background, 1.147), style::c(p.shine));
                        let inner_b = Bounds::from_corners(point(d.origin.x + w, d.origin.y + w), point(d.right() - w, d.bottom() - w));
                        style::frame_rect(g, inner_b, style::c(p.failure));
                    } else {
                        style::sunken(g, b, &p, state.focused);
                    }
                })
                .paint_key(has_error as u64)
                .relative()
                .w_full()
                .h(px(NAV_BTN_H))
                .keeps_focus()
                .focus_within()
                .on_mouse_down(MouseButton::Left, move |_, cx| {
                    field_ref.focus(cx);
                })
                .on_focus_changed(cx.listener(|f: &mut FolderWin, has: &bool, cx| {
                    if !*has {
                        f.end_path_edit_from_blur(cx);
                    }
                }))
                .child(inner)
                .into_any_element()
            } else {
                let path_tip: SharedString = match &remote {
                    _ if !editable => shown_path.clone().into(),
                    Some(rex) => {
                        let status = if is_connecting {
                            olo_kit::words::tr("Connecting…")
                        } else if is_disconnected {
                            olo_kit::words::tr("Not connected")
                        } else {
                            olo_kit::words::tr("Connected")
                        };
                        format!("{} · {} · {}", self.host_shown(rex), status, olo_kit::words::tr("Click to edit location")).into()
                    }
                    None => "Click to edit location".into(),
                };
                let host_shown = remote.as_ref().map(|rex| self.host_shown(rex)).unwrap_or_default();
                let hosted = self.hosted.is_some();
                olo_kit::tip::on(
                    canvas(move |g, b| {
                        let p = theme::palette();
                        let line = style::hairline(g);
                        style::fill_rect(g, b, style::c(p.document_background));
                        // Inside the 2-hairline BeOS sunken bevel.
                        let cavity = Bounds::from_corners(point(b.left() + line * 2.0, b.top() + line * 2.0), point(b.right() - line * 2.0, b.bottom() - line * 2.0));
                        let font = style::ui_font(FontWeight::NORMAL);
                        let cy = cavity.center().y;
                        // Matches edit-mode TextField baseline (shifted +0.5 pt) for zero vertical shift on click.
                        let baseline = style::snap_coord(g, cy + px(0.5 + style::SMALL_SIZE * style::CAP_HEIGHT / 2.0));
                        let doc_ink =
                            if is_disconnected { style::c(olo_theme::readable(mix(p.document_text, p.document_background, 0.40), p.document_background, 4.8)) } else { style::c(p.document_text) };
                        if let Some(rex) = &remote {
                            let max_prefix_w = (f32::from(cavity.size.width) * 0.40).min(HOST_MAX_W);
                            let max_host_w = (max_prefix_w - (HOST_PAD_L + HOST_DOT_D + HOST_DOT_GAP + HOST_PAD_R)).max(24.0);
                            let host_fit = style::fit_with(&olo_kit::thread_text_system(), SharedString::from(host_shown.clone()), style::SMALL_SIZE, &font, px(max_host_w));
                            let host_w = f32::from(style::text_width(host_fit.clone(), style::SMALL_SIZE, font.clone()));
                            let badge_w = (HOST_PAD_L + HOST_DOT_D + HOST_DOT_GAP + host_w + HOST_PAD_R).min(f32::from(cavity.size.width) - 24.0).max(24.0);
                            let div_x = style::snap_coord(g, cavity.left() + px(badge_w));
                            paint_remote_host_chip(g, Bounds::from_corners(cavity.origin, point(div_x, cavity.bottom())), div_x, baseline, &host_fit, is_connecting, is_disconnected, &p);

                            let path_x = div_x + line + px(NAV_TEXT_PAD_L);
                            let avail = (cavity.right() - px(6.0) - path_x).max(px(0.0));
                            paint_path_tail(g, path_x, baseline, &rex.path, style::SMALL_SIZE, font, doc_ink, avail);
                        } else if hosted {
                            embedded::paint_location(g, cavity, baseline, &shown_path, font, doc_ink);
                        } else {
                            let path_x = cavity.left() + px(NAV_TEXT_PAD_L);
                            let avail = (cavity.right() - px(6.0) - path_x).max(px(0.0));
                            paint_path_tail(g, path_x, baseline, &shown_path, style::SMALL_SIZE, font, doc_ink, avail);
                        }
                        style::sunken(g, b, &p, false);
                        olo_kit::agent::record(
                            g,
                            olo_kit::agent::Node {
                                role: if editable { "Button" } else { "Label" },
                                name: Some(format!("Path: {shown_path}").into()),
                                bounds: b,
                                enabled: true,
                                clickable: editable,
                                ..Default::default()
                            },
                        );
                    })
                    .w_full()
                    .h(px(NAV_BTN_H))
                    .cursor(if editable { CursorStyle::IBeam } else { CursorStyle::Arrow })
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |f: &mut FolderWin, _: &MouseDownEvent, cx| {
                            if editable {
                                f.begin_path_edit(cx);
                            }
                        }),
                    ),
                    "nav-path",
                    path_tip,
                )
            };
            div().flex_1().min_w_0().child(path_well)
        });

        let bg = canvas(|g, b| {
            let p = theme::palette();
            style::fill_rect(g, b, style::c(p.panel_background));
            let y = b.bottom() - style::hairline(g);
            style::hline(g, b.left(), b.right(), y, style::shade(&p, p.panel_background, 1.3));
        })
        .absolute()
        .inset_0();

        // A leading picture shares the file icons' left edge. The
        // surrounding button extends half its extra width to each side.
        let inset = if controls.children.first().is_some_and(|p| matches!(p.kind.as_str(), "FolderHome" | "FolderInfo" | "FolderQuickLook")) {
            m::SPACING - (NAV_BTN_W - items::MINI) / 2.
        } else {
            m::CELL_INSET
        };
        let mut row = div().relative().w_full().h(px(NAV_HEIGHT)).px(px(inset)).flex().flex_row().items_center().gap(px(m::TIGHT)).child(bg);
        let selected = !self.current().1.selected.is_empty() && self.path_edit.is_none();
        for control in &controls.children {
            let item = match control.kind.as_str() {
                "FolderBack" => nav_button(NavBtn::Back, "Back", "Back", can_back, "back", cx),
                "FolderForward" => nav_button(NavBtn::Forward, "Forward", "Forward", can_fwd, "forward", cx),
                "FolderUp" => nav_button(NavBtn::Up, "Up", "Open Parent", can_up, "parent", cx),
                "FolderHome" => nav_button(NavBtn::Home, "Home", "Home", true, "go-home", cx),
                "FolderRefresh" => nav_button(NavBtn::Refresh, "Refresh", "Refresh", can_refresh, "reload", cx),
                "FolderQuickLook" => nav_button(NavBtn::QuickLook, "Quick Look", "Quick Look", selected, "quick-look", cx),
                "FolderInfo" => nav_button(NavBtn::Info, "Get Info", "Get Info", true, "info", cx),
                "FolderLocation" => {
                    let Some(well) = location.take() else { continue };
                    well
                }
                _ => continue,
            };
            row = row.child(item);
        }
        Some(row)
    }

    /// Designed empty/error state shown inside the document canvas when a remote
    /// host isn't connected, no Rex client runs, or a folder can't be read.
    fn error_view(&self, err: &str, cx: &mut Cx<Self>) -> Element {
        let rex = fs::rex_path(&self.path);
        let is_armada = rex.as_ref().is_some_and(|rp| rp.scheme == fs::RemoteScheme::Armada);
        let is_rex_stopped = matches!(self.remote_state, Some(crate::remote::HostState::RexNotRunning)) || err == fs::rex_stopped();
        let is_remote_conn =
            is_rex_stopped || (rex.is_some() && matches!(self.remote_state, Some(crate::remote::HostState::Disconnected | crate::remote::HostState::Error(_) | crate::remote::HostState::Unknown)));
        let (title, body): (String, String) = if is_rex_stopped {
            (olo_kit::tr!("Olo Rex Client isn’t running").to_owned(), olo_kit::tr!("Open it to browse files on remote hosts.").to_owned())
        } else if let Some(rp) = &rex
            && is_remote_conn
        {
            // (A host of Olo Agent Armada's is connected in its own window, by name.)
            let how = if is_armada { olo_kit::tr!("Connect to this host to see its files.") } else { olo_kit::tr!("Connect it in Olo Rex Client to browse its files.") };
            (olo_kit::tr!("{} isn’t connected", self.host_shown(rp)), how.to_owned())
        } else if let Some(rp) = &rex
            && self.remote_state.as_ref().is_some_and(crate::remote::HostState::is_connecting)
        {
            // (The listing was refused for that alone, so there is no reason to give.)
            (olo_kit::tr!("Connecting to “{}”…", self.host_shown(rp)), String::new())
        } else if let Some(rp) = &rex {
            (olo_kit::tr!("Couldn’t open folder on {}", self.host_shown(rp)), olo_kit::words::of_said(err))
        } else {
            (olo_kit::tr!("Couldn’t open folder").to_owned(), err.to_owned())
        };
        let is_remote = fs::is_remote(&self.path);
        let remote_icon = if is_armada { "agent-armada" } else { "rex" };

        let icon = canvas(move |g, b| {
            let p = theme::palette();
            let icon_rect = style::snap_centred(g, b.center(), 32.0, 32.0);
            olo_kit::icons::paint(g, icon_rect, if is_remote { remote_icon } else { "folder" });
            if is_remote_conn {
                // Unplugged red badge with crisp white × at bottom-right of the 32pt icon.
                let badge_c = style::snap_centred(g, point(icon_rect.right() - px(4.0), icon_rect.bottom() - px(4.0)), 12.0, 12.0).center();
                g.paint_sector(badge_c, px(0.0), px(6.5), 0.0, std::f32::consts::TAU, style::c(p.document_background));
                g.paint_sector(badge_c, px(0.0), px(5.5), 0.0, std::f32::consts::TAU, style::c(p.failure));
                style::close_mark(g, badge_c, 5.0, style::c([255, 255, 255, 255]));
            }
        })
        .w(px(40.0))
        .h(px(40.0));

        let title_el = {
            let t = title.clone();
            canvas(move |g, b| {
                let p = theme::palette();
                let at = style::label_fit(
                    g,
                    b.center().x,
                    b.center().y,
                    Align::Center,
                    t.clone(),
                    style::PLAIN_SIZE,
                    style::ui_font(FontWeight::BOLD),
                    style::c(p.document_text),
                    (b.size.width - px(24.0)).max(px(0.0)),
                );
                olo_kit::agent::record(g, olo_kit::agent::Node::label(t.clone(), at));
            })
            .w_full()
            .h(px(m::LABEL_ROW))
        };

        let body_el = (!body.is_empty()).then(|| {
            let msg = body.clone();
            canvas(move |g, b| {
                let p = theme::palette();
                // Readable secondary contrast (>= 4.8:1) on document_background in both themes.
                let ink = style::c(olo_theme::readable(mix(p.document_text, p.document_background, 0.42), p.document_background, 4.8));
                let at =
                    style::label_fit(g, b.center().x, b.center().y, Align::Center, msg.clone(), style::PLAIN_SIZE, style::ui_font(FontWeight::NORMAL), ink, (b.size.width - px(24.0)).max(px(0.0)));
                olo_kit::agent::record(g, olo_kit::agent::Node::label(msg.clone(), at));
            })
            .w_full()
            .h(px(m::LABEL_ROW))
            .mt(px(4.0))
        });

        let retry = cx.listener(|f: &mut FolderWin, _: &ClickEvent, cx| {
            f.run("reload", cx);
        });
        let again = Button::new("Try Again").on_click(retry);
        let buttons = div().flex().flex_row().items_center();
        let buttons = if is_remote_conn && !is_armada {
            // (At this host, whose page there has the button that connects it.)
            let path = self.path.clone();
            let open = Button::new("Open Olo Rex Client").default(true).on_click(move |_, _| fs::open_in_rex([path.clone()]));
            buttons.gap(px(m::SPACING + 2.0)).child(again).child(open)
        } else {
            buttons.child(again.default(true))
        };

        let bg = canvas(|g, b| {
            let p = theme::palette();
            style::fill_rect(g, b, style::c(p.document_background));
        })
        .absolute()
        .inset_0();

        div()
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .items_center()
            .child(bg)
            .child(div().flex_1())
            .child(div().w_full().flex().flex_col().items_center().child(icon).child(div().h(px(8.0))).child(title_el).children(body_el).child(div().h(px(12.0))).child(buttons))
            .child(div().flex_1())
            .child(div().h(px(32.0)).flex_shrink_0())
            .into_any_element()
    }

    /// The status row normally shows the count on the left and free space
    /// on the right. A layer can reverse them or omit either. A scroll bar and
    /// its etched edge tall: the small text's line under the edge (as
    /// tall as a bar, it ran a line past the window's bottom). The edge
    /// is two lines of device pixels, so what's under it is the scroll
    /// bar's height at every scale (at 1.5× it was a pixel taller), and
    /// it's that the text is centred in.
    fn count_bar(&self, cx: &WindowCx) -> Element {
        let layout = self.folder_layout().find("FolderStatus");
        let count_part = layout.and_then(|p| p.find("FolderCount"));
        let show_selected = count_part.is_some_and(|p| p.flag("selection"));
        let show_free = layout.is_some_and(|p| p.find("FolderFreeSpace").is_some());
        let free_first = layout.and_then(|p| p.children.first()).is_some_and(|p| p.kind == "FolderFreeSpace");
        let (entries, list) = self.current();
        let omitted = self.active_pane().map_or(self.omitted_names, |p| p.omitted_names);
        let n = entries.len();
        let loading = self.loading && self.entries.is_empty() && self.error.is_none();
        let is_connecting = matches!(self.remote_state, Some(crate::remote::HostState::Connecting | crate::remote::HostState::Reconnecting));
        let path_error = self.path_edit.as_ref().and_then(|pe| pe.error.clone());
        let path_pending = self.path_edit.as_ref().is_some_and(|pe| pe.pending_shown);
        let items = |n| olo_kit::words::grouped_count(n, "1 item", "{n} items");
        let (count, muted_count, error_count) = if let Some(err) = path_error {
            (err, false, true)
        } else if path_pending {
            (olo_kit::tr!("Opening…").to_owned(), true, false)
        } else if self.error.is_some() {
            let status = if is_connecting {
                olo_kit::tr!("Connecting…").to_owned()
            } else if fs::is_remote(&self.path) && self.remote_state != Some(crate::remote::HostState::Connected) {
                olo_kit::tr!("Not connected").to_owned()
            } else {
                String::new()
            };
            (status, true, false)
        } else if loading {
            let found = self.listed.load(std::sync::atomic::Ordering::Relaxed);
            let label = if is_connecting {
                olo_kit::tr!("Connecting…").to_owned()
            } else if found == 0 {
                olo_kit::tr!("Loading…").to_owned()
            } else {
                olo_kit::tr!("Loading… {}", items(found))
            };
            (label, true, false)
        } else if count_part.is_none() {
            (String::new(), false, false)
        } else {
            let text = match (n, if show_selected { list.selected.len() } else { 0 }) {
                (n, 0) => items(n as u64),
                (n, s) => olo_kit::tr!("{} of {} selected", style::integer(s as u64), style::integer(n as u64)),
            };
            if omitted > 0 {
                let warning = olo_kit::words::count(omitted, "1 file couldn’t be read.", "{n} files couldn’t be read.");
                (format!("{text} · {warning}"), false, true)
            } else {
                (text, false, false)
            }
        };
        let free = if !show_free || self.error.is_some() || error_count { None } else { self.free_space() };
        let free = free.map(|bytes| olo_kit::tr!("{} free", fs::format_size(bytes))).unwrap_or_default();
        let status = [(count.into(), None), (free.into(), Some(0))];
        // (The list view's own sunken frame edges it: an etched edge
        // under that one too crowded the two, a line apart.)
        let etched = self.view != ViewMode::List || self.error.is_some();
        canvas(move |g, b| {
            let p = theme::palette();
            let line = style::hairline(g);
            if etched {
                style::hline(g, b.left(), b.right(), b.top(), style::shade(&p, p.panel_background, 1.3));
                style::hline(g, b.left(), b.right(), b.top() + line, style::c(p.shine));
            } else {
                style::fill_rect(g, Bounds::from_corners(b.origin, point(b.right(), b.top() + line * 2.0)), style::c(p.panel_background));
            }
            // Below the two-line etched edge.
            let under = Bounds::from_corners(point(b.left(), b.top() + line * 2.0), b.bottom_right());
            style::fill_rect(g, under, style::c(p.panel_background));
            let cy = under.center().y;
            let font = style::ui_font(FontWeight::NORMAL);
            // Readable secondary ink (>= 4.8:1 in both light and dark modes).
            let quiet_ink = style::c(olo_theme::readable(mix(p.panel_text, p.panel_background, 0.38), p.panel_background, 4.8));
            let err_ink = style::c(olo_theme::readable(p.failure, p.panel_background, 4.8));
            let left = b.left() + px(m::CELL_INSET);
            let right = b.right() - px(m::CELL_INSET);
            let avail = (right - left).max(px(0.));
            let mut parts = style::status_parts(&status, px(m::SPACING), avail);
            // A layout may show free space alone. Empty parts are omitted.
            let count = if status[0].0.is_empty() { None } else { parts.next() };
            let free = parts.next();
            if let Some(count) = count {
                let ink = if error_count {
                    err_ink
                } else if muted_count {
                    quiet_ink
                } else {
                    style::c(p.panel_text)
                };
                let (x, align) = if free_first && free.is_some() { (right, Align::Right) } else { (left, Align::Left) };
                let at = style::label_fit(g, x, cy, align, count.clone(), style::SMALL_SIZE, font.clone(), ink, avail);
                olo_kit::agent::record(g, olo_kit::agent::Node::label(count.clone(), at));
            }
            if let Some(text) = free {
                let (x, align) = if free_first { (left, Align::Left) } else { (right, Align::Right) };
                let at = style::label(g, x, cy, align, text.clone(), style::SMALL_SIZE, font, quiet_ink);
                olo_kit::agent::record(g, olo_kit::agent::Node::label(text.clone(), at));
            }
        })
        .w_full()
        .h(px(Self::count_bar_height(cx.scale_factor())))
        .into_any_element()
    }

    /// The count bar's height in points at `scale`, whole device pixels:
    /// its edge's two lines, and under them the device pixels the scroll
    /// bar above it covers. That bar is `SCROLL_BAR` from its bottom, on a
    /// pixel (this bar's top), so its top at a half pixel rounds down
    /// onto the next: 17.5 pixels at 1.25× cover 17, 24.5 at 1.75× 24
    /// (half rounded down). Measured at 1×, 1.25×, 1.5×, 1.75× and 2×:
    /// 14, 17, 21, 24 and 28, the scroll bar's own.
    fn count_bar_height(scale: f32) -> f32 {
        let under = (SCROLL_BAR * scale - 0.5).ceil();
        (under + 2.0 * style::line_pixels(scale)) / scale
    }

    /// The free space where the active folder is, reported off the UI thread by
    /// the listing worker (and debounced async refreshes on local disk changes;
    /// never calls `statvfs` on the UI thread).
    fn free_space(&self) -> Option<u64> {
        match self.active_pane() {
            Some(p) => p.free_bytes,
            None => self.free_bytes,
        }
    }

    /// Refresh local free space off the UI thread after incremental watcher
    /// changes (single-flight with leading + trailing 3 s debounce and
    /// directory-generation/sequence checks so bursts of disk writes never
    /// accumulate `statvfs` threads or apply stale results).
    pub(crate) fn refresh_free_space_async(&mut self, cx: &mut Cx<Self>) {
        let dir = self.current_dir();
        if fs::is_remote(&dir) {
            return;
        }
        let target_gen = match self.active_pane() {
            Some(p) => p.generation,
            None => self.root_generation,
        };
        if let Some(p) = self.active_pane_mut() {
            p.free_dirty = false;
        }
        if self.free_refresh_in_flight {
            self.free_refresh_queued = true;
            return;
        }
        const DEBOUNCE: Duration = Duration::from_secs(3);
        if let Some(last) = self.free_refresh_at {
            let elapsed = last.elapsed();
            if elapsed < DEBOUNCE {
                if !self.free_refresh_pending {
                    self.free_refresh_pending = true;
                    cx.after_do(DEBOUNCE.saturating_sub(elapsed), |f, cx| {
                        f.free_refresh_pending = false;
                        f.refresh_free_space_async(cx);
                    });
                }
                return;
            }
        }
        self.free_refresh_at = Some(Instant::now());
        self.free_refresh_in_flight = true;
        self.free_refresh_queued = false;
        self.free_refresh_seq = self.free_refresh_seq.wrapping_add(1);
        let seq = self.free_refresh_seq;
        let to = self.loader.to.clone();
        std::thread::spawn(move || {
            let free_bytes = fs::folder_free_bytes(&dir);
            to.send(FolderMsg::FreeSpace { path: dir, generation: Some(target_gen), seq: Some(seq), free_bytes });
        });
    }

    fn active_pane_mut(&mut self) -> Option<&mut Pane> {
        (self.view == ViewMode::Columns && self.active > 0).then(|| self.active - 1).and_then(|k| self.panes.get_mut(k))
    }

    fn has_entry_in(&self, parent: &Path, item: &Path) -> bool {
        if parent == self.path {
            !self.loading && self.entries.iter().any(|e| e.path == *item)
        } else if let Some(p) = self.panes.iter().find(|p| p.path == *parent) {
            !p.loading && p.entries.iter().any(|e| e.path == *item)
        } else {
            false
        }
    }

    /// Listing a big folder shows its count growing: shown again a few
    /// times a second while it lists.
    fn poll_while_loading(&mut self, cx: &mut Cx<Self>) {
        let loading = self.loading && self.entries.is_empty() && self.error.is_none();
        if !loading || self.polling {
            return;
        }
        self.polling = true;
        cx.after_do(Duration::from_millis(100), |f, cx| {
            f.polling = false;
            cx.invalidate();
        });
    }

    // ---- what's dragged over it, and dropped ---------------------------------

    /// The folder a drag would spring open, if it rests there: looked at
    /// again when it would be due.
    pub fn rest_on(&mut self, dir: Option<&Path>, cx: &mut Cx<Self>) {
        if self.spring.rest(dir) {
            cx.after_do(items::SPRING + Duration::from_millis(10), |f, _| {
                if let Some(dir) = f.spring.due() {
                    crate::holder().open_from(f.id, dir, None);
                }
            });
        }
    }

    /// What's dragged over the icon view at `at`.
    fn icon_drop_over(&mut self, o: &DropOffer, at: Point<Pixels>, cx: &mut Cx<Self>) -> Option<DropAccept> {
        if !self.icon_geo().view.contains(&at) {
            self.dropping = None;
            self.rest_on(None, cx);
            return None;
        }
        let over = self.icon_hit(at).map(|i| (i, &self.entries[i], self.list.selected.contains(&i)));
        let (accept, on) = self.drop_into(o, over, &self.current_dir());
        let spring_to = on.filter(|_| accept.is_some()).map(|i| self.entries[i].path.clone());
        self.dropping = accept.is_some().then_some((0, on));
        self.rest_on(spring_to.as_deref(), cx);
        accept
    }

    /// What's dragged over the list view at `at`: onto a folder's row, or
    /// (anywhere else over the rows) into the folder shown, as the icon
    /// view takes it. (The list view took no drops at all: a file dragged
    /// onto a folder there, or in from another window, was refused.)
    fn list_drop_over(&mut self, o: &DropOffer, at: Point<Pixels>, cx: &mut Cx<Self>) -> Option<DropAccept> {
        let Some(row) = self.list_model.row_under(at) else {
            self.dropping = None;
            self.rest_on(None, cx);
            return None;
        };
        let over = row.and_then(|i| self.entries.get(i).map(|e| (i, e, self.list.selected.contains(&i))));
        let (accept, on) = self.drop_into(o, over, &self.current_dir());
        let spring_to = on.filter(|_| accept.is_some()).map(|i| self.entries[i].path.clone());
        self.dropping = accept.is_some().then_some((0, on));
        self.rest_on(spring_to.as_deref(), cx);
        accept
    }

    /// Files or text dropped on the folder, or on a folder in it.
    fn take_dropped(&mut self, drop: Dropped, cx: &mut Cx<Self>) {
        let Some(target) = DropTarget::parse(&drop.target) else { return };
        // (A pane's own host's items, dragged within it: moved or copied there, as the drag
        // said, by its app.)
        let host_items = self.may_change() && self.pane.is_some() && drop.from_us && drop.mime == "text/uri-list" && {
            let paths = items::dropped_paths(&drop);
            !paths.is_empty() && paths.iter().all(|p| fs::is_remote(p))
        };
        if self.takes_file_copies() && !host_items {
            let DropTarget::Folder(dest) = target else { return };
            let (win, from, connection) = (self.id, self.current_dir(), crate::holder().connection_of(&dest));
            if let Some(name) = olo_kit::dropped::named_file(&drop.mime) {
                let files = crate::IncomingFiles::Named { name, data: drop.data };
                ask(FolderAsk::Incoming { win, from, dest, connection, files });
            } else {
                cx.work(move || drop.paths(), move |paths| FolderMsg::FilesPasted { win, from, dest, connection, paths, cut: false });
            }
            return;
        }
        let paths = items::dropped_paths(&drop);
        let dest = match target {
            DropTarget::Trash => {
                let trash = fs::trash_files();
                let paths: Vec<PathBuf> = paths.into_iter().filter(|p| !p.starts_with(&trash)).collect();
                if !paths.is_empty() {
                    ask(FolderAsk::Job { kind: JobKind::Trash, sources: paths, dest: None, origin: Some(self.id) });
                }
                return;
            }
            DropTarget::Place => return,
            DropTarget::Folder(dest) => dest,
        };
        if let Err(e) = crate::dropped_into_owned(drop, paths, dest, Some(self.id), cx) {
            self.error(e, cx);
        }
    }

    // ---- commands ------------------------------------------------------------

    /// A command from the menus, a context menu, a key, an agent.
    pub fn run(&mut self, cmd: &str, cx: &mut Cx<Self>) {
        if self.fixed_view() && matches!(cmd, "view-list" | "view-icons" | "view-mini" | "view-columns") {
            return;
        }
        if cmd == "empty-trash" && !olo_kit::tracker::can_empty_trash() {
            return;
        }
        // While editing the inline Navigator address bar, route Edit commands
        // to the address TextField so clicking Edit ▸ Copy/Paste/Undo/Select All
        // operates on the path text instead of folder files.
        if let Some(pe) = &self.path_edit {
            match cmd {
                "undo" => {
                    pe.field.update(cx, |f, cx| f.undo_step(cx));
                    cx.invalidate();
                    return;
                }
                "redo" => {
                    pe.field.update(cx, |f, cx| f.redo_step(cx));
                    cx.invalidate();
                    return;
                }
                "copy" => {
                    let text = {
                        let tf = pe.field.read(cx);
                        let sel = tf.selection();
                        (!sel.is_empty()).then(|| tf.text()[sel].to_owned())
                    };
                    if let Some(s) = text {
                        olo_kit::clipboard::write(olo_kit::ClipboardItem::new_string(s));
                    }
                    return;
                }
                "cut" => {
                    let text = {
                        let tf = pe.field.read(cx);
                        let sel = tf.selection();
                        (!sel.is_empty()).then(|| tf.text()[sel].to_owned())
                    };
                    if let Some(s) = text {
                        olo_kit::clipboard::write(olo_kit::ClipboardItem::new_string(s));
                        pe.field.update(cx, |f, cx| f.insert("", cx));
                        cx.invalidate();
                    }
                    return;
                }
                "paste" => {
                    pe.field.update(cx, |f, cx| f.paste_from_clipboard(cx));
                    cx.invalidate();
                    return;
                }
                "select-all" => {
                    pe.field.update(cx, |f, cx| f.select_all_text(cx));
                    cx.invalidate();
                    return;
                }
                "invert" | "rename" | "duplicate" | "link" | "trash" | "remote-delete" | "restore" | "open" | "quick-look" => return,
                _ => {}
            }
        }
        // (A pane asks its app only what it does there: Home is its folder.)
        if let Some(pane) = &self.pane {
            let incoming_paste = pane.incoming_files && matches!(cmd, "paste" | "paste-into");
            if PANE_NEVER.contains(&cmd)
                || cmd.starts_with("go-place:")
                || cmd.starts_with("compress")
                || cmd.starts_with("extract")
                || (!pane.changes && !incoming_paste && PANE_CHANGES.contains(&cmd))
                || (!pane.looks && matches!(cmd, "quick-look" | "info"))
                || (!pane.finds && cmd == "find")
            {
                return;
            }
            // A pane resolves the address on its host, with the same home
            // restriction and error handling as an address typed in the Navigator.
            if let Some(path) = cmd.strip_prefix("go-to:") {
                if self.editing.is_none() && self.path_edit.is_none() {
                    self.begin_path_edit(cx);
                    if let Some(pe) = &self.path_edit {
                        pe.field.update(cx, |f, cx| f.set_text(path, cx));
                    }
                    self.commit_path_edit(cx);
                }
                return;
            }
            match cmd {
                "go-home" => {
                    let home = pane.within.clone();
                    self.go_to(home, None, cx);
                    return;
                }
                "go-trash" => {
                    if let Some(trash) = self.pane_trash() {
                        self.go_to(trash, None, cx);
                    }
                    return;
                }
                // (Its app's own: Upload….)
                "upload" => {
                    crate::holder().pane_command(self.id, cmd);
                    return;
                }
                // (Asked of its app, which says what it would remove: Tracker's asks of
                // this computer's Trash.)
                "empty-trash" => {
                    ask(FolderAsk::Job { kind: JobKind::EmptyTrash, sources: Vec::new(), dest: self.pane_trash(), origin: Some(self.id) });
                    return;
                }
                _ => {}
            }
        }
        let (selected, entries, dir) = (self.selected_paths(), self.selected_entries(), self.current_dir());
        let job = |kind: JobKind, sources: Vec<PathBuf>, id: u64| ask(FolderAsk::Job { kind, sources, dest: None, origin: Some(id) });
        if (cmd.starts_with("compress") || cmd.starts_with("extract")) && crate::archives::command(cmd, selected.clone(), dir.clone(), self.id) {
            return;
        }
        // One of a launcher's actions (a web app's page), from its menu.
        if let Some(action) = cmd.strip_prefix(crate::launchers::ACTION) {
            if let [one] = entries.as_slice()
                && one.active_launcher().is_some()
            {
                crate::launchers::run_action(&one.path, action);
            }
            return;
        }
        let previous_view = self.view;
        match cmd {
            "quick-look" => ask(FolderAsk::QuickLook(self.id)),
            // (One folder: there, in this window. Several: a window each, as
            // one window can't be in several places; files by their apps,
            // together, so links that can't be opened are said once.)
            // (Links, to folders too, looked at as they are now on a worker,
            // which brings a folder one back here: `fs::open_files`.)
            "open" => {
                let (folders, files): (Vec<&Entry>, Vec<&Entry>) = entries.iter().partition(|e| e.is_dir && !e.is_link);
                let all_folders = entries.iter().filter(|e| e.is_dir).count();
                for e in &folders {
                    if all_folders > 1 {
                        crate::holder().open_from(self.id, e.path.clone(), Some(self.path.clone()));
                    } else {
                        self.open(e, cx);
                    }
                }
                let from = fs::OpenedFrom { win: self.id, path: self.path.clone(), folders: folders.len() };
                fs::open_files(&files.into_iter().cloned().collect::<Vec<_>>(), Some(from));
            }
            "open-new-window" => {
                for e in entries.iter().filter(|e| e.is_dir) {
                    if e.is_link {
                        let from = fs::OpenedFrom { win: self.id, path: self.path.clone(), folders: 0 };
                        fs::open_checked(std::slice::from_ref(e), Some(from), true);
                    } else {
                        crate::holder().open_from(self.id, e.path.clone(), Some(self.path.clone()));
                    }
                }
            }
            // The folder it's in (in column view, closing the deepest child
            // column or climbing Column 0 without re-selecting the child).
            "parent" => self.go_parent(cx),
            "new-folder" => {
                if let Some(rp) = fs::rex_path(&dir) {
                    let to = cx.messenger();
                    let dir_clone = dir.clone();
                    std::thread::spawn(move || {
                        let result = crate::remote::mkdir(&rp.join("New Folder"), true).map(|(p, e)| (p.to_path_buf(), e));
                        to.send(FolderMsg::Created { dir: dir_clone, result });
                    });
                } else {
                    match fs::new_folder_recorded(&dir) {
                        Ok((p, metadata)) => {
                            ask(FolderAsk::Made(olo_kit::words::tr("New Folder").into(), vec![(p.clone(), metadata)]));
                            self.add_entry(&p);
                            self.edit_name(&p, cx);
                        }
                        Err(e) => self.error(olo_kit::tr!("Couldn’t create a folder: {}", e), cx),
                    }
                }
            }
            "reload" => {
                self.end_path_edit(cx);
                self.reload(self.hidden);
            }
            "navigator" if self.hosted.is_some() => self.toggle_navigator(cx),
            "navigator" => ask(FolderAsk::ToggleNavigator),
            "terminal" => {
                if !fs::is_remote(&dir) {
                    fs::open_in_terminal(&dir);
                }
            }
            "rex" => fs::open_in_rex([dir]),
            "back" => self.go(-1, cx),
            "forward" => self.go(1, cx),
            // File ▸ New Window (⌘N): another window on this folder, as
            // it shows it, beside this one (always a new one).
            "new" if self.hosted.is_some() => self.new_window(dir, cx),
            "new" => ask(FolderAsk::NewWindow(dir, Some(self.view))),
            "new-window" => {
                if let Some(app) = entries.first().and_then(fs::running_app) {
                    fs::new_window(app);
                }
            }
            "group-windows" if !crate::holder().hosted() => fs::toggle_grouping(entries.first()),
            "terminal-selected" => {
                for e in entries.iter().filter(|e| e.is_dir && !fs::is_remote(&e.path)) {
                    fs::open_in_terminal(&e.path);
                }
            }
            "rex-selected" => fs::open_in_rex(entries.iter().filter(|e| e.is_dir).map(|e| e.path.clone())),
            "older-versions" => {
                if let Some(e) = entries.iter().find(|e| !e.is_dir && !fs::is_remote(&e.path)) {
                    crate::backups::older_versions(&e.path);
                }
            }
            "info" => {
                if entries.is_empty() {
                    if fs::is_remote(&dir) {
                        std::thread::spawn(move || {
                            if let Some(e) = fs::entry(&dir) {
                                ask(FolderAsk::GetInfo(vec![e]));
                            }
                        });
                    } else {
                        ask(FolderAsk::GetInfo(fs::entry(&dir).into_iter().collect()));
                    }
                } else {
                    ask(FolderAsk::GetInfo(entries));
                }
            }
            "rename" => {
                if let [p] = selected.as_slice() {
                    let p = p.clone();
                    self.edit_name(&p, cx);
                }
            }
            "duplicate" => {
                if !selected.is_empty() {
                    job(JobKind::Duplicate, selected, self.id);
                }
            }
            "link" => {
                if !fs::is_remote(&dir) {
                    let made: Vec<_> = selected.iter().filter_map(|p| fs::make_link(p).ok()).map(fs::recorded_link).collect();
                    ask(FolderAsk::Made(if made.len() == 1 { "Create Link" } else { "Create Links" }.into(), made));
                    ask(FolderAsk::ReloadAll);
                }
            }
            "undo" => ask(FolderAsk::UndoRedo(false, Some(self.id))),
            "redo" => ask(FolderAsk::UndoRedo(true, Some(self.id))),
            "trash" => {
                let host_trash = self.pane_trash();
                let takes = match &host_trash {
                    Some(trash) => !fs::starts_with_dir(&dir, trash),
                    None => !fs::is_remote(&dir),
                };
                if !selected.is_empty() && takes {
                    job(JobKind::Trash, selected, self.id);
                }
            }
            "remote-delete" => {
                if !selected.is_empty()
                    && let Some(rp) = fs::rex_path(&dir)
                {
                    let msg = match selected.as_slice() {
                        [one] => olo_kit::tr!("Permanently delete “{}” on {}? This cannot be undone.", fs::leaf_name(one), rp.host),
                        many => {
                            let warning = olo_kit::words::grouped_count(
                                many.len() as u64,
                                "Permanently delete 1 item on {}? This cannot be undone.",
                                "Permanently delete {n} items on {}? This cannot be undone.",
                            );
                            olo_kit::words::fill(&warning, &[&rp.host])
                        }
                    };
                    let id = self.id;
                    let _ = open_alert(cx, "Delete", "trash-full", &msg, &["Cancel", "Delete"], move |choice, _| {
                        if *choice == Some(1) {
                            ask(FolderAsk::Job { kind: JobKind::Delete, sources: selected.clone(), dest: None, origin: Some(id) });
                        }
                    });
                }
            }
            "restore" => {
                let top = self.pane_trash().unwrap_or_else(fs::trash_files);
                let items: Vec<PathBuf> = selected.into_iter().filter(|p| p.parent() == Some(top.as_path())).collect();
                if !items.is_empty() {
                    job(JobKind::Restore, items, self.id);
                }
            }
            "empty-trash" => crate::confirm_empty_trash(cx, self.id),
            "cut" | "copy" => {
                // As file managers copy files, so they paste into Chrome,
                // Slack, GTK's and Qt's apps and other file managers too.
                // (A host's, as its app offers them: other apps take them as a promise.)
                if !selected.is_empty() {
                    let cut = cmd == "cut";
                    let clip = crate::holder().clip_of(&selected, cut.then_some(&entries[..])).unwrap_or_else(|| olo_kit_base::clipboard::files(&selected, cut));
                    crate::copy_clip(clip);
                }
            }
            // (Into the folder showing; or, from a folder's own menu, into
            // that folder: `paste_place`.)
            "paste" | "paste-into" => {
                let dest = if cmd == "paste-into" { paste_place(&entries, &dir).0 } else { dir.clone() };
                let (win, files_only) = (self.id, self.takes_file_copies());
                let connection = if files_only { crate::holder().connection_of(&dest) } else { None };
                let to = cx.messenger();
                read_paste(files_only, move |found| {
                    let Some((mime, transfer)) = found else { return };
                    let data = match transfer {
                        Ok(data) => data,
                        Err(olo_kit::clipboard::ReadError::TooLarge) => {
                            to.send(FolderMsg::PasteDone(Err(olo_kit::words::tr("The clipboard item is too large to paste.").to_owned())));
                            return;
                        }
                        Err(olo_kit::clipboard::ReadError::Unavailable) => return,
                    };
                    if !files_only {
                        to.send(FolderMsg::Pasted(dest, Some((mime, data))));
                    } else if let Some((paths, cut)) = olo_kit_base::clipboard::copied_files(&mime, &data) {
                        to.send(FolderMsg::FilesPasted { win, from: dir, dest, connection, paths, cut });
                    }
                });
                return;
            }
            "select-all" | "invert" => {
                let (entries, list) = self.begin_active_selection();
                if cmd == "select-all" {
                    list.select_all(entries.len());
                } else {
                    list.invert(entries.len());
                }
                if self.view == ViewMode::Columns {
                    self.follow(self.active);
                    self.record_location();
                }
            }
            "view-icons" => self.set_view(ViewMode::Icons),
            "view-mini" => self.set_view(ViewMode::MiniIcons),
            "view-list" => self.set_view(ViewMode::List),
            "view-columns" => self.set_view(ViewMode::Columns),
            "hidden" => ask(FolderAsk::Hidden),
            "sort-default" => {
                self.sort = None;
                crate::sorts::remember(&self.path, None);
                self.resort();
            }
            "sort-name" | "sort-size" | "sort-modified" | "sort-kind" => {
                let key = match cmd {
                    "sort-size" => SortKey::Size,
                    "sort-modified" => SortKey::Modified,
                    "sort-kind" => SortKey::Kind,
                    _ => SortKey::Name,
                };
                self.sort = Some(match self.sort {
                    Some((k, asc)) if k == key => (key, !asc),
                    _ => (key, true),
                });
                crate::sorts::remember(&self.path, self.sort);
                self.resort();
            }
            // (The Go menu's places: there, in this window.)
            "go-home" => self.go_to(fs::home(), None, cx),
            "go-desktop" => self.go_to(fs::home().join("Desktop"), None, cx),
            "go-root" => self.go_to(PathBuf::from("/"), None, cx),
            "go-trash" => {
                let t = fs::trash_files();
                let _ = std::fs::create_dir_all(&t);
                self.go_to(t, None, cx);
            }
            "favorite-on" | "favorite-off" => {
                let on = cmd == "favorite-on";
                std::thread::spawn(move || {
                    crate::set_favorite(&dir, on);
                    crate::places_changed();
                });
                return;
            }
            "edit-location" => {
                if self.can_edit_location() {
                    self.begin_path_edit(cx);
                } else {
                    ask(FolderAsk::GoTo(self.location()));
                }
            }
            "go-to" => {
                self.end_path_edit(cx);
                ask(FolderAsk::GoTo(self.location()));
            }
            // (Agents': straight there.)
            c if c.starts_with("go-to:") => {
                if let Some(p) = crate::goto::parse(&c["go-to:".len()..], &dir) {
                    ask(FolderAsk::Reveal(p, false));
                }
            }
            // Open With ▸ an app (Always: and make it the kind's).
            c if olo_kit::open_with::is_command(c) => crate::open_with(c, &entries),
            c if play_on(c, &entries) => {}
            c if c.starts_with("go-place:") => {
                let dir = PathBuf::from(&c["go-place:".len()..]);
                if dir.is_dir() {
                    self.go_to(dir, None, cx);
                }
            }
            "find" => ask(FolderAsk::Find),
            // (A pane is closed by the window holding it.)
            "close" if self.pane.is_some() => ask(FolderAsk::Closed(self.id)),
            "close" => cx.close_window(),
            "quit" => ask(FolderAsk::Quit),
            _ => {}
        }
        if self.hosted.is_some() && self.view != previous_view {
            cx.emit(embedded::mode_name(self.view).to_owned());
        }
        cx.invalidate();
    }

    /// What a Paste found on the clipboard: files (copied, or cut to move
    /// them), a picture (a file of it), or text (a clipping, as a drop of
    /// text makes).
    fn pasted(win: u64, dir: &Path, mime: &str, data: Vec<u8>) -> Result<(), String> {
        // A host's items, promised by the app that reaches it: it makes them here.
        if mime == olo_kit_base::promise::MIME {
            crate::claim_promise(&data, dir);
            return Ok(());
        }
        if olo_kit_base::clipboard::FILES.contains(&mime) {
            // A list that names no file here pastes nothing, not its text.
            let Some((paths, cut)) = olo_kit_base::clipboard::copied_files(mime, &data) else {
                return Ok(());
            };
            // A copied Armada address alone cannot deliver a file to Tracker. Leave a
            // refused Cut intact, including any other files in the same offer.
            let armada = |path: &Path| path.to_str().is_some_and(|s| s.starts_with(fs::ARMADA_SCHEME));
            if !armada(dir) && paths.iter().any(|path| armada(path)) {
                return Err(crate::remote::armada_address_error().to_owned());
            }
            // Nothing goes into itself.
            if let Some(p) = paths.iter().find(|p| fs::starts_with_dir(dir, p) && (fs::is_remote(p) || p.is_dir())) {
                let name = fs::leaf_name(p);
                return Err(olo_kit::tr!("“{}” can’t go inside itself.", name));
            }
            if cut {
                // Moved: the clipboard has them where they are now, copied.
                let moved: Option<Vec<PathBuf>> = paths
                    .iter()
                    .map(|p| {
                        if fs::is_remote(p) {
                            Some(fs::join_name(dir, &fs::leaf_name(p)))
                        } else if fs::is_remote(dir) {
                            Some(fs::join_name(dir, p.file_name()?.to_str()?))
                        } else {
                            Some(dir.join(p.file_name()?))
                        }
                    })
                    .collect();
                if let Some(moved) = moved {
                    crate::copy_clip(olo_kit_base::clipboard::files(&moved, false));
                }
            }
            let kind = if cut { JobKind::Move } else { JobKind::Copy };
            ask(FolderAsk::Job { kind, sources: paths, dest: Some(dir.to_owned()), origin: Some(win) });
            return Ok(());
        }
        if fs::is_remote(dir) {
            if let Some(save) = crate::prepare_remote_paste(mime, data) {
                ask(FolderAsk::RemoteSave { dir: dir.to_owned(), save, origin: Some(win) });
            }
            return Ok(());
        }
        let saved = if let Some(kind) = mime.strip_prefix("image/") {
            fs::pasted_picture_recorded(dir, kind, &data)
        } else if mime.starts_with("text/") || mime == "UTF8_STRING" {
            let text = String::from_utf8_lossy(&data);
            if text.trim().is_empty() {
                return Ok(());
            }
            fs::clipping_recorded(dir, &text)
        } else {
            return Ok(());
        };
        let item = saved.map_err(|e| olo_kit::tr!("Couldn’t paste: {}", e))?;
        ask(FolderAsk::Made("Paste".into(), vec![item]));
        ask(FolderAsk::ReloadAll);
        Ok(())
    }

    fn state_for_restore(&self) -> SavedFolder {
        // A second upgrade can arrive before the first listing. Keep any
        // pending selection for this folder, without ancestor column markers.
        let mut selected = self.selected_paths();
        if selected.is_empty() {
            let dir = self.current_dir();
            if let Some((_, PendingSelection::Items(paths))) = self.pending_select.iter().rev().find(|(d, _)| *d == dir) {
                selected.clone_from(paths);
            }
        }
        self.saved_folder(selected)
    }

    /// Snapshot of this window's saved upgrade state, carrying the deepest open
    /// Column View directory independently of the current selection.
    fn saved_folder(&self, selected: Vec<PathBuf>) -> SavedFolder {
        let (path, path_bytes) = encode_saved_path(&self.path);
        let loc = (self.view == ViewMode::Columns && !self.panes.is_empty()).then(|| self.location());
        let (location, location_bytes) = match loc {
            Some(p) if p.to_str().is_some() => (Some(p), None),
            #[cfg(unix)]
            Some(p) => {
                use std::os::unix::ffi::OsStrExt;
                (None, Some(p.as_os_str().as_bytes().to_vec()))
            }
            #[cfg(not(unix))]
            Some(p) => (Some(p), None),
            None => (None, None),
        };
        let mut utf8_sel = Vec::new();
        let mut selected_bytes = Vec::new();
        for p in selected {
            if p.to_str().is_some() {
                utf8_sel.push(p);
            } else {
                #[cfg(unix)]
                {
                    use std::os::unix::ffi::OsStrExt;
                    selected_bytes.push(p.as_os_str().as_bytes().to_vec());
                }
                #[cfg(not(unix))]
                utf8_sel.push(p);
            }
        }
        SavedFolder {
            path,
            path_bytes,
            location,
            location_bytes,
            size: self.size,
            view: self.view,
            sort: self.sort.unwrap_or((SortKey::Name, true)),
            own_sort: self.sort.is_some(),
            selected: utf8_sel,
            selected_bytes,
        }
    }

    /// What the app knows of this window, told when it changes: its
    /// folders (to watch), its one selected item (Quick Look follows
    /// it), what an upgrade keeps of it.
    fn tell_app(&mut self) {
        let info = WinInfo {
            path: self.path.clone(),
            surface: self.surface,
            watched: self.watched().map(Path::to_owned).collect(),
            selected: {
                let mut sel = self.selected_entries().into_iter();
                sel.next().filter(|_| sel.next().is_none())
            },
            folder: Some(self.saved_folder(self.selected_paths())),
            find: false,
        };
        match &self.told {
            Some(told) if told.same(&info) => {}
            // (Its size alone: kept for the app to find, not said.)
            Some(told) if told.same_but_for_size(&info) => {
                crate::keep(self.id, info.clone());
                self.told = Some(info);
            }
            _ => {
                crate::publish(self.id, info.clone());
                self.told = Some(info);
            }
        }
    }
}

/// A list cell with a 16-point icon before the name (`text`: and the
/// name, unless it's being edited).
pub fn name_cell(cell: &mut Cell, g: &mut Painter, e: &Entry, text: bool) {
    let b = cell.bounds;
    let icon = Bounds { origin: point(b.left() + px(m::CELL_INSET), b.center().y - px(items::MINI / 2.0)), size: size(px(items::MINI), px(items::MINI)) };
    let name = items::icon_of(e);
    olo_kit::dnd::prepare_picture(name, items::MINI, g.scale_factor());
    if e.faded() {
        olo_kit::icons::paint_faded(g, icon, name, 0.5);
        items::paint_broken(g, icon);
    } else {
        olo_kit::icons::paint(g, icon, name);
    }
    if crate::backups::backed_up(&e.path) {
        items::paint_mark(g, icon, &e.shown().name, &theme::palette());
    }
    let rest = Bounds::from_corners(point(icon.right() + px(m::MARK_GAP - m::CELL_INSET), b.top()), b.bottom_right());
    let saved = cell.bounds;
    cell.bounds = rest;
    if text {
        let color = cell.text_color;
        cell.name_with(g, e.shown().name.clone(), items::name_font(e.is_link), color);
    } else {
        cell.say(e.shown().name.clone());
    }
    cell.bounds = saved;
}

/// What a row of a list of entries shows of `e`, as a number that changes
/// when it does (`ColumnListView::row_key`): its name, icon, mark and
/// columns.
pub fn row_key(e: &Entry) -> u64 {
    style::key((e.look(), items::icon_of(e), crate::backups::backed_up(&e.path)))
}

/// For rows and previews with a Modified field.
pub fn dated_row_key(e: &Entry) -> u64 {
    style::key((row_key(e), olo_kit_base::files::time_format()))
}

// The Find window and the current folder use the same file shortcuts
// even when a different native view supplies the host's default keys.
pub(crate) fn folder_shortcut(command: &str) -> Option<olo_kit_base::keys::Shortcut> {
    let owner = crate::holder().hosted().then_some("olo.tracker");
    olo_kit_base::keys::known_for(owner, command, false)?.keys?.0
}

/// Delete and F2 trash and rename in a view as well as the menus' keys,
/// unless they are the menus' keys for it already (Windows'), which would
/// do it twice.
pub fn plain_extra(command: &str, key: &str) -> bool {
    folder_shortcut(command).is_none_or(|s| !(s.key == olo_kit::keys::evdev(key) && !s.command && !s.alt && !s.shift))
}

impl View for FolderWin {
    type Message = FolderMsg;

    fn message(&mut self, message: FolderMsg, cx: &mut Cx<Self>) {
        match message {
            FolderMsg::Listed { path, generation, result, free_bytes, host_state, resolved } => {
                self.listed(&path, generation, result, free_bytes, host_state, resolved);
                if fs::RexPath::is_rex(&path)
                    && let Some((attempt, old, typed)) = self.pending_select.iter().find_map(|(_, pending)| match pending {
                        PendingSelection::Rename { attempt, old, typed, rex: Some(source), new: None, .. } if source.checking && source.generation == generation => {
                            Some((*attempt, old.clone(), typed.clone()))
                        }
                        _ => None,
                    })
                    && self.rename_reply(attempt, &old, None, None, None)
                {
                    self.retry_name(&old, typed, cx);
                }
            }
            FolderMsg::FreeSpace { path, generation, seq, free_bytes } => {
                if let Some(s) = seq {
                    if s == self.free_refresh_seq {
                        self.free_refresh_in_flight = false;
                        if self.free_refresh_queued {
                            self.free_refresh_queued = false;
                            self.refresh_free_space_async(cx);
                        }
                    } else {
                        return;
                    }
                }
                if path == self.path && generation.is_none_or(|g| g == self.root_generation) {
                    self.free_bytes = free_bytes;
                } else if let Some(p) = self.panes.iter_mut().find(|p| p.path == path && generation.is_none_or(|g| g == p.generation)) {
                    p.free_bytes = free_bytes;
                } else {
                    return;
                }
            }
            FolderMsg::Created { dir, result } => match result {
                Ok((p, entry)) => {
                    // (In a pane, a step its app's Undo takes back.)
                    if self.pane.is_some() {
                        ask(FolderAsk::Made(olo_kit::words::tr("New Folder").into(), vec![(p.clone(), None)]));
                    }
                    if self.current_dir() == dir {
                        if let Some(e) = entry {
                            self.insert_entry(e);
                        }
                        self.edit_name(&p, cx);
                    }
                    ask(FolderAsk::ReloadAll);
                }
                Err(e) => self.error(olo_kit::tr!("Couldn’t create a folder: {}", e), cx),
            },
            FolderMsg::AddressResolved { edit_gen, hidden, outcome } => {
                if edit_gen != self.path_edit_gen || self.path_edit.is_none() {
                    return;
                }
                if hidden != self.hidden {
                    self.commit_path_edit(cx);
                    return;
                }
                match outcome {
                    AddressOutcome::Ready(listing) => {
                        self.apply_verified_listing(listing, cx);
                        return;
                    }
                    AddressOutcome::SelectInCurrent { parent, item } => {
                        if parent != self.location() || self.error.is_some() || !self.has_entry_in(&parent, &item) {
                            self.submit_path_edit(false, cx);
                            return;
                        }
                        self.end_path_edit(cx);
                        self.select_paths(std::slice::from_ref(&item));
                    }
                    AddressOutcome::HiddenFile(name) => {
                        self.set_path_edit_error(olo_kit::tr!("“{}” is hidden. Turn on View ▸ Show Hidden Files.", name), cx);
                    }
                    AddressOutcome::MissingLocal(target) => {
                        self.set_path_edit_error(olo_kit::tr!("There’s nothing at {}.", fs::display_path(&target)), cx);
                    }
                    AddressOutcome::MissingRemote { host, resolved } => {
                        self.set_path_edit_error(olo_kit::tr!("There’s nothing at {} on {}.", resolved, host), cx);
                    }
                    AddressOutcome::Error(why) => {
                        self.set_path_edit_error(why, cx);
                    }
                }
            }
            FolderMsg::Changed(changes) => {
                if let Some(edit) = self.path_edit.as_mut().filter(|edit| edit.pending) {
                    for change in changes.iter() {
                        if let watch::Change::Item { dir, .. } | watch::Change::Rescan(dir) | watch::Change::Watched(dir) = change
                            && !edit.changed.contains(dir)
                        {
                            edit.changed.insert(dir.clone());
                        }
                    }
                }
                let touched = changes.iter().any(|c| match c {
                    watch::Change::Item { dir, .. } | watch::Change::Rescan(dir) | watch::Change::Watched(dir) => self.watched().any(|w| w == dir),
                    watch::Change::Mounts => false,
                });
                if !touched {
                    return;
                }
                self.apply(&changes, cx);
            }
            FolderMsg::Reload(hidden) | FolderMsg::ReloadPutBack { hidden, .. } => {
                let hidden_changed = hidden != self.hidden;
                self.reload(hidden);
                if let FolderMsg::ReloadPutBack { items, .. } = message {
                    self.select_put_back(items);
                }
                if hidden_changed && self.path_edit.as_ref().is_some_and(|pe| pe.pending) {
                    self.commit_path_edit(cx);
                }
            }
            FolderMsg::Select(paths) => self.select_paths(&paths),
            FolderMsg::RenameWarning(opening) => {
                self.rename_warning = opening && self.editing.is_some();
                return;
            }
            FolderMsg::Renamed { attempt, old, new, fuse } => {
                self.rename_reply(attempt, &old, Some(new), None, fuse);
            }
            FolderMsg::RevealFrom { folder, host, files } => {
                if self.path == folder {
                    self.request_from(None, Some((host, files)));
                }
            }
            FolderMsg::RetryRename { attempt, path, ref typed } if !self.rename_reply(attempt, &path, None, Some(typed), None) => return,
            FolderMsg::EditNameAgain(path, _) if !fs::is_remote(&path) || fs::RexPath::is_rex(&path) => return,
            FolderMsg::RetryRename { path, typed, .. } | FolderMsg::EditNameAgain(path, typed) => self.retry_name(&path, typed, cx),
            FolderMsg::Leftovers(left) => crate::say_leftovers(cx, left),
            FolderMsg::CameFrom(from) => self.came_from(from),
            FolderMsg::GoTo(path) => self.go_to(path, None, cx),
            FolderMsg::AskEmptyTrash => crate::confirm_empty_trash(cx, self.id),
            FolderMsg::Refresh => {}
            FolderMsg::Step(d) => {
                if let Some(e) = self.step_selection(d) {
                    let row = self.current().0.iter().position(|x| x.path == e.path);
                    self.show.extend(row.map(|r| (self.active, r)));
                    ask(FolderAsk::Look(self.id, e));
                }
            }
            FolderMsg::FilesPasted { win, from, dest, connection, paths, cut } => {
                if self.takes_file_copies() && !paths.is_empty() {
                    let files = if cut { crate::IncomingFiles::Cut(paths) } else { crate::IncomingFiles::Paths(paths) };
                    ask(FolderAsk::Incoming { win, from, dest, connection, files });
                }
            }
            FolderMsg::Pasted(dir, found) => {
                if let Some((mime, data)) = found {
                    let win = self.id;
                    cx.work(move || Self::pasted(win, &dir, &mime, data), FolderMsg::PasteDone);
                }
            }
            FolderMsg::PasteDone(Err(message)) => self.error(message, cx),
            FolderMsg::PasteDone(Ok(())) => return,
            FolderMsg::DragOver => {
                self.press = None;
                self.cols.end_press();
            }
            FolderMsg::Activate(token) => {
                match token {
                    Some(t) => cx.activate_window_with_token(&t),
                    None => cx.activate_window(),
                }
                return;
            }
            FolderMsg::Close if self.pane.is_some() => ask(FolderAsk::Closed(self.id)),
            FolderMsg::Close => return cx.close_window(),
        }
        cx.invalidate();
    }

    fn command(&mut self, command: &str, cx: &mut Cx<Self>) -> bool {
        if !crate::holder().accepts_file_command(olo_kit::agent::invoking()) {
            return false;
        }
        self.run(command, cx);
        true
    }

    fn window_activated(&mut self, active: bool, cx: &mut Cx<Self>) {
        // Focus can return briefly between two warnings. Each warning
        // can interrupt an edit once, even if it has already closed
        // by the time this window handles its focus events.
        if !active && !std::mem::take(&mut self.rename_warning) && self.editing.is_some() {
            self.leave_rename(cx);
        }
    }

    fn window_closing(&mut self, _: &mut Cx<Self>) {
        self.path_resolver.shutdown();
        if self.hosted.take().is_none() {
            ask(FolderAsk::Closed(self.id));
        }
    }

    fn save_state(&mut self, _: &mut Cx<Self>) -> Option<String> {
        // By what the window is, not by what it last told the app: one
        // brought back and not drawn yet has told nothing, and kept
        // nothing. Told to become its new version and, before its
        // windows had drawn, to start again for an app_server that went
        // (an upgrade does both, a moment apart), Tracker came back
        // without its folder windows one upgrade in three.
        crate::holder().saved(self.state_for_restore())
    }

    fn takes_drops(&self) -> bool {
        self.may_change() || self.takes_file_copies()
    }

    fn drop_over(&mut self, offer: Option<&DropOffer>, at: Point<Pixels>, cx: &mut Cx<Self>) -> Option<DropAccept> {
        if !self.takes_drops() {
            return None;
        }
        let was = self.dropping;
        let accept = match (offer, self.view) {
            (None, _) => {
                self.dropping = None;
                self.rest_on(None, cx);
                None
            }
            (Some(o), ViewMode::Columns) => self.columns_drop_over(o, at, cx),
            (Some(o), ViewMode::List) if self.error.is_none() => self.list_drop_over(o, at, cx),
            (Some(o), _) if self.error.is_none() => self.icon_drop_over(o, at, cx),
            _ => None,
        };
        if self.dropping != was {
            cx.invalidate();
        }
        accept
    }

    fn dropped(&mut self, dropped: Dropped, cx: &mut Cx<Self>) {
        self.take_dropped(dropped, cx);
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        let generation = olo_xdg::experimental::generation();
        if self.launcher_generation != generation {
            self.launcher_generation = generation;
            if self.editing.as_ref().is_some_and(|r| r.target_changed()) {
                self.end_rename(false, cx);
            }
            if fs::refresh_launchers(self.entries.iter_mut().chain(self.panes.iter_mut().flat_map(|pane| &mut pane.entries))) {
                self.resort();
            }
        }
        let language = olo_kit::words::current().code;
        if self.language != language {
            self.language = language;
            // The cached sizes and kinds belong to the previous language.
            for entry in self.entries.iter_mut().chain(self.panes.iter_mut().flat_map(|pane| &mut pane.entries)) {
                entry.shown.clear();
            }
            if matches!(self.sort, Some((SortKey::Kind, _))) {
                self.resort();
            }
        }
        self.surface = cx.surface_id().or(self.surface);
        let vs = cx.viewport_size();
        let size = (f32::from(vs.width).round() as u32, f32::from(vs.height).round() as u32);
        // When a resize or new files move the editor, reveal it once the
        // scrollers know their new limits. Leave manual scrolling alone.
        let previous = self.edit_row;
        self.edit_row = self.editing.as_ref().and_then(|edit| {
            let (entries, list) = self.current();
            list.cursor().filter(|&row| entries.get(row).is_some_and(|entry| entry.path == edit.path))
        });
        if let (Some(edit), Some(row)) = (&self.editing, self.edit_row)
            && (size != self.size || previous.is_some_and(|before| before != row))
        {
            let field = edit.field.downgrade();
            let owner = cx.view_ref();
            cx.after_flush(move |cx| {
                owner.update(cx, move |v, cx| {
                    if v.editing.as_ref().is_some_and(|r| r.field.downgrade() == field) && v.current().1.cursor() == Some(row) {
                        v.reveal_name(row);
                        cx.invalidate();
                    }
                });
            });
        }
        self.size = size;
        let loc = self.location();
        if !self.path_said || self.shown_loc != loc {
            self.path_said = true;
            self.shown_loc = loc.clone();
            // (In a pane the window's title and path are its window's.)
            if self.hosted.is_some() {
                cx.set_window_title(format!("Tracker (otalk): {}", fs::display_name(&loc)));
                cx.emit("navigated".to_owned());
            } else if self.pane.is_none() {
                olo_kit::agent::set_path(cx, Some(loc.clone()));
                cx.set_window_title(fs::display_name(&loc));
            }
        }
        if self.path_edit.is_some() && !self.can_edit_location() {
            self.end_path_edit(cx);
        }
        // The keyboard: an edited name's or address bar's field has it
        // (given as the edit began), else the view.
        if self.editing.is_none() && self.path_edit.is_none() {
            if self.focus_after_edit || self.focused_view != Some(self.view) {
                // (Shown another way, the keyboard goes with it.)
                self.focus_after_edit = false;
                self.focused_view = Some(self.view);
                match self.view {
                    ViewMode::List => self.list_model.focus(cx),
                    _ => self.focus.focus(cx),
                }
            } else if self.view != ViewMode::List {
                self.focus.focus_if_none(cx);
            }
        }
        if self.active_pane().is_some_and(|p| p.free_dirty) {
            self.refresh_free_space_async(cx);
        }
        self.poll_while_loading(cx);
        self.tell_app();
        let bar = (self.pane.is_none() && self.hosted.is_none()).then(|| MenuBar::of(self, cx, |v, cx| v.menus(cx, crate::can_paste(), &crate::places(), &crate::undo_names())));
        let mut nav = if self.navigator_visible() { self.navigator_bar(cx) } else { None };
        let body: Element = match (&self.error, self.view) {
            (Some(err), _) => self.error_view(err, cx),
            (None, ViewMode::List) => self.list_view(cx),
            (None, ViewMode::Columns) => self.columns_view(cx),
            (None, _) => self.icon_view(cx),
        };
        self.name_changed = false;
        use olo_kit::NavigationDirection;
        let mut root = div().size_full().flex().flex_col().track_focus(&self.focus);
        // A scroll bar press would otherwise give the folder the keyboard.
        // Clicking a row or the Navigator moves focus explicitly.
        if self.editing.is_some() {
            root = root.keeps_focus();
        }
        // Make the content focus target a tab stop in Icon / Column views while
        // the inline Navigator address field is open so Tab and Shift+Tab leave
        // it cleanly (List View's ListView is already a tab stop).
        if self.view != ViewMode::List && self.path_edit.is_some() {
            root = root.tab_stop();
        }
        root = root
            .on_key_down(cx.listener(|f: &mut FolderWin, e: &KeyDownEvent, cx| f.key_down(e, cx)))
            // The mouse's back and forward buttons.
            .on_mouse_down(MouseButton::Navigate(NavigationDirection::Back), cx.listener(|f: &mut FolderWin, _: &MouseDownEvent, cx| f.go(-1, cx)))
            .on_mouse_down(MouseButton::Navigate(NavigationDirection::Forward), cx.listener(|f: &mut FolderWin, _: &MouseDownEvent, cx| f.go(1, cx)))
            .children(bar);
        let mut items =
            Some(div().flex_1().min_h_0().relative().flex().flex_col().on_mouse_down(MouseButton::Left, cx.listener(|f: &mut FolderWin, _: &MouseDownEvent, cx| f.end_path_edit(cx))).child(body));
        let mut has_status = false;
        for part in &self.folder_layout().children {
            match part.kind.as_str() {
                "FolderNavigator" => root = root.children(nav.take()),
                "FolderItems" => root = root.children(items.take()),
                "FolderStatus" if !has_status && !part.children.is_empty() => {
                    has_status = true;
                    root = root.child(self.count_bar(cx));
                }
                _ => {}
            }
        }
        // An incomplete layout cannot hide a path error or a pending lookup.
        if !has_status && self.path_edit.as_ref().is_some_and(|edit| edit.error.is_some() || edit.pending_shown) {
            root = root.child(self.count_bar(cx));
        }
        root.into_any_element()
    }
}

const HOST_DOT_D: f32 = 6.0;
const HOST_PAD_L: f32 = 6.0;
const HOST_DOT_GAP: f32 = 4.0;
const HOST_PAD_R: f32 = 6.0;
const HOST_MAX_W: f32 = 120.0;
const NAV_TEXT_PAD_L: f32 = 6.0;

/// Paint the quiet `[● host]` prefix inside the left end of the Navigator path
/// well on the well's own `document_background` (identical in both display and
/// inline-editing states so clicking causes zero layout shift).
#[allow(clippy::too_many_arguments)]
fn paint_remote_host_chip(g: &mut Painter, badge_rect: Bounds<Pixels>, div_x: Pixels, baseline: Pixels, host_fit: &SharedString, is_connecting: bool, is_disconnected: bool, p: &olo_theme::Palette) {
    let regular = style::ui_font(FontWeight::NORMAL);
    let div_color = style::c(mix(p.document_text, p.document_background, 0.78));
    let div_top = style::snap_coord(g, badge_rect.top() + px(3.0));
    let div_bottom = style::snap_coord(g, badge_rect.bottom() - px(3.0));
    if div_bottom > div_top {
        style::vline(g, div_x, div_top, div_bottom, div_color);
    }

    let cy = badge_rect.center().y;
    let dot_center = style::snap_centred(g, point(badge_rect.left() + px(HOST_PAD_L + HOST_DOT_D / 2.0), cy), HOST_DOT_D, HOST_DOT_D).center();
    let r_out = HOST_DOT_D / 2.0;
    if is_connecting {
        g.paint_sector(dot_center, px(0.0), px(r_out), 0.0, std::f32::consts::TAU, style::c(p.warning));
    } else if is_disconnected {
        // Hollow ring (not colour alone) so disconnected reads clearly even
        // without colour vision; stroke snaps to >= 1px at 1× with open centre.
        let stroke_pt = (1.4 * g.scale_factor()).round().max(1.0) / g.scale_factor();
        g.paint_sector(dot_center, px((r_out - stroke_pt).max(0.5)), px(r_out), 0.0, std::f32::consts::TAU, style::c(p.failure));
    } else {
        g.paint_sector(dot_center, px(0.0), px(r_out), 0.0, std::f32::consts::TAU, style::c(p.success));
    }
    let host_ink = style::c(olo_theme::readable(mix(p.document_text, p.document_background, 0.38), p.document_background, 4.8));
    let host_x = badge_rect.left() + px(HOST_PAD_L + HOST_DOT_D + HOST_DOT_GAP);
    style::label_on_baseline(g, host_x, baseline, Align::Left, host_fit.clone(), style::SMALL_SIZE, regular, host_ink);
}

fn retain_pending_after_pop<T>(pending_select: &mut Vec<(PathBuf, T)>, kept: &[PathBuf], popped_parent: &Path) {
    pending_select.retain(|(d, _)| d != popped_parent && kept.iter().any(|k| k == d));
}

fn resolve_local_path(target: &Path) -> Result<LocalResolution, String> {
    match std::fs::metadata(target) {
        Ok(md) if md.is_dir() => Ok(LocalResolution::Dir(target.canonicalize().unwrap_or_else(|_| target.to_owned()))),
        Ok(_) => local_file_resolution(target),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => match std::fs::symlink_metadata(target) {
            Ok(_) => local_file_resolution(target),
            Err(se) if se.kind() == std::io::ErrorKind::NotFound => Ok(LocalResolution::Missing),
            Err(se) => Err(local_path_error(target, &se)),
        },
        Err(e) => Err(local_path_error(target, &e)),
    }
}

fn local_file_resolution(target: &Path) -> Result<LocalResolution, String> {
    let Some(parent) = target.parent() else {
        return Ok(LocalResolution::Dir(target.to_owned()));
    };
    let canon_parent = parent.canonicalize().unwrap_or_else(|_| parent.to_owned());
    let name = target.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let hidden = name.starts_with('.');
    let item = target.file_name().map(|n| canon_parent.join(n)).unwrap_or_else(|| target.to_owned());
    Ok(LocalResolution::File { parent: canon_parent, item, hidden })
}

fn local_path_error(target: &Path, err: &std::io::Error) -> String {
    match err.kind() {
        std::io::ErrorKind::PermissionDenied => olo_kit::tr!("You don’t have permission to open {}.", fs::display_path(target)),
        _ => olo_kit::tr!("Couldn’t open {}: {}", fs::display_path(target), err),
    }
}

fn local_list_error(err: &std::io::Error) -> String {
    match err.kind() {
        std::io::ErrorKind::NotFound => olo_kit::words::tr("This folder was moved or deleted.").to_owned(),
        std::io::ErrorKind::PermissionDenied => olo_kit::words::tr("You don’t have permission to see inside this folder.").to_owned(),
        _ => err.to_string(),
    }
}

/// Resolve an inline address-bar target and verify its destination listing on
/// the resolver worker before returning so unreadable targets never replace the
/// current folder and successful navigations reuse the listing without fetching
/// it twice. Returns the outcome alongside the file kinds to warm after the UI
/// message has been delivered.
fn resolve_and_verify(job: &PathResolveJob, cancel: &AtomicBool, wake: &CancelWake) -> (AddressOutcome, std::collections::BTreeSet<String>) {
    let empty = std::collections::BTreeSet::new;
    if cancel.load(Ordering::Acquire) {
        return (AddressOutcome::Error("cancelled".into()), empty());
    }
    if let Some(rp) = fs::rex_path(&job.target) {
        if let Some(local) = rp.local_path() {
            return resolve_and_verify_local(&local, job, cancel);
        }
        let st = match crate::remote::stat_cancellable(&rp, cancel, Some(wake)) {
            Ok(st) => st,
            Err(why) => return (AddressOutcome::Error(why), empty()),
        };
        if !st.exists {
            return (AddressOutcome::MissingRemote { host: st.host, resolved: st.resolved }, empty());
        }
        let canon = fs::RexPath::new(&st.host, &st.resolved).with_scheme(rp.scheme);
        let is_dir = st.entry.as_ref().is_some_and(|e| e.is_dir);
        let (dir_rex, select) = if is_dir {
            (canon, None)
        } else if !job.hidden && canon.file_name().starts_with('.') {
            return (AddressOutcome::HiddenFile(canon.file_name().to_owned()), empty());
        } else if let Some(parent) = canon.parent() {
            let parent_pb = parent.to_path_buf();
            let item_pb = canon.to_path_buf();
            if parent_pb == job.current_loc && job.current_healthy {
                return (AddressOutcome::SelectInCurrent { parent: parent_pb, item: item_pb }, empty());
            }
            (parent, Some(item_pb))
        } else {
            (canon, None)
        };
        let mut listed = match crate::remote::list_cancellable(&dir_rex, job.hidden, cancel, Some(wake)) {
            Ok(res) => res,
            Err(why) => return (AddressOutcome::Error(why), empty()),
        };
        if let Some(ref item) = select
            && !listed.entries.iter().any(|e| e.path == *item)
        {
            return (AddressOutcome::MissingRemote { host: st.host, resolved: st.resolved }, empty());
        }
        let kinds: std::collections::BTreeSet<String> = listed.entries.iter().map(|e| olo_xdg::open::kind_of(&e.name, e.is_dir)).collect();
        let dir = fs::RexPath::new(&listed.host, &listed.resolved).with_scheme(rp.scheme).to_path_buf();
        let sorted_order = crate::sorts::of(&dir);
        crate::model::sort_entries(&mut listed.entries, sorted_order);
        return (
            AddressOutcome::Ready(VerifiedListing {
                dir,
                entries: listed.entries,
                sorted_order,
                free_bytes: listed.free_bytes,
                omitted_names: listed.omitted_names,
                host_state: Some(crate::remote::HostState::Connected),
                select,
            }),
            kinds,
        );
    }
    resolve_and_verify_local(&job.target, job, cancel)
}

fn resolve_and_verify_local(target: &Path, job: &PathResolveJob, cancel: &AtomicBool) -> (AddressOutcome, std::collections::BTreeSet<String>) {
    let empty = std::collections::BTreeSet::new;
    let (dir, select) = match resolve_local_path(target) {
        Ok(LocalResolution::Dir(canon)) => (canon, None),
        Ok(LocalResolution::File { parent, item, hidden }) => {
            if hidden && !job.hidden {
                return (AddressOutcome::HiddenFile(fs::leaf_name(&item).to_owned()), empty());
            }
            if job.allow_same_dir_shortcut && parent == job.current_loc && job.current_healthy {
                return (AddressOutcome::SelectInCurrent { parent, item }, empty());
            }
            (parent, Some(item))
        }
        Ok(LocalResolution::Missing) => return (AddressOutcome::MissingLocal(target.to_owned()), empty()),
        Err(why) => return (AddressOutcome::Error(why), empty()),
    };
    let counter = AtomicU64::new(0);
    let mut entries = match fs::list_local_cancellable(&dir, job.hidden, &counter, cancel) {
        Ok(entries) => entries,
        Err(e) => return (AddressOutcome::Error(local_list_error(&e)), empty()),
    };
    if let Some(ref item) = select
        && !entries.iter().any(|e| e.path == *item)
    {
        return (AddressOutcome::MissingLocal(item.clone()), empty());
    }
    if cancel.load(Ordering::Acquire) {
        return (AddressOutcome::Error("cancelled".into()), empty());
    }
    // Deliver verified entries without blocking the single resolver thread on
    // `statvfs`; `apply_verified_listing` requests local free space separately.
    let kinds: std::collections::BTreeSet<String> = entries.iter().map(|e| olo_xdg::open::kind_of(&e.name, e.is_dir)).collect();
    let sorted_order = crate::sorts::of(&dir);
    crate::model::sort_entries(&mut entries, sorted_order);
    (AddressOutcome::Ready(VerifiedListing { dir, entries, sorted_order, free_bytes: None, omitted_names: 0, host_state: None, select }), kinds)
}

fn encode_saved_path(p: &Path) -> (PathBuf, Option<Vec<u8>>) {
    if p.to_str().is_some() {
        return (p.to_path_buf(), None);
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        (PathBuf::new(), Some(p.as_os_str().as_bytes().to_vec()))
    }
    #[cfg(not(unix))]
    (p.to_path_buf(), None)
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ParentAction {
    /// Column view with open child pane(s): pop the deepest pane and clear the
    /// selection in its parent column so `follow()` won't re-open it.
    PopPane,
    /// Navigate to `dir`, optionally selecting `select` once listed (always
    /// `None` in Column View so `follow()` never re-opens the child column).
    GoTo { dir: PathBuf, select: Option<PathBuf> },
    /// Already at `/` or `rex://HOST/`.
    AtRoot,
}

fn read_paste(files_only: bool, then: impl FnOnce(Option<(String, olo_kit::clipboard::Transfer)>) + Send + 'static) {
    use olo_kit::clipboard;
    clipboard::paste_bounded_first(
        move |offered| {
            let wanted = if files_only { &olo_kit_base::clipboard::FILES[..] } else { crate::PASTEABLE };
            let choice = wanted.iter().find_map(|w| offered.iter().find(|s| if w.ends_with('/') { s.starts_with(*w) } else { *s == w }));
            let Some(mime) = choice else { return Vec::new() };
            let limit = if mime.starts_with("image/") { clipboard::OFFERED_MOST } else { 8 << 20 };
            vec![(mime.clone(), limit)]
        },
        |mime, data| Some((mime, data)),
        then,
    );
}

/// Where Paste in the items' menu puts what's pasted, and whether that is
/// the one folder chosen ("Paste into Folder") rather than the folder
/// showing ("Paste", as that folder's own menu has it). (Ben, 2026-12-01:
/// files copied on a host, then a folder right-clicked to take them: "no
/// paste in the context menu for a folder". The items' menu had Cut and
/// Copy alone.)
fn paste_place(selected: &[Entry], showing: &Path) -> (PathBuf, bool) {
    match selected {
        [one] if one.is_dir && !one.broken => (one.path.clone(), true),
        _ => (showing.to_path_buf(), false),
    }
}

// Tracker has already translated the labels and may have added file names.
fn folder_history(undo: &[(String, bool); 2]) -> Menu {
    Menu::new("Edit").item(undo[0].0.clone(), "undo").english("Undo").key("z").enabled(undo[0].1).item(undo[1].0.clone(), "redo").english("Redo").shift_key("z").enabled(undo[1].1)
}

/// The items' menu's Cut, Copy and Paste, after `menu`: Paste dimmed with
/// nothing to paste, or where nothing can be put (`can_paste`).
fn clipboard_items(menu: Menu, selected: &[Entry], showing: &Path, can_paste: bool) -> Menu {
    let menu = menu.item("Cut", "cut").key("x").item("Copy", "copy").key("c");
    let menu = if paste_place(selected, showing).1 { menu.item("Paste into Folder", "paste-into") } else { menu.item("Paste", "paste").key("v") };
    menu.enabled(can_paste)
}

fn plan_parent(view: ViewMode, root: &Path, deepest_pane: Option<&Path>) -> ParentAction {
    if view == ViewMode::Columns {
        if deepest_pane.is_some() {
            return ParentAction::PopPane;
        }
        return match fs::parent_of(root) {
            Some(dir) => ParentAction::GoTo { dir, select: None },
            None => ParentAction::AtRoot,
        };
    }
    match fs::parent_of(root) {
        Some(dir) => ParentAction::GoTo { dir, select: Some(root.to_owned()) },
        None => ParentAction::AtRoot,
    }
}

/// The column the list's header marks, and which way: the column the
/// rows are in order by, and only that. Olo's own order (folders by name,
/// then files newest first) is no one column's, so it marks none (it had
/// shown Modified ▼ over folders in order by name, Opus's look of
/// 2026-11-28). A column clicked orders every row by it, folders first.
fn header_sort(order: Order) -> Option<(usize, bool)> {
    order.map(|(k, asc)| {
        let col = match k {
            SortKey::Name => 0,
            SortKey::Size => 1,
            SortKey::Modified => 2,
            SortKey::Kind => 3,
        };
        (col, asc)
    })
}

/// Parse text typed into the inline Navigator address bar relative to `current`:
/// - Explicit `rex://HOST/PATH` URIs navigate anywhere (switching hosts, or
///   unwrapping `rex://local/…` to a local path; malformed bare `rex://` cancels).
/// - Explicit `file://…` URIs navigate locally.
/// - While browsing a remote `rex://` folder, `/…`, `~`, `~/…`, and relative
///   paths stay on that same Rex host.
/// - While browsing locally, delegates to `goto::parse`.
pub(crate) fn resolve_address_input(raw: &str, current: &Path) -> Option<PathBuf> {
    let t = raw.trim();
    if t.is_empty() || t.contains('\n') {
        return None;
    }
    let quoted = ['"', '\''].iter().find_map(|q| t.strip_prefix(*q).and_then(|s| s.strip_suffix(*q)));
    let inner = quoted.unwrap_or(t);
    if inner.is_empty() || (quoted.is_none() && inner.trim().is_empty()) {
        return None;
    }
    if inner.starts_with(fs::REX_SCHEME) || inner.starts_with(fs::ARMADA_SCHEME) {
        let rex = fs::RexPath::parse_remote(inner)?;
        return Some(rex.local_path().unwrap_or_else(|| rex.to_path_buf()));
    }
    if inner.starts_with("file://") {
        return olo_kit_base::files::written_path(inner).map(|(_, p)| p);
    }
    if let Some(rex) = fs::rex_path(current) {
        if inner == "~" || inner.starts_with("~/") || inner.starts_with('/') {
            return Some(fs::RexPath::new(&rex.host, inner).with_scheme(rex.scheme).to_path_buf());
        }
        return Some(rex.join(inner).to_path_buf());
    }
    // Preserve meaningful trailing spaces inside explicit quotes on local paths.
    if quoted.is_some() {
        return Some(if inner == "~" {
            fs::home()
        } else if let Some(rest) = inner.strip_prefix("~/") {
            fs::home().join(rest)
        } else if inner.starts_with('/') {
            PathBuf::from(inner)
        } else {
            current.join(inner)
        });
    }
    crate::goto::parse(inner, current)
}

/// Paint a filesystem path on `baseline` within `max_width`, truncating from the
/// start (`…/src/jato`) so the current folder name at the end stays visible.
#[allow(clippy::too_many_arguments)]
fn paint_path_tail(g: &mut Painter, x: Pixels, baseline: Pixels, path: &str, font_size: f32, font: olo_kit::Font, color: Hsla, max_width: Pixels) {
    let fits = |s: &str| style::text_width(s.to_owned(), font_size, font.clone()) <= max_width;
    if fits(path) {
        style::label_on_baseline(g, x, baseline, Align::Left, path.to_owned(), font_size, font, color);
        return;
    }
    let parts: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    let mut chosen: Option<String> = None;
    for skip in 1..parts.len() {
        let candidate = format!("…/{}", parts[skip..].join("/"));
        if fits(&candidate) {
            chosen = Some(candidate);
            break;
        }
    }
    let shown = chosen.unwrap_or_else(|| {
        // Even the leaf component alone overflows: trim leading chars with `…`.
        let leaf = parts.last().copied().unwrap_or(path);
        let mut chars: Vec<char> = leaf.chars().collect();
        while !chars.is_empty() {
            let cand = format!("…{}", chars.iter().collect::<String>());
            if fits(&cand) {
                return cand;
            }
            chars.remove(0);
        }
        "…".to_owned()
    });
    let at = style::label_on_baseline(g, x, baseline, Align::Left, shown, font_size, font, color);
    g.note_cut(SharedString::from(path.to_owned()), at);
}

/// Play On ▸ for a film (one, not a folder): the AirPlay receivers
/// paired with and the Chromecasts added, each fetching and playing the
/// file itself (`olo-airplay play`).
pub fn play_on_menu(entries: &[Entry]) -> Option<Menu> {
    let [e] = entries else { return None };
    (!e.is_dir && olo_xdg::open::kind_of(&e.name, false).starts_with("video/")).then(|| Menu::airplay("Play On", &olo_kit::airplay::paired(), ""))
}

/// Play On ▸'s command, for the film chosen; false if it isn't one.
pub fn play_on(cmd: &str, entries: &[Entry]) -> bool {
    match entries {
        [e] if olo_protocol::airplay::menu_command(cmd).is_some() => olo_kit::airplay::play_from_menu(cmd, &e.path.to_string_lossy()),
        _ => false,
    }
}

/// Open With ▸ for `entries` of one kind (`olo_kit::open_with`: the
/// apps worked out as the folder was listed; none yet, no submenu).
pub fn open_with_menu(entries: &[Entry]) -> Option<Menu> {
    olo_kit::open_with::menu(&open_with_kind(entries)?)
}

/// The kind `entries` all are, for Open With (None: none, or mixed).
pub fn open_with_kind(entries: &[Entry]) -> Option<String> {
    // Rex can copy a file for another app. A remote folder opens in
    // Tracker and has no local directory to hand to an app.
    if entries.iter().any(|e| e.is_dir && fs::is_remote(&e.path)) {
        return None;
    }
    olo_kit::open_with::kind_of(entries.iter().map(|e| (e.name.as_str(), e.is_dir)))
}

/// A new 560 pt folder window has 538 pt for its columns after
/// the frame, scroll bar and a little slack. Name gives Size and
/// Modified room for the current language. Kind needs its full
/// width for “OpenDocument Text”, “Olo Settings Backup” and
/// “Downloading, 99%”.
pub fn list_columns() -> [Column; 4] {
    let modified = olo_kit::file_panel::modified_width();
    let size = olo_kit::file_panel::size_width().max(74.0);
    // A narrow list shortens the date inside its cell. Keep each
    // heading and its sort arrow whole before scrolling sideways.
    let column = |title: &'static str, width: f32| {
        let mut column = Column::new(title, 0.0).fits_title();
        column.min_width = column.width;
        column.width = width.max(column.min_width);
        column
    };
    // A translated heading can be wider than the values in its column.
    // Reserve that space before giving the rest to Name.
    let size = column("Size", size).right();
    let modified = column("Modified", modified);
    let kind = column("Kind", 126.0);
    [column("Name", 538.0 - size.width - modified.width - kind.width), size, modified, kind]
}

#[cfg(test)]
mod tests {
    use olo_kit::{FontWeight, metrics as m, style, widgets::scroll::SCROLL_BAR};

    use super::list_columns;

    type Pause = std::sync::OnceLock<std::sync::mpsc::Sender<std::sync::mpsc::Sender<()>>>;
    pub(super) static LOOKING_UP_APPS: Pause = Pause::new();
    pub(super) static REORDERING: Pause = Pause::new();

    pub(super) fn pause(at: &Pause) {
        if let Some(entered) = at.get() {
            let (release, wait) = std::sync::mpsc::channel();
            if entered.send(release).is_ok() {
                let _ = wait.recv_timeout(std::time::Duration::from_secs(10));
            }
        }
    }

    #[test]
    fn the_next_location_opens_while_open_with_checks_the_previous_folder() {
        change_location(false);
    }

    #[test]
    fn changing_the_sort_in_another_window_cannot_hold_the_location_field() {
        change_location(true);
    }

    #[test]
    fn opening_an_already_watched_folder_keeps_changes_after_the_address_listing() {
        use super::{FolderMsg, FolderWin, PathResolver, ViewMode, resolve_and_verify, watch};
        use olo_kit::{View as _, lint};
        use std::sync::mpsc;

        let mut scratch = None;
        if lint::own_program_with(std::thread::current().name().unwrap(), |child| {
            let home = scratch.insert(crate::test_dir::new("tracker-watched-")).path();
            child.env_clear().env("HOME", home).env("XDG_RUNTIME_DIR", home).current_dir(home);
        })
        .is_some()
        {
            return;
        }
        let _lint = lint::Lint::new();
        let root = std::env::current_dir().unwrap();
        let dir = root.join("Reports");
        let item = dir.join("Friday.txt");
        std::fs::create_dir(&dir).unwrap();
        // A second window has already opened Reports. The shared watcher
        // will send no new registration when this window gets there.
        let (send, events) = mpsc::channel();
        let mut watcher = watch::Watcher::new(move |batch| drop(send.send(batch))).unwrap();
        watcher.set([dir.clone()].into());
        let first = events.recv_timeout(lint::DRAWN_GUARD).unwrap();
        assert!(first.iter().any(|c| matches!(c, watch::Change::Watched(p) if p == &dir)));
        let window = olo_kit::open_window(olo_kit::WindowOptions::new("Files", 640., 420.), move |cx| FolderWin::new(1, root, ViewMode::List, false, cx));
        lint::until_drawn(&window, "the original folder", |v, _| !v.loading);
        let (to, listed) = mpsc::channel();
        window.update(move |v, cx| {
            v.path_resolver = PathResolver::with_runner(move |job, cancel, wake| {
                let (outcome, _) = resolve_and_verify(&job, &cancel, &wake);
                let to = to.clone();
                Some(Box::new(move |_| drop(to.send(FolderMsg::AddressResolved { edit_gen: job.edit_gen, hidden: job.hidden, outcome }))))
            });
            v.begin_path_edit(cx);
            v.path_edit.as_ref().unwrap().field.update(cx, |f, cx| f.set_text("Reports".to_owned(), cx));
            v.commit_path_edit(cx);
        });
        let resolved = listed.recv_timeout(lint::DRAWN_GUARD).unwrap();
        std::fs::write(&item, "Friday").unwrap();
        let changes = events.recv_timeout(lint::DRAWN_GUARD).unwrap();
        assert!(changes.iter().any(|c| matches!(c, watch::Change::Item { path, .. } if path == &item)));
        window.update(move |v, cx| {
            v.message(FolderMsg::Changed(changes.into()), cx);
            v.message(resolved, cx);
        });
        lint::until_drawn(&window, "Reports", move |v, _| v.path == dir && !v.loading);
        let files = lint::drawn(&window, |cx| cx.update_main_view(|v: &mut FolderWin, _| v.entries.iter().map(|e| e.path.clone()).collect::<Vec<_>>()).unwrap());
        window.close();
        assert_eq!(files, [item]);
    }

    fn change_location(reordering: bool) {
        use super::{AddressOutcome, FolderMsg, FolderWin, SortKey, VerifiedListing, ViewMode};
        use olo_kit::{View as _, lint};

        let mut scratch = None;
        if lint::own_program_with(std::thread::current().name().unwrap(), |child| {
            let home = scratch.insert(crate::test_dir::new("tracker-address-")).path();
            child.env_clear().env("HOME", home).env("XDG_RUNTIME_DIR", home).current_dir(home);
        })
        .is_some()
        {
            return;
        }
        let (entered, held) = std::sync::mpsc::channel();
        let at = if reordering { &REORDERING } else { &LOOKING_UP_APPS };
        at.set(entered).unwrap();
        let _lint = lint::Lint::new();
        let root = std::env::current_dir().unwrap();
        let first = root.join("Before");
        let next = root.join("After");
        std::fs::create_dir(&first).unwrap();
        std::fs::create_dir(&next).unwrap();
        std::fs::write(first.join("First.txt"), "First").unwrap();
        std::fs::write(first.join("Second.txt"), "Second").unwrap();
        let window = olo_kit::open_window(olo_kit::WindowOptions::new("Files", 640., 420.), move |cx| FolderWin::new(1, root, ViewMode::List, false, cx));
        lint::until_drawn(&window, "the original folder", |v, _| !v.loading);
        let go = |target: std::path::PathBuf| {
            window.update(move |v, cx| {
                v.begin_path_edit(cx);
                v.path_edit.as_ref().unwrap().field.update(cx, |f, cx| f.set_text(target.to_string_lossy().into_owned(), cx));
                v.commit_path_edit(cx);
            });
        };
        if reordering {
            // The other window restored the default order after the
            // listing worker had sorted by name.
            let entries = crate::fs::list(&first, false).unwrap();
            window.update(move |v, cx| {
                v.begin_path_edit(cx);
                let listing = VerifiedListing { dir: first, entries, sorted_order: Some((SortKey::Name, true)), free_bytes: None, omitted_names: 0, host_state: None, select: None };
                v.message(FolderMsg::AddressResolved { edit_gen: v.path_edit_gen, hidden: false, outcome: AddressOutcome::Ready(listing) }, cx);
            });
        } else {
            go(first.clone());
            lint::until_drawn(&window, "the first location", move |v, _| v.path == first);
        }
        let release = held.recv_timeout(lint::DRAWN_GUARD).expect("the first folder's work");
        go(next.clone());
        lint::until_drawn(&window, "the next location", move |v, _| v.path == next && !v.loading);
        release.send(()).expect("navigation had to wait for work on the previous location");
        window.close();
    }

    #[test]
    fn folder_history_review_uses_the_command_name_in_both_languages() {
        use olo_kit::{
            app_menu,
            menu::Menu,
            undo::{History, Purpose},
            words,
        };

        crate::test_language::in_language("de", || {
            let mut errors = Vec::new();
            for language in ["de", "ja"] {
                words::set(language);
                let mut history = History::default();
                for named in [false, true] {
                    if named {
                        history.done("Rename", ());
                        history.record(Purpose::Undo, "Move", ());
                    }
                    let labels = [(history.undo_label(), history.can_undo()), (history.redo_label(), history.can_redo())];
                    assert!(!labels[0].0.starts_with("Undo") && !labels[1].0.starts_with("Redo"));
                    let edit = super::folder_history(&labels);
                    errors.extend(app_menu::review(&[Menu::new("File").app_items(None).close_quit(), edit]));
                }
            }
            assert!(errors.is_empty(), "{errors:?}");
        });
    }

    /// The header marks what orders the rows: nothing in Olo's own order
    /// (folders by name, files newest first: no one column's), else the
    /// column chosen and its way, which orders every row, folders first
    /// (`model`'s tests).
    #[test]
    fn the_header_marks_what_orders_the_rows() {
        use crate::model::SortKey;
        assert_eq!(super::header_sort(None), None);
        assert_eq!(super::header_sort(Some((SortKey::Modified, false))), Some((2, false)));
        assert_eq!(super::header_sort(Some((SortKey::Name, true))), Some((0, true)));
        assert_eq!(super::header_sort(Some((SortKey::Kind, false))), Some((3, false)));
    }

    #[test]
    fn sorting_and_moving_a_column_keep_typing_in_the_name_field() {
        use super::{FolderWin, ViewMode};
        use olo_kit::{MouseButton, lint};

        // Clicking a heading saves the folder's sort order.
        if !lint::own_program_in_own_state(std::thread::current().name().unwrap(), |_| {}) {
            return;
        }
        olo_kit::words::set("en");
        let _lint = lint::Lint::new();
        let dir = crate::test_dir::new("folder-rename-");
        let path = dir.path().to_owned();
        let target = path.join("Zeta.txt");
        std::fs::write(path.join("Alpha.txt"), "A").unwrap();
        std::fs::write(&target, "Z").unwrap();
        let window = olo_kit::open_window(olo_kit::WindowOptions::new("Files", 600., 320.), move |cx| FolderWin::new(1, path, ViewMode::List, false, cx));
        lint::until_drawn(&window, "the two files", |v, _| !v.loading && v.entries.len() == 2);
        window.update(move |v, cx| {
            v.edit_name(&target, cx);
            cx.invalidate();
        });
        let find = |role: &'static str, name: &'static str| {
            lint::drawn(&window, move |cx| cx.agent_nodes().into_iter().find(|n| n.role == role && n.name.as_deref().is_some_and(|s| s.starts_with(name))).unwrap().bounds.center())
        };
        let typed = |key: &'static str| {
            lint::drawn(&window, move |cx| cx.headless_key(key)).recv_timeout(lint::DRAWN_GUARD).unwrap();
            lint::drawn(&window, |cx| cx.agent_nodes().into_iter().find(|n| n.role == "TextInput" && n.focused).and_then(|n| n.value).map(|value| value.to_string()))
        };
        let name = find("ColumnHeader", "Name");
        assert_eq!(typed("p->p").as_deref(), Some("p.txt"));
        lint::drawn(&window, move |cx| cx.headless_click(name)).recv_timeout(lint::DRAWN_GUARD).unwrap();
        lint::settle(&window);
        // If the list gets the keyboard, “a” selects Alpha and saves the partial name.
        assert_eq!(typed("a->a").as_deref(), Some("pa.txt"));

        let across = find("ColumnHeader", "Modified");
        let left = MouseButton::Left;
        lint::drawn(&window, move |cx| cx.headless_button(name, left, true)).recv_timeout(lint::DRAWN_GUARD).unwrap();
        lint::drawn(&window, move |cx| cx.headless_move(across, Some(left), Default::default())).recv_timeout(lint::DRAWN_GUARD).unwrap();
        lint::drawn(&window, move |cx| cx.headless_button(across, left, false)).recv_timeout(lint::DRAWN_GUARD).unwrap();
        assert!(find("ColumnHeader", "Name").x > name.x);
        assert_eq!(typed("d->d").as_deref(), Some("pad.txt"));

        let path = find("Button", "Path: ");
        lint::drawn(&window, move |cx| cx.headless_click(path)).recv_timeout(lint::DRAWN_GUARD).unwrap();
        assert_eq!(typed("z->z").as_deref(), Some("z"));
        window.close();
    }

    #[test]
    fn a_narrow_folder_list_ends_the_date_before_the_scroll_bar() {
        use olo_kit::{lint, px, size};
        crate::test_language::in_language("en", || {
            let _lint = lint::Lint::new();
            let scratch = crate::test_dir::new("modified-date-");
            let dir = scratch.path().to_owned();
            let file = dir.join("Notes.txt");
            // November 28, 2026 at 22:58 UTC.
            let when = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_795_906_680);
            std::fs::File::create(&file).unwrap().set_modified(when).unwrap();
            let date = crate::fs::format_time(Some(when));
            let window = olo_kit::open_window(olo_kit::WindowOptions::new("Files", 560., 320.), move |cx| super::FolderWin::new(1, dir, crate::ViewMode::List, false, cx));
            lint::until_drawn(&window, "the dated file", |v, _| !v.loading && v.entries.len() == 1);
            for width in [420., 560.] {
                lint::drawn(&window, move |cx| cx.resize_window(size(px(width), px(320.))));
                lint::until_drawn(&window, "the resized folder", move |_, cx| !cx.resize_pending() && cx.viewport_size().width == px(width));
                // The recorder omits text cut by the viewport.
                let words = lint::drawn(&window, olo_kit::review::drawn_text).into_iter().map(|text| text.label).collect::<Vec<_>>();
                assert!(words.iter().any(|s| s == &date || (width < 560. && s.starts_with("Nov") && s.ends_with('…'))), "{date} at {width} pt: {words:?}");
            }
            window.close();
        });
    }

    /// A new window's list (560 points wide, less its sunken frame's
    /// two lines each side and its scroll bar) holds the columns without
    /// scrolling sideways, and each column what the formatters give it
    /// whole: every date and size, every kind (Kind with what's left of
    /// the window), and a download's progress as it is put to fit
    /// (`Entry::size_text_within`).
    #[test]
    fn list_columns_fit_a_new_window() {
        use crate::fs::{Entry, Kind, format_size};
        let cols = list_columns();
        let view = 560.0 - 2.0 * 2.0 - SCROLL_BAR;
        let total: f32 = cols.iter().map(|c| c.width).sum();
        assert!(total + 4.0 <= view, "the columns, {total} together, scroll sideways in a new window's list, {view} wide");
        let width = |text: &str| f32::from(style::text_width(text.to_owned(), style::PLAIN_SIZE, style::ui_font(FontWeight::NORMAL)));
        // (Kind, the last, has what the others leave of the list.)
        let room = |col: usize| cols[col].width + if col == 3 { view - total } else { 0.0 } - 2.0 * m::CELL_INSET;
        let fits = |text: &str, col: usize| assert!(width(text) <= room(col), "“{text}” ({:.1} wide) doesn't fit {} ({})", width(text), cols[col].title, cols[col].width);
        fits("Nov 28, 2026, 12:59 PM", 2);
        fits("Sep 30, 2026, 10:59 PM", 2);
        for n in [1, 1023, 1023 * 1024 + 900 * 1024 / 1000, 1023 * 1024 * 1024 + 1000 * 1024, 999 << 40] {
            fits(&format_size(n), 1);
        }
        let kinds = Kind::ALL;
        for kind in kinds.iter().map(|k| k.name()).chain(["Broken Link", "Downloading", "Downloading, 99%"]) {
            fits(kind, 3);
        }
        // A download: "3.1 of 10 MB" where the column holds it; in a new
        // window's, what's done so far, whole.
        let download = |done: u64, total: u64| Entry {
            path: "/f/big.iso.part".into(),
            name: "big.iso.part".into(),
            is_dir: false,
            is_link: false,
            broken: false,
            size: done,
            modified: None,
            mode: 0o644,
            kind: Kind::Archive,
            app_icon: None,
            downloading: Some(Some(total)),
            leads_out: None,
            ident: None,
            launcher: None,
            shown: Default::default(),
        };
        for (done, total) in [(3_250_000, 10_485_760), (1023, 1023), (999 << 20, 1023 << 20), (5 << 30, 9 << 30)] {
            let e = download(done, total);
            let shown = e.size_text_within(room(1));
            assert!(width(&shown) <= room(1), "“{shown}” doesn't fit Size");
            assert_eq!(e.size_text_within(200.0), e.size_text().as_str());
        }
        assert_eq!(download(3_250_000, 10_485_760).size_text_within(room(1)), "3.1 MB");
        assert_eq!(download(3_250_000, 10_485_760).size_text_within(200.0), "3.1 of 10 MB");
    }

    #[test]
    fn the_folder_count_keeps_its_place_when_free_space_no_longer_fits() {
        crate::test_language::in_language("de", || {
            let mut lint = olo_kit::lint::Lint::new();
            let dir = crate::test_dir::new("count-bar-");
            let path = dir.path().join("Brief.txt");
            std::fs::write(&path, "Brief").unwrap();
            for (width, show_free) in [(360.0, true), (150.0, false)] {
                let root = dir.path().to_owned();
                let file = crate::fs::entry(&path).unwrap();
                let tree = lint.tree_after(
                    &olo_kit::WindowOptions::new("Files", width, 320.0),
                    move |cx| super::FolderWin::new(1, root.clone(), crate::ViewMode::List, false, cx),
                    move |view, cx| {
                        view.root_generation += 1;
                        view.loading = false;
                        view.entries = vec![file];
                        view.list.select(0);
                        view.free_bytes = Some(1023u64 << 30);
                        cx.invalidate();
                    },
                );
                let words: Vec<_> = tree.iter().filter_map(|n| n.name.as_deref()).collect();
                assert!(words.contains(&"1 von 1 ausgewählt"), "{width} pt: {words:?}");
                assert_eq!(words.iter().any(|text| text.ends_with(" frei")), show_free, "{width} pt: {words:?}");
            }
        });
    }

    #[test]
    fn a_missing_remote_address_translates_the_notice_and_keeps_the_path_and_host() {
        use super::{AddressOutcome, FolderMsg, FolderWin};
        use olo_kit::View as _;

        crate::test_language::in_language("de", || {
            let mut lint = olo_kit::lint::Lint::new();
            let dir = crate::test_dir::new("missing-address-");
            let root = dir.path().to_owned();
            let tree = lint.tree_after(
                &olo_kit::WindowOptions::new("Files", 620.0, 320.0),
                move |cx| FolderWin::new(1, root.clone(), crate::ViewMode::List, false, cx),
                |view, cx| {
                    view.begin_path_edit(cx);
                    let menus = view.menus(cx, false, &crate::places(), &crate::undo_names());
                    let navigator = menus.iter().find_map(|m| m.find_action("navigator")).unwrap();
                    assert_eq!((navigator.label.as_str(), navigator.checked), ("Navigationsleiste anzeigen", view.navigator_visible()));
                    let outcome = AddressOutcome::MissingRemote { host: "Open".into(), resolved: "/Save".into() };
                    view.message(FolderMsg::AddressResolved { edit_gen: view.path_edit_gen, hidden: view.hidden, outcome }, cx);
                },
            );
            let words: Vec<_> = tree.iter().filter_map(|n| n.name.as_deref()).collect();
            assert!(words.contains(&"Unter /Save auf Open ist nichts."), "{words:?}");
        });
    }

    #[test]
    fn locale_figures_fit_the_size_column() {
        crate::test_language::in_language("en", || {
            for language in &olo_kit::words::LANGUAGES {
                olo_kit::words::set(language.code);
                let cols = list_columns();
                let room = cols[1].width - 2.0 * m::CELL_INSET;
                let total: f32 = cols.iter().map(|c| c.width).sum();
                assert!(total + 4.0 <= 560.0 - 4.0 - SCROLL_BAR, "{}", language.code);
                for n in [1, 999, 1000, 1021, 1022, 1023, 1023 << 20, (1024 << 20) - 1] {
                    let text = crate::fs::format_size(n);
                    let width = f32::from(style::text_width(text.clone(), style::PLAIN_SIZE, style::ui_font(FontWeight::NORMAL)));
                    assert!(width <= room, "{}: {text} needs {width}, had {room}", language.code);
                }
            }
        });
    }

    #[test]
    fn inline_address_bar_stays_on_remote_host_and_handles_uris() {
        use std::path::{Path, PathBuf};

        use super::resolve_address_input;

        let remote = Path::new("rex://dev-box/home/dev/src/project");
        // Absolute, home, and relative edits stay on `dev-box`.
        assert_eq!(resolve_address_input("/home/dev/src/olo", remote), Some(PathBuf::from("rex://dev-box/home/dev/src/olo")));
        assert_eq!(resolve_address_input("/home/dev/src/olo/", remote), Some(PathBuf::from("rex://dev-box/home/dev/src/olo")));
        assert_eq!(resolve_address_input("~", remote), Some(PathBuf::from("rex://dev-box/~")));
        assert_eq!(resolve_address_input("~/docs", remote), Some(PathBuf::from("rex://dev-box/~/docs")));
        assert_eq!(resolve_address_input("~/../shared", remote), Some(PathBuf::from("rex://dev-box/~/../shared")));
        assert_eq!(resolve_address_input("rex://dev-box/~/../../etc", remote), Some(PathBuf::from("rex://dev-box/~/../../etc")));
        // Only the host can follow a link named project before stepping up a folder.
        assert_eq!(resolve_address_input("../jato", remote), Some(PathBuf::from("rex://dev-box/home/dev/src/project/../jato")));
        assert_eq!(resolve_address_input("crates", remote), Some(PathBuf::from("rex://dev-box/home/dev/src/project/crates")));
        assert_eq!(resolve_address_input("  \"/var/log\"  ", remote), Some(PathBuf::from("rex://dev-box/var/log")));

        // Explicit URIs switch hosts or return to the local desktop.
        assert_eq!(resolve_address_input("rex://build-gpu/tmp", remote), Some(PathBuf::from("rex://build-gpu/tmp")));
        assert_eq!(resolve_address_input("rex://local/etc", remote), Some(PathBuf::from("/etc")));
        assert_eq!(resolve_address_input("file:///var/tmp", remote), Some(PathBuf::from("/var/tmp")));

        // Blank, multiline, or malformed schemes cancel/reject cleanly.
        assert_eq!(resolve_address_input("", remote), None);
        assert_eq!(resolve_address_input("   ", remote), None);
        assert_eq!(resolve_address_input("rex://", remote), None);
        assert_eq!(resolve_address_input("file://", remote), None);
        assert_eq!(resolve_address_input("/a\n/b", remote), None);

        // Local paths resolve locally (preserving trailing spaces inside explicit quotes) or jump to a remote host via rex://.
        let local = Path::new("/var/tmp");
        assert_eq!(resolve_address_input("/etc", local), Some(PathBuf::from("/etc")));
        assert_eq!(resolve_address_input("sub", local), Some(PathBuf::from("/var/tmp/sub")));
        assert_eq!(resolve_address_input("\"report \"", local), Some(PathBuf::from("/var/tmp/report ")));
        assert_eq!(resolve_address_input("rex://dev-box/home/dev", local), Some(PathBuf::from("rex://dev-box/home/dev")));
    }

    #[test]
    fn folder_paste_refuses_an_oversized_file_list_without_using_its_text() {
        use olo_kit::{ClipboardItem, clipboard};
        use std::{sync::mpsc::channel, time::Duration};

        crate::test_language::in_language("en", || {
            let _lint = olo_kit::lint::Lint::new();
            let paste = |files_only| {
                let (send, receive) = channel();
                super::read_paste(files_only, move |result| send.send(result).unwrap());
                receive.recv_timeout(Duration::from_secs(5)).unwrap()
            };
            clipboard::write(ClipboardItem::new_string("other text".into()).and_data("text/uri-list", vec![b'x'; (8 << 20) + 1]));
            for files_only in [true, false] {
                assert!(matches!(paste(files_only), Some((mime, Err(clipboard::ReadError::TooLarge))) if mime == "text/uri-list"));
            }
            clipboard::write(ClipboardItem::new_string("caption".into()).and_data("image/avif", &b"image"[..]));
            assert_eq!(paste(false), Some(("image/avif".into(), Ok(b"image".to_vec()))));
            assert_eq!(paste(true), None);
        });
    }

    /// A list naming no local file must never become a text clipping
    /// or a remote save.
    #[test]
    fn a_list_naming_no_file_here_pastes_nothing() {
        use std::path::PathBuf;

        crate::test_language::in_language("en", || {
            crate::holder::asked::record();
            let scratch = crate::test_dir::new("paste-none-");
            let here = scratch.path().to_owned();
            let notes = here.join("notes");
            std::fs::write(&notes, "x").unwrap();
            let remote = PathBuf::from(format!("rex://dev-box/home/dev/{}", here.file_name().unwrap().to_string_lossy()));
            let dests = [here.clone(), remote.clone()];
            let host = std::fs::read_to_string("/proc/sys/kernel/hostname").unwrap_or_default();
            let foreign = format!("not-{}", host.trim());
            assert!(!olo_xdg::open::is_this_computer(&foreign), "{foreign} is this computer");
            let notes_uri = olo_kit_base::files::file_uri(&notes);
            let elsewhere = format!("file://{foreign}{}\r\n", notes_uri.strip_prefix("file://").unwrap()).into_bytes();
            let raw = [notes_uri.as_bytes(), b"-\xff\r\n"].concat();
            let names = || std::fs::read_dir(&here).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect::<Vec<_>>();
            let asked = || (crate::holder::asked::into(&here), crate::holder::asked::into(&remote));
            for dest in &dests {
                for data in [&elsewhere, &raw] {
                    super::FolderWin::pasted(7, dest, "text/uri-list", data.clone()).unwrap();
                }
            }
            assert_eq!((names(), asked()), (vec!["notes".to_owned()], (vec![], vec![])), "what was pasted, and asked of the app");
            // Without the offer from Armada, a refused Cut must stay on the clipboard.
            let _lint = olo_kit::lint::Lint::new();
            let paths = [PathBuf::from("armada://dev-box/~/Report%20A")];
            let cut = olo_kit_base::clipboard::files(&paths, true);
            let (mime, bytes) = cut[0].clone();
            crate::copy_clip(cut);
            for dest in &dests {
                let refused = super::FolderWin::pasted(7, dest, &mime, bytes.to_vec());
                let (send, receive) = std::sync::mpsc::channel();
                super::read_paste(false, move |result| send.send(result).unwrap());
                let clip = receive.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
                assert_eq!(clip, Some((mime.clone(), Ok(bytes.to_vec()))), "the cut address changed after Paste");
                assert!(refused.unwrap_err().contains("Olo Agent Armada"));
            }
            assert_eq!(asked(), (vec![], vec![]));
            // Text, pasted as text, is seen: a clipping, and a save in the
            // Rex folder.
            for dest in &dests {
                super::FolderWin::pasted(7, dest, "text/plain", b"hello".to_vec()).unwrap();
            }
            assert_eq!((names().len(), asked()), (2, (vec!["made"], vec!["remote save"])), "a clipping of text, and what was asked of the app");
        });
    }

    /// A folder's own menu pastes into that folder, a file's (or several
    /// items') into the folder showing, and neither with nothing to paste
    /// (Ben, 2026-12-01: "no paste in the context menu for a folder").
    #[test]
    fn a_folders_menu_pastes_into_it() {
        use super::{clipboard_items, paste_place};
        let scratch = crate::test_dir::new("paste-into-");
        let dir = scratch.path().to_owned();
        std::fs::create_dir(dir.join("Pictures")).unwrap();
        std::fs::write(dir.join("notes.txt"), "x").unwrap();
        let (folder, file) = (crate::fs::entry(&dir.join("Pictures")).unwrap(), crate::fs::entry(&dir.join("notes.txt")).unwrap());
        assert_eq!(paste_place(std::slice::from_ref(&folder), &dir), (dir.join("Pictures"), true));
        assert_eq!(paste_place(std::slice::from_ref(&file), &dir), (dir.clone(), false));
        assert_eq!(paste_place(&[folder.clone(), file.clone()], &dir), (dir.clone(), false));
        let menu = |selected: &[crate::fs::Entry], can| clipboard_items(olo_kit::menu::Menu::new(""), selected, &dir, can);
        let of_folder = menu(std::slice::from_ref(&folder), true);
        assert!(of_folder.find_action("paste-into").is_some_and(|a| a.enabled) && of_folder.find_action("paste").is_none(), "a folder's menu has no Paste into Folder");
        assert!(menu(std::slice::from_ref(&file), true).find_action("paste").is_some_and(|a| a.enabled), "a file's menu has no Paste");
        assert!(menu(std::slice::from_ref(&folder), false).find_action("paste-into").is_some_and(|a| !a.enabled), "offered with nothing to paste");
    }

    #[test]
    fn column_view_parent_climbs_without_reopening_child_columns() {
        use std::path::{Path, PathBuf};

        use super::{ParentAction, plan_parent, retain_pending_after_pop};
        use crate::ViewMode;

        // Open child column: Up pops the pane instead of navigating & re-selecting.
        let root = Path::new("rex://dev-box/home/dev/src");
        let pane = Path::new("rex://dev-box/home/dev/src/project");
        assert_eq!(plan_parent(ViewMode::Columns, root, Some(pane)), ParentAction::PopPane);

        // Popping a pane drops pending selections on both the popped pane and its
        // parent column so a late listing never re-opens the popped child column.
        let mut pending = vec![
            (PathBuf::from("rex://dev-box/home/dev"), vec![PathBuf::from("rex://dev-box/home/dev/src")]),
            (PathBuf::from("rex://dev-box/home/dev/src"), vec![PathBuf::from("rex://dev-box/home/dev/src/project")]),
            (PathBuf::from("rex://dev-box/home/dev/src/project"), vec![PathBuf::from("rex://dev-box/home/dev/src/project/Cargo.toml")]),
        ];
        retain_pending_after_pop(&mut pending, &[PathBuf::from("rex://dev-box/home/dev"), PathBuf::from("rex://dev-box/home/dev/src")], Path::new("rex://dev-box/home/dev/src"));
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].0, PathBuf::from("rex://dev-box/home/dev"));

        // At Column 0: Up climbs step-by-step to the host root with `select: None`
        // (never `Some(child)`, which previously re-opened the child via `follow()`).
        let mut cur = PathBuf::from("rex://dev-box/home/dev/src");
        let mut climbed = Vec::new();
        for _ in 0..8 {
            match plan_parent(ViewMode::Columns, &cur, None) {
                ParentAction::GoTo { dir, select } => {
                    assert_eq!(select, None, "Column View Up must not re-select {cur:?}");
                    climbed.push(dir.clone());
                    cur = dir;
                }
                ParentAction::AtRoot => break,
                ParentAction::PopPane => panic!("unexpected PopPane without open child pane"),
            }
        }
        assert_eq!(climbed, [PathBuf::from("rex://dev-box/home/dev"), PathBuf::from("rex://dev-box/home"), PathBuf::from("rex://dev-box/"),]);
        assert_eq!(plan_parent(ViewMode::Columns, &cur, None), ParentAction::AtRoot);

        // Local Column View also climbs cleanly to `/`.
        assert_eq!(plan_parent(ViewMode::Columns, Path::new("/srv/example/src"), None), ParentAction::GoTo { dir: PathBuf::from("/srv/example"), select: None });
        assert_eq!(plan_parent(ViewMode::Columns, Path::new("/"), None), ParentAction::AtRoot);

        // List / Icon views still highlight the folder they came out of.
        assert_eq!(plan_parent(ViewMode::List, Path::new("/srv/example/src"), None), ParentAction::GoTo { dir: PathBuf::from("/srv/example"), select: Some(PathBuf::from("/srv/example/src")) });
        assert_eq!(
            plan_parent(ViewMode::Icons, Path::new("rex://dev-box/home/dev/src"), None),
            ParentAction::GoTo { dir: PathBuf::from("rex://dev-box/home/dev"), select: Some(PathBuf::from("rex://dev-box/home/dev/src")) }
        );
    }

    #[test]
    fn forward_reaches_a_grandchild_after_its_root_finishes_loading() {
        check_forward_destination(true);
    }

    #[test]
    fn back_only_highlights_the_folder_just_left() {
        use super::{FolderWin, fs};
        crate::test_language::in_language("en", || {
            let scratch = crate::test_dir::new("tracker-back-");
            let root = scratch.path().to_owned();
            let old = root.join("Reports");
            std::fs::write(&old, "Summary").unwrap();
            let built = root.clone();
            let (send, receive) = std::sync::mpsc::channel();
            let mut lint = olo_kit::lint::Lint::new();
            lint.tree_after(
                &olo_kit::WindowOptions::new("Files", 820.0, 380.0),
                move |cx| FolderWin::new(1, built.clone(), crate::ViewMode::List, false, cx),
                move |view, _| {
                    view.select_departed_folder(&old, &root);
                    view.listed(&root, view.root_generation, Ok(vec![fs::entry(&old).unwrap()]), None, None, None);
                    send.send(view.selected_paths()).unwrap();
                },
            );
            assert!(receive.try_recv().unwrap().is_empty());
        });
    }

    #[test]
    fn a_slow_rename_leaves_a_new_selection_and_name_field_alone() {
        use super::{FolderMsg, FolderWin, fs};
        use olo_kit::{Cx, View as _};

        crate::test_language::in_language("en", || {
            crate::holder::asked::record();
            let scratch = crate::test_dir::new("tracker-rename-");
            let root = scratch.path().to_owned();
            let (old, new, other) = (root.join("Report"), root.join("Summary.txt"), root.join("Letter"));
            std::fs::write(&old, "Draft").unwrap();
            std::fs::write(&other, "Letter").unwrap();
            let original = fs::entry(&old).unwrap();
            let letter = fs::entry(&other).unwrap();
            std::fs::rename(&old, &new).unwrap();
            let renamed = fs::entry(&new).unwrap();
            std::fs::write(&old, "Replacement").unwrap();
            let replacement = fs::entry(&old).unwrap();
            let built = root.clone();
            let (send, receive) = std::sync::mpsc::channel();
            let mut lint = olo_kit::lint::Lint::new();
            lint.tree_after(
                &olo_kit::WindowOptions::new("Files", 820.0, 380.0),
                move |cx| FolderWin::new(1, built.clone(), crate::ViewMode::List, false, cx),
                move |view, cx| {
                    let listing = |view: &mut FolderWin, file: &fs::Entry| {
                        view.listed(&root, view.root_generation, Ok(vec![file.clone(), letter.clone()]), None, None, None);
                    };
                    let submit = |view: &mut FolderWin, cx: &mut Cx<FolderWin>| {
                        listing(view, &original);
                        view.edit_name(&old, cx);
                        view.editing.as_ref().unwrap().field.update(cx, |field, cx| field.set_text("Summary.txt", cx));
                        view.end_rename(true, cx);
                        // Another file already has this path on disk.
                        let edit = crate::holder::asked::take_edit(&old).unwrap();
                        assert_eq!(edit.expected, original.ident);
                        assert_ne!(edit.expected, replacement.ident);
                        edit.attempt
                    };
                    let success = |attempt| FolderMsg::Renamed { attempt, old: old.clone(), new: new.clone(), fuse: None };
                    let refused = |attempt| FolderMsg::RetryRename { attempt, path: old.clone(), typed: "Summary.txt".into() };

                    let mut spaced = original.clone();
                    spaced.name = " Report ".into();
                    spaced.path = root.join(&spaced.name);
                    listing(view, &spaced);
                    view.edit_name(&spaced.path, cx);
                    view.end_rename(true, cx);
                    assert!(crate::holder::asked::take_rename(&spaced.path).is_none());

                    // The watch and the reply can arrive in either order.
                    let sent = submit(view, cx);
                    listing(view, &renamed);
                    view.message(success(sent), cx);
                    assert_eq!(view.selected_paths(), [new.clone()]);
                    let sent = submit(view, cx);
                    view.message(success(sent), cx);
                    listing(view, &renamed);
                    assert_eq!(view.selected_paths(), [new.clone()]);

                    // The new name hasn't appeared yet. A later choice wins.
                    let sent = submit(view, cx);
                    view.message(success(sent), cx);
                    let direction = if view.entries[0].path == old { 1 } else { -1 };
                    view.step_selection(direction).unwrap();
                    listing(view, &renamed);
                    assert_eq!(view.selected_paths(), [other.clone()]);
                    let sent = submit(view, cx);
                    view.run("select-all", cx);
                    view.run("invert", cx);
                    listing(view, &renamed);
                    view.message(success(sent), cx);
                    assert!(view.selected_paths().is_empty());

                    // A later file with the new name is a different item.
                    let sent = submit(view, cx);
                    view.message(success(sent), cx);
                    let mut different = replacement.clone();
                    different.path = new.clone();
                    different.name = renamed.name.clone();
                    listing(view, &different);
                    assert!(view.selected_paths().is_empty());

                    // rclone can change a regular file's number between a
                    // successful rename and the first listing of its new name.
                    let observed = fs::FuseFile::after_rename(std::fs::symlink_metadata(&new).unwrap());
                    let mounted = |attempt| FolderMsg::Renamed { attempt, old: old.clone(), new: new.clone(), fuse: Some(observed.clone()) };
                    let mut listed = renamed.clone();
                    listed.shown.created = None;
                    listed.ident.as_mut().unwrap().1 ^= 1 << 63;
                    let sent = submit(view, cx);
                    listing(view, &listed);
                    view.message(mounted(sent), cx);
                    assert_eq!(view.selected_paths(), [new.clone()]);

                    let sent = submit(view, cx);
                    view.message(FolderMsg::Reload(false), cx);
                    view.message(mounted(sent), cx);
                    listing(view, &listed);
                    assert_eq!(view.selected_paths(), [new.clone()]);

                    let sent = submit(view, cx);
                    view.message(FolderMsg::Reload(false), cx);
                    view.message(mounted(sent), cx);
                    let direction = if view.entries[0].path == old { 1 } else { -1 };
                    view.step_selection(direction).unwrap();
                    listing(view, &listed);
                    assert_eq!(view.selected_paths(), [other.clone()]);

                    let sent = submit(view, cx);
                    view.message(FolderMsg::Reload(false), cx);
                    view.message(mounted(sent), cx);
                    let mut changed = listed.clone();
                    changed.size += 1;
                    listing(view, &changed);
                    assert!(view.selected_paths().is_empty());
                    // A later refresh must not revive the old request.
                    listing(view, &listed);
                    assert!(view.selected_paths().is_empty());

                    // Only the same edit can reopen after the alert.
                    let sent = submit(view, cx);
                    view.message(refused(sent), cx);
                    assert_eq!(view.editing.as_ref().unwrap().text(cx), "Summary.txt");
                    view.end_rename(false, cx);
                    let sent = submit(view, cx);
                    view.edit_name(&other, cx);
                    view.message(refused(sent), cx);
                    assert_eq!(view.editing.as_ref().unwrap().path, other);
                    view.end_rename(false, cx);
                    view.select_paths(std::slice::from_ref(&old));
                    view.message(refused(sent), cx);
                    assert!(view.editing.is_none());
                    let sent = submit(view, cx);
                    listing(view, &replacement);
                    view.message(refused(sent), cx);
                    assert!(view.editing.is_none());
                    send.send(()).unwrap();
                },
            );
            receive.try_recv().unwrap();
        });
    }

    #[test]
    fn a_rename_alert_preserves_a_newer_label_and_only_its_own_reply_reopens_it() {
        use super::{FolderMsg, FolderWin, fs};
        use crate::holder::asked;
        use olo_kit::{Cx, View as _};
        use olo_xdg::launcher;

        crate::test_language::in_language("en", || {
            asked::record();
            let dir = crate::test_dir::new("tracker-label-");
            let root = dir.path().to_owned();
            let path = root.join("notes.desktop");
            std::fs::write(&path, "[Desktop Entry]\nType=Application\nName=Diary\nExec=/bin/true\n").unwrap();
            let permissions = launcher::Permissions::from_entries(&[launcher::read(&path).unwrap()], &root.join("permissions"));
            let mut entry = fs::entry(&path).unwrap();
            entry.launcher = crate::launchers::read(&path, &std::sync::OnceLock::from(permissions));
            let built = root.clone();
            let mut lint = olo_kit::lint::Lint::new();
            lint.tree_after(
                &olo_kit::WindowOptions::new("Files", 820.0, 380.0),
                move |cx| FolderWin::new(1, built.clone(), crate::ViewMode::List, false, cx),
                move |view, cx| {
                    view.listed(&root, view.root_generation, Ok(vec![entry]), None, None, None);
                    let edit = |view: &mut FolderWin, cx: &mut Cx<FolderWin>, typed: &str| {
                        view.edit_name(&path, cx);
                        let field = view.editing.as_ref().unwrap();
                        assert_eq!(field.text(cx), "Diary");
                        field.field.update(cx, |f, cx| f.set_text(typed, cx));
                    };
                    let submit = |view: &mut FolderWin, cx: &mut Cx<FolderWin>| {
                        edit(view, cx, "Plans");
                        view.end_rename(true, cx);
                        asked::take_rename(&path).unwrap().1
                    };
                    let refuse = |attempt| FolderMsg::RetryRename { attempt, path: path.clone(), typed: "Plans".into() };

                    // This launcher shows its trusted label. Leaving
                    // that label alone must not submit a file rename.
                    view.edit_name(&path, cx);
                    view.end_rename(true, cx);
                    assert!(asked::take_rename(&path).is_none());

                    let first = submit(view, cx);
                    edit(view, cx, "Frid");
                    view.message(FolderMsg::RenameWarning(true), cx);
                    view.window_activated(false, cx);
                    assert!(asked::take_rename(&path).is_none());
                    view.message(refuse(first), cx);
                    assert_eq!(view.editing.as_ref().unwrap().text(cx), "Frid");
                    // Focus returned. A normal blur still submits, even
                    // if the alert is open in another window.
                    view.window_activated(true, cx);
                    view.window_activated(false, cx);
                    assert_eq!(asked::take_rename(&path).unwrap().0, "Frid");
                    view.message(FolderMsg::RenameWarning(false), cx);

                    // The two attempts have identical paths and labels.
                    // Neither an older success nor a refusal may take
                    // the more recent edit's place.
                    for success in [false, true] {
                        let earlier = submit(view, cx);
                        let later = submit(view, cx);
                        let reply = if success { FolderMsg::Renamed { attempt: earlier, old: path.clone(), new: path.clone(), fuse: None } } else { refuse(earlier) };
                        view.message(reply, cx);
                        assert!(view.editing.is_none());
                        view.message(refuse(later), cx);
                        assert_eq!(view.editing.as_ref().unwrap().text(cx), "Plans");
                        view.end_rename(false, cx);
                        assert!(asked::take_rename(&path).is_none());
                    }
                },
            );
        });
    }

    #[test]
    fn only_return_retries_an_unchanged_refused_name() {
        use super::{FolderMsg, FolderWin, ViewMode};
        use crate::holder::asked;
        use olo_kit::{View as _, lint};

        crate::test_language::in_language("en", || {
            asked::record();
            let _lint = lint::Lint::new();
            let dir = crate::test_dir::new("refused-name-");
            let old = dir.path().join("Draft.txt");
            std::fs::write(&old, "Draft").unwrap();
            std::fs::write(dir.path().join("Taken.txt"), "Keep").unwrap();
            let root = dir.path().to_owned();
            let window = olo_kit::open_window(olo_kit::WindowOptions::new("Files", 620., 380.), move |cx| FolderWin::new(1, root, ViewMode::List, false, cx));
            lint::until_drawn(&window, "both files", |view, _| !view.loading && view.entries.len() == 2);
            const ATTEMPT: &str = "  Taken.txt  ";
            let refused = || {
                let path = old.clone();
                window.update(move |view, cx| {
                    view.edit_name(&path, cx);
                    view.editing.as_ref().unwrap().field.update(cx, |f, cx| f.set_text(ATTEMPT, cx));
                    view.end_rename(true, cx);
                    let (typed, attempt) = asked::take_rename(&path).unwrap();
                    view.message(FolderMsg::RetryRename { path, typed, attempt }, cx);
                });
                lint::until_drawn(&window, "the rejected name", |view, cx| view.editing.as_ref().is_some_and(|edit| edit.field.is_focused(cx) && edit.text(cx) == ATTEMPT));
            };
            let key = |key: &'static str| {
                lint::drawn(&window, move |cx| cx.headless_key(key)).recv_timeout(lint::DRAWN_GUARD).unwrap();
                lint::settle(&window);
            };
            let blur = || {
                window.update(|view, cx| view.window_activated(false, cx));
                lint::settle(&window);
                asked::take_rename(&old).map(|(name, _)| name)
            };

            refused();
            lint::drawn(&window, |cx| {
                let row = cx.agent_nodes().into_iter().find(|n| n.role == "Row" && n.selected == Some(false)).unwrap();
                cx.headless_click(row.bounds.center())
            })
            .recv_timeout(lint::DRAWN_GUARD)
            .unwrap();
            lint::settle(&window);
            assert!(lint::drawn(&window, |cx| cx.agent_nodes().iter().all(|n| n.role != "TextInput")));
            assert!(asked::take_rename(&old).is_none());

            refused();
            assert_eq!(blur(), None);
            refused();
            key("enter");
            assert_eq!(asked::take_rename(&old).unwrap().0, ATTEMPT);
            refused();
            key("p->p");

            // Both warnings have closed by the time the folder can
            // handle their focus events. The second opened before the
            // keyboard returned from the first.
            let queued = window.clone();
            lint::drawn(&window, move |_| {
                let messages = queued.messenger();
                let warning = |open| assert!(messages.send(FolderMsg::RenameWarning(open)));
                let focus = |active| queued.update(move |view, cx| view.window_activated(active, cx));
                warning(true);
                focus(false);
                warning(false);
                warning(true);
                focus(true);
                focus(false);
                warning(false);
                focus(true);
            });
            assert!(lint::drawn(&window, |cx| cx.agent_nodes().iter().any(|n| n.role == "TextInput" && n.value.as_ref().is_some_and(|v| v.as_str() == "p"))));
            assert!(asked::take_rename(&old).is_none());

            // A warning that never took focus must not prevent the
            // next switch to another app from saving the new name.
            let messages = window.messenger();
            assert!(messages.send(FolderMsg::RenameWarning(true)));
            assert!(messages.send(FolderMsg::RenameWarning(false)));
            assert_eq!(blur().as_deref(), Some("p"));
            window.close();
        });
    }

    #[test]
    fn forward_from_a_listed_root_reaches_the_third_folder() {
        check_forward_destination(false);
    }

    fn check_forward_destination(delay_root: bool) {
        use super::{FolderWin, fs};

        crate::test_language::in_language("en", || {
            let scratch = crate::test_dir::new("tracker-route-");
            let root = scratch.path().to_owned();
            let reports = root.join("Reports");
            let january = reports.join("January");
            let invoices = january.join("Invoices");
            std::fs::create_dir_all(&invoices).unwrap();
            let destination = if delay_root { january.clone() } else { invoices.clone() };
            let path = destination.clone();
            let first = fs::entry(&reports).unwrap();
            let rest = [fs::entry(&january).unwrap(), fs::entry(&invoices).unwrap()];
            let built = root.clone();
            let (saved, result) = std::sync::mpsc::channel();
            let mut lint = olo_kit::lint::Lint::new();
            lint.tree_after(
                &olo_kit::WindowOptions::new("Files", 820.0, 380.0),
                move |cx| FolderWin::new(1, built.clone(), crate::ViewMode::Columns, false, cx),
                move |view, cx| {
                    view.history.push(path);
                    if delay_root {
                        view.listed(&root, view.root_generation, Ok(vec![]), None, None, None);
                        view.request(None);
                        view.go(1, cx);
                        view.listed(&root, view.root_generation, Ok(vec![first]), None, None, None);
                    } else {
                        view.listed(&root, view.root_generation, Ok(vec![first]), None, None, None);
                        view.go(1, cx);
                    }
                    for (k, entry) in rest.into_iter().enumerate() {
                        let Some(pane) = view.panes.get(k) else { break };
                        let (dir, generation) = (pane.path.clone(), pane.generation);
                        view.listed(&dir, generation, Ok(vec![entry]), None, None, None);
                    }
                    saved.send((view.location(), view.current_dir(), view.pending_select.is_empty())).unwrap();
                },
            );
            assert_eq!(result.try_recv().unwrap(), (destination.clone(), destination, true));
        });
    }

    #[test]
    fn a_recreated_folder_does_not_take_over_the_selection_after_forward() {
        check_forward_selection(false, "choose");
    }

    #[test]
    fn a_choice_made_during_refresh_supersedes_forward() {
        check_forward_selection(true, "choose");
    }

    #[test]
    fn select_all_during_refresh_supersedes_forward() {
        check_forward_selection(true, "select-all");
    }

    #[test]
    fn invert_during_refresh_supersedes_forward() {
        check_forward_selection(true, "invert");
    }

    #[test]
    fn a_quick_look_arrow_during_refresh_supersedes_forward() {
        check_forward_selection(true, "step");
    }

    #[test]
    fn the_menu_keeps_a_multiple_selection_during_refresh() {
        check_forward_selection(true, "menu");
    }

    fn check_forward_selection(refresh: bool, action: &'static str) {
        use super::{FolderWin, fs, watch};

        crate::test_language::in_language("en", || {
            let scratch = crate::test_dir::new("tracker-forward-");
            let root = scratch.path().to_owned();
            let reports = root.join("Reports");
            let notes = root.join("Notes");
            let archive = root.join("Archive");
            std::fs::create_dir_all(reports.join("January")).unwrap();
            std::fs::write(&notes, "Draft").unwrap();
            std::fs::rename(&reports, &archive).unwrap();
            let listing = vec![fs::entry(&archive).unwrap(), fs::entry(&notes).unwrap()];
            std::fs::create_dir_all(reports.join("January")).unwrap();
            let added = watch::Change::Item { dir: root.clone(), path: reports.clone(), entry: fs::entry(&reports) };
            let (saved, result) = std::sync::mpsc::channel();
            let built = root.clone();
            let drive = root.clone();
            let mut lint = olo_kit::lint::Lint::new();
            lint.tree_after(
                &olo_kit::WindowOptions::new("Files", 820.0, 380.0),
                move |cx| FolderWin::new(1, built.clone(), crate::ViewMode::Columns, false, cx),
                move |view, cx| {
                    // Back returned to the parent before Reports moved.
                    view.history.push(reports.join("January"));
                    view.listed(&drive, view.root_generation, Ok(listing), None, None, None);
                    if refresh {
                        view.request(None);
                    }
                    view.go(1, cx);
                    let waiting = !view.pending_select.is_empty();
                    match action {
                        "choose" => view.choose(0, 1),
                        "step" => {
                            view.step_selection(-1).unwrap();
                        }
                        "menu" => {
                            view.list.select_all(view.entries.len());
                            view.select_for_column_menu(0, Some(1));
                        }
                        "select-all" | "invert" => view.run(action, cx),
                        _ => unreachable!(),
                    }
                    if matches!(action, "choose" | "menu") {
                        view.record_location();
                    }
                    view.apply(&[added], cx);
                    saved.send((view.selected_paths(), view.location(), waiting, view.pending_select.is_empty())).unwrap();
                },
            );
            let selected = if matches!(action, "choose" | "step") { vec![notes] } else { vec![archive, notes] };
            assert_eq!(result.try_recv().unwrap(), (selected, root, refresh, true), "{action}");
        });
    }

    #[test]
    fn clearing_a_loading_column_cancels_its_first_row_request() {
        use super::{FolderWin, fs};

        crate::test_language::in_language("en", || {
            let scratch = crate::test_dir::new("tracker-first-");
            let root = scratch.path().to_owned();
            let reports = root.join("Reports");
            let notes = reports.join("Notes");
            std::fs::create_dir(&reports).unwrap();
            std::fs::write(&notes, "Draft").unwrap();
            let entry = fs::entry(&notes).unwrap();
            let (saved, result) = std::sync::mpsc::channel();
            let mut lint = olo_kit::lint::Lint::new();
            lint.tree_after(
                &olo_kit::WindowOptions::new("Files", 820.0, 380.0),
                move |cx| FolderWin::new(1, root.clone(), crate::ViewMode::Columns, false, cx),
                move |view, _| {
                    view.open_column(0, reports.clone(), false);
                    view.active = 1;
                    view.panes[0].first = true;
                    view.select_for_column_menu(1, None);
                    view.listed(&reports, view.panes[0].generation, Ok(vec![entry]), None, None, None);
                    saved.send(view.selected_paths()).unwrap();
                },
            );
            assert!(result.try_recv().unwrap().is_empty());
        });
    }

    #[test]
    fn closing_a_column_does_not_redirect_its_menu_to_the_parent() {
        use super::{FolderWin, fs};

        crate::test_language::in_language("en", || {
            let scratch = crate::test_dir::new("tracker-menu-");
            let root = scratch.path().to_owned();
            let folder = root.join("Archive");
            let note = folder.join("Notes");
            let other = root.join("Other");
            std::fs::create_dir(&folder).unwrap();
            std::fs::write(&note, "Draft").unwrap();
            std::fs::write(&other, "Letter").unwrap();
            let listing = vec![fs::entry(&folder).unwrap(), fs::entry(&other).unwrap()];
            let entry = fs::entry(&note).unwrap();
            let (built, child) = (root.clone(), folder.clone());
            let (send, receive) = std::sync::mpsc::channel();
            let mut lint = olo_kit::lint::Lint::new();
            lint.tree_after(
                &olo_kit::WindowOptions::new("Files", 820.0, 380.0),
                move |cx| FolderWin::new(1, built.clone(), crate::ViewMode::Columns, false, cx),
                move |view, cx| {
                    view.listed(&root, view.root_generation, Ok(listing), None, None, None);
                    view.choose(0, 0);
                    let generation = view.panes[0].generation;
                    view.listed(&child, generation, Ok(vec![entry]), None, None, None);
                    view.select_for_column_menu(1, Some(0));
                    let command = view.context_command();
                    view.listed(&child, generation, Err("Moved".into()), None, None, None);
                    command(view, "select-all", cx);
                    let old = view.selected_paths();
                    view.context_command()(view, "select-all", cx);
                    send.send((old, view.selected_paths())).unwrap();
                },
            );
            assert_eq!(receive.try_recv().unwrap(), (vec![folder.clone()], vec![folder, other]));
        });
    }

    #[test]
    fn local_path_resolution_distinguishes_dirs_hidden_files_and_missing() {
        use super::{LocalResolution, resolve_local_path};
        let scratch = crate::test_dir::new("addr-resolve-");
        let dir = scratch.path();
        let sub = dir.join("sub");
        std::fs::create_dir(&sub).unwrap();
        let vis = dir.join("readme.txt");
        let hid = dir.join(".secret");
        std::fs::write(&vis, b"hi").unwrap();
        std::fs::write(&hid, b"shh").unwrap();

        assert!(matches!(resolve_local_path(&sub), Ok(LocalResolution::Dir(p)) if p == sub.canonicalize().unwrap()));
        assert!(matches!(resolve_local_path(&vis), Ok(LocalResolution::File { hidden: false, .. })));
        assert!(matches!(resolve_local_path(&hid), Ok(LocalResolution::File { hidden: true, .. })));
        assert!(matches!(resolve_local_path(&dir.join("nope")), Ok(LocalResolution::Missing)));
    }

    #[test]
    fn path_resolver_is_single_thread_coalesces_duplicates_keeps_newest_and_cancels() {
        use std::{
            collections::HashSet,
            path::PathBuf,
            sync::{Arc, Condvar, Mutex, atomic::Ordering},
            thread::ThreadId,
            time::Duration,
        };

        use super::{PathResolveJob, PathResolver, SubmitOutcome};

        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let started = Arc::new((Mutex::new(Vec::<(PathBuf, ThreadId)>::new()), Condvar::new()));
        let cancelled = Arc::new(Mutex::new(Vec::<PathBuf>::new()));

        let g = gate.clone();
        let s = started.clone();
        let c = cancelled.clone();
        let delivered = Arc::new((Mutex::new(Vec::<PathBuf>::new()), Condvar::new()));
        let d = delivered.clone();
        let resolver = PathResolver::with_runner(move |job, cancel, wake| {
            let tid = std::thread::current().id();
            {
                let (m, cv) = &*s;
                m.lock().unwrap().push((job.target.clone(), tid));
                cv.notify_all();
            }
            if job.target.as_os_str() == "/slow" {
                let (m, cv) = &*g;
                let mut open = m.lock().unwrap();
                let deadline = std::time::Instant::now() + Duration::from_secs(5);
                while !*open {
                    let rem = deadline.saturating_duration_since(std::time::Instant::now());
                    assert!(!rem.is_zero(), "timed out waiting for test gate");
                    open = cv.wait_timeout(open, rem.min(Duration::from_millis(20))).unwrap().0;
                }
                if cancel.load(Ordering::Acquire) {
                    c.lock().unwrap().push(job.target.clone());
                }
                // Confirm wake fd became readable on cancellation.
                if let Some(fd) = wake.raw_fd() {
                    let mut pollfd = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
                    // SAFETY: valid single pollfd on stack.
                    let ready = unsafe { libc::poll(&mut pollfd, 1, 0) };
                    assert!(ready > 0, "CancelWake must become readable when in-flight job is cancelled");
                }
            }
            let d_post = d.clone();
            let target = job.target;
            Some(Box::new(move |_| {
                let (m, cv) = &*d_post;
                m.lock().unwrap().push(target);
                cv.notify_all();
            }))
        });

        let wait_started = |need: usize| {
            let (m, cv) = &*started;
            let mut v = m.lock().unwrap();
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while v.len() < need {
                let rem = deadline.saturating_duration_since(std::time::Instant::now());
                assert!(!rem.is_zero(), "timed out waiting for {need} started jobs");
                v = cv.wait_timeout(v, rem).unwrap().0;
            }
            v.clone()
        };
        let wait_delivered = |need: usize| {
            let (m, cv) = &*delivered;
            let mut v = m.lock().unwrap();
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while v.len() < need {
                let rem = deadline.saturating_duration_since(std::time::Instant::now());
                assert!(!rem.is_zero(), "timed out waiting for {need} delivered jobs");
                v = cv.wait_timeout(v, rem).unwrap().0;
            }
            v.clone()
        };

        let make = |edit_gen: u64, target: &str| PathResolveJob {
            edit_gen,
            target: PathBuf::from(target),
            hidden: false,
            current_loc: PathBuf::from("/current"),
            current_healthy: true,
            allow_same_dir_shortcut: true,
        };

        // First submission starts on the single worker thread.
        assert_eq!(resolver.submit(make(1, "/slow")), SubmitOutcome::Scheduled);
        wait_started(1);

        // Duplicate Enter on the same target while in-flight coalesces cleanly.
        assert_eq!(resolver.submit(make(2, "/slow")), SubmitOutcome::Coalesced);

        // Multiple newer targets while blocked retain only the newest target and cancel the in-flight one.
        assert_eq!(resolver.submit(make(3, "/drop-1")), SubmitOutcome::Scheduled);
        // Duplicate queued target coalesces without churning generation.
        assert_eq!(resolver.submit(make(4, "/drop-1")), SubmitOutcome::Coalesced);
        assert_eq!(resolver.submit(make(5, "/drop-2")), SubmitOutcome::Scheduled);
        assert_eq!(resolver.submit(make(6, "/newest")), SubmitOutcome::Scheduled);

        // Release the blocked call and wait for `/newest` to deliver.
        {
            let (m, cv) = &*gate;
            *m.lock().unwrap() = true;
            cv.notify_all();
        }
        let v = wait_started(2);
        let targets: Vec<PathBuf> = v.iter().map(|(p, _)| p.clone()).collect();
        let threads: HashSet<ThreadId> = v.iter().map(|(_, t)| *t).collect();
        assert_eq!(targets, vec![PathBuf::from("/slow"), PathBuf::from("/newest")]);
        assert_eq!(threads.len(), 1, "resolver must reuse one bounded worker thread");
        assert_eq!(*cancelled.lock().unwrap(), vec![PathBuf::from("/slow")]);

        // Once `/newest` delivers, `in_flight` is already cleared so retrying the same target immediately schedules again.
        let done = wait_delivered(1);
        assert_eq!(done, vec![PathBuf::from("/newest")]);
        assert_eq!(resolver.submit(make(7, "/newest")), SubmitOutcome::Scheduled);
        wait_delivered(2);
        resolver.shutdown();
    }

    #[test]
    fn resolve_and_verify_reuses_listing_and_rejects_unreadable_dir_before_switching() {
        use std::{os::unix::fs::PermissionsExt, sync::atomic::AtomicBool};

        use super::{AddressOutcome, PathResolveJob, resolve_and_verify};
        use olo_files::progress::CancelWake;

        let scratch = crate::test_dir::new("verify-listing-");
        let dir = scratch.path().to_owned();
        let good = dir.join("readable");
        let locked = dir.join("locked");
        std::fs::create_dir(&good).unwrap();
        std::fs::create_dir(&locked).unwrap();
        let file = good.join("hello.txt");
        std::fs::write(&file, b"hello").unwrap();

        let cancel = AtomicBool::new(false);
        let wake = CancelWake::new();

        // Readable directory returns its verified listing immediately without
        // blocking the single resolver thread on `statvfs` (`free_bytes: None`).
        let job_good = PathResolveJob { edit_gen: 1, target: good.clone(), hidden: false, current_loc: dir.clone(), current_healthy: true, allow_same_dir_shortcut: true };
        match resolve_and_verify(&job_good, &cancel, &wake).0 {
            AddressOutcome::Ready(v) => {
                assert_eq!(v.dir, good.canonicalize().unwrap());
                assert_eq!(v.entries.len(), 1);
                assert_eq!(v.entries[0].name, "hello.txt");
                assert_eq!(v.free_bytes, None);
                assert_eq!(v.select, None);
            }
            _ => panic!("expected verified Ready listing for readable dir"),
        }

        // File in another directory verifies & lists its parent once and carries `select`.
        let job_file = PathResolveJob { edit_gen: 2, target: file.clone(), hidden: false, current_loc: dir.clone(), current_healthy: true, allow_same_dir_shortcut: true };
        match resolve_and_verify(&job_file, &cancel, &wake).0 {
            AddressOutcome::Ready(v) => {
                assert_eq!(v.dir, good.canonicalize().unwrap());
                assert_eq!(v.select, Some(good.canonicalize().unwrap().join("hello.txt")));
                assert_eq!(v.entries.len(), 1);
            }
            _ => panic!("expected verified Ready listing for file in another dir"),
        }

        // File in the already-loaded healthy directory selects in place without re-listing,
        // unless `allow_same_dir_shortcut` is false (fallback when item is not yet in the pane).
        let job_same = PathResolveJob { edit_gen: 3, target: file.clone(), hidden: false, current_loc: good.canonicalize().unwrap(), current_healthy: true, allow_same_dir_shortcut: true };
        assert!(matches!(resolve_and_verify(&job_same, &cancel, &wake).0, AddressOutcome::SelectInCurrent { .. }));
        let job_same_full = PathResolveJob { allow_same_dir_shortcut: false, ..job_same };
        assert!(matches!(resolve_and_verify(&job_same_full, &cancel, &wake).0, AddressOutcome::Ready(_)));

        // Unreadable directory (both 0000 and 0444 missing search bit) fails verification
        // before replacing the current folder (skipped only if uid 0).
        // SAFETY: geteuid has no preconditions.
        if unsafe { libc::geteuid() } != 0 {
            std::fs::write(locked.join("child.txt"), b"x").unwrap();
            std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
            let job_locked = PathResolveJob { edit_gen: 4, target: locked.clone(), hidden: false, current_loc: good.clone(), current_healthy: true, allow_same_dir_shortcut: true };
            let out = resolve_and_verify(&job_locked, &cancel, &wake).0;
            assert!(matches!(out, AddressOutcome::Error(_)), "mode-0000 directory must fail verification");

            std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o444)).unwrap();
            let job_no_exec = PathResolveJob { edit_gen: 5, target: locked.clone(), hidden: false, current_loc: good.clone(), current_healthy: true, allow_same_dir_shortcut: true };
            let out_no_exec = resolve_and_verify(&job_no_exec, &cancel, &wake).0;
            std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
            assert!(matches!(out_no_exec, AddressOutcome::Error(_)), "mode-0444 populated directory must fail strict verification instead of appearing empty");
        }
    }

    #[test]
    fn saved_folder_preserves_deepest_column_location_and_reads_legacy_state() {
        use std::path::PathBuf;

        use crate::{SavedFolder, ViewMode, model::SortKey};

        let saved = SavedFolder {
            path: PathBuf::from("rex://dev-box/home/dev"),
            path_bytes: None,
            location: Some(PathBuf::from("rex://dev-box/home/dev/src/olo")),
            location_bytes: None,
            size: (720, 480),
            view: ViewMode::Columns,
            sort: (SortKey::Name, true),
            own_sort: false,
            selected: Vec::new(),
            selected_bytes: Vec::new(),
        };
        let json = serde_json::to_string(&saved).unwrap();
        let decoded: SavedFolder = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, saved);
        assert_eq!(decoded.root_path(), PathBuf::from("rex://dev-box/home/dev"));
        assert_eq!(decoded.location_path(), Some(PathBuf::from("rex://dev-box/home/dev/src/olo")));

        // Non-UTF-8 Unix root, deepest column location, and selection all round-trip losslessly.
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStringExt;
            let raw_root = b"/var/tmp/root-\xfe".to_vec();
            let raw_loc = b"/var/tmp/root-\xfe/dir-\xff/sub".to_vec();
            let raw_sel = b"/var/tmp/root-\xfe/dir-\xff/sub/file.txt".to_vec();
            let non_utf8_root = PathBuf::from(std::ffi::OsString::from_vec(raw_root.clone()));
            let non_utf8_loc = PathBuf::from(std::ffi::OsString::from_vec(raw_loc.clone()));
            let non_utf8_sel = PathBuf::from(std::ffi::OsString::from_vec(raw_sel.clone()));
            let (path, path_bytes) = super::encode_saved_path(&non_utf8_root);
            let saved_raw = SavedFolder {
                path,
                path_bytes,
                location: None,
                location_bytes: Some(raw_loc),
                size: (720, 480),
                view: ViewMode::Columns,
                sort: (SortKey::Name, true),
                own_sort: false,
                selected: Vec::new(),
                selected_bytes: vec![raw_sel],
            };
            let json_raw = serde_json::to_string(&saved_raw).unwrap();
            let decoded_raw: SavedFolder = serde_json::from_str(&json_raw).unwrap();
            assert_eq!(decoded_raw.root_path(), non_utf8_root);
            assert_eq!(decoded_raw.location_path(), Some(non_utf8_loc));
            assert_eq!(decoded_raw.selected_paths(), vec![non_utf8_sel]);
        }

        // Legacy saved state without `location` / `*_bytes` deserializes cleanly.
        let legacy = r#"{"path":"/home/dev","size":[560,380],"view":"Columns","sort":["Name",true],"own_sort":false,"selected":["/home/dev/src"]}"#;
        let parsed: SavedFolder = serde_json::from_str(legacy).unwrap();
        assert_eq!(parsed.root_path(), PathBuf::from("/home/dev"));
        assert_eq!(parsed.location, None);
        assert_eq!(parsed.location_path(), None);
        assert_eq!(parsed.selected_paths(), vec![PathBuf::from("/home/dev/src")]);
    }
}
