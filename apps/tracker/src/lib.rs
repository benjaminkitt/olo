//! Tracker: the desktop (icons for volumes, Home, Trash and ~/Desktop) and
//! spatial folder windows, one per folder on each workspace, as on BeOS.
//! On olo-kit: every window is its own view on a looper of its own, and
//! does what it can itself (lists its folder, selects, drags, takes
//! drops, edits a name). The app's looper is a hub ([`Hub`]): the windows
//! open, the file operations running and their history (Undo), the
//! folders followed on disk, Quick Look. A window asks things of it
//! through the proxy ([`ToHub`]) and is told what happened by a message;
//! what the windows all read (Undo's names, the places, the jobs running,
//! what each window shows) is the app's, behind locks.

#[cfg(test)]
mod hosted_tests;
#[cfg(test)]
#[path = "../../../tools/dev/test_dir.rs"]
mod test_dir;
#[cfg(test)]
#[path = "../../../tools/dev/test_language.rs"]
mod test_language;

mod appimages;
mod archive_win;
mod archives;
mod backups;
mod desktop;
mod filemanager;
mod holder;
mod ops;
mod panels;
mod projects;
mod quicklook;
mod rex;
mod thumbs;
mod undo;

use std::{
    collections::{BTreeSet, HashMap, HashSet, VecDeque},
    path::{Path, PathBuf},
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use olo_kit::{
    RaiseGroup, WindowHandle, WindowOptions,
    instance::{self, Launch},
    notify::{NoteEvent, NoteId, Notifier},
    widgets::{AlertChain, AppAlert, open_app_alert},
    workspaces,
};
use olo_sync::Mutex;

// A folder's view is `olo-folder-view`'s (Tracker's windows, the Armada
// app's file manager), and its Get Info and Find windows too; Tracker
// holds them (`holder.rs`).
pub use olo_folder_view::folder::{FolderWin as FolderPane, NewFolderWindow};
pub use olo_folder_view::{
    Entry, FolderAsk, JobKind, PendingRemoteSave, SavedFolder, ViewMode, WinInfo, confirm_empty_trash, copy_clip, dropped_into, hidden, info_of, now_on_disk, open_with, publish, say_leftovers,
    say_leftovers_alone, shared,
};
use olo_folder_view::{
    columns,
    find::{FindMsg, FindWin},
    folder, fs, goto,
    info::{InfoMsg, InfoWin},
    items, launchers, watch,
};

use crate::{
    desktop::{Desktop, DesktopMsg},
    folder::{FolderMsg, FolderWin},
    panels::StatusWin,
    quicklook::{QuickLook, QuickMsg},
};

const APP_ID: &str = "olo.tracker";

/// What a window (or a worker of the app's) asks of the app, on its
/// looper.
pub enum ToHub {
    Pane(u64, olo_kit::Messenger<FolderMsg>),
    // ---- from workers ----
    JobDone(u64, ops::Outcome),
    TrashRecoveryWarning(ops::Leftovers),
    /// A job has been running a while: time to show the status window.
    JobSlow(u64),
    /// Files changed in folders being shown.
    Changed(Vec<watch::Change>),
    /// Preferences ▸ Tracker changed (or was first read).
    Settings(olo_protocol::TrackerSettings),
    /// Deskbar moved (Preferences ▸ Deskbar ▸ Place), folded or unfolded
    /// (`DeskbarSettings::is_folded`): redraw any open desktop window.
    Deskbar(olo_protocol::deskbar::Spot, bool),
    /// A panel changed the space available for desktop icons.
    FreeAreas,
    /// A file drop on the desktop. The worker chooses the final names.
    DesktopDrop {
        kind: JobKind,
        sources: Vec<PathBuf>,
        dest: PathBuf,
        origin: u64,
        at: olo_kit::Point<olo_kit::Pixels>,
        snap: bool,
    },
    /// A picture is ready: a thumbnail, an AppImage's icon.
    Thumb,
    /// DiskBackup's service said which of a folder's files are backed up
    /// as they are now (None: it couldn't).
    Marks(PathBuf, Option<HashSet<String>>),
    /// DiskBackup went on or off, or finished a backup (on, its last).
    Backup(bool, Option<i64>),
    /// What one request to show things comes to, read on a worker: its
    /// number ([`Reveals::ask`]), its paths on this computer or on Rex
    /// hosts, and whether this is its last part.
    Show(u64, Shows, bool),
    /// A request's alerts asked for so far have all opened: its parts
    /// held for them are shown ([`Hub::show_queued`]).
    ShowQueued(u64),
    /// Two edits of the same file can ask for the same name.
    EditName {
        win: u64,
        path: PathBuf,
        name: String,
        attempt: u64,
        expected: Option<(u64, u64)>,
        edits_label: Option<bool>,
    },
    /// A remote rename finished off the looper.
    RemoteRenamed {
        win: Option<u64>,
        attempt: Option<u64>,
        old: PathBuf,
        again: Option<String>,
        result: Result<(PathBuf, undo::Change), String>,
    },
    /// A worker tried to change a file name or launcher label. Keep
    /// what was typed when the person can correct it and try again.
    Renamed {
        request: Renaming,
        fuse: Option<Box<fs::FuseFile>>,
        old: PathBuf,
        current: String,
        again: Option<String>,
        result: Result<(PathBuf, undo::Change), String>,
    },
    /// A local file system could not guarantee a no-replace rename.
    AskRename {
        request: Renaming,
        offer: Box<LocalRename>,
    },
    /// The display thread has the request to close this warning.
    RenameWarningClosed(RenameAnswer),
    /// A step done there and then (a new folder, a paste, icons placed).
    Done(String, undo::Change),
    /// Quick Look's arrows: its window's selection a step on.
    LookStep(isize),
    LookClosed,
    StopJob(u64),
    /// Compress or Extract (`archives.rs`): `targets`, a name chosen for
    /// the archive; `password`, an archive's.
    ArchiveJob {
        kind: ops::Kind,
        sources: Vec<PathBuf>,
        dest: Option<PathBuf>,
        targets: ops::Targets,
        origin: Option<u64>,
        password: Option<String>,
        /// Keep the password in Passwords once the job has worked.
        keep: bool,
    },
    /// A window to another display has its copy there: it goes here.
    Gone(u64),
    ShowTrash(PathBuf, bool),
    /// FileManager1 can carry Unix names that launch arguments cannot.
    RevealPaths(Vec<PathBuf>),
    /// A folder looked up off the hub. Keep the source for Back and
    /// the notification's activation token until its window is known.
    FolderReady {
        path: PathBuf,
        from: Option<PathBuf>,
        token: Option<String>,
    },
    /// What a folder window (or what it shares with the app) asks.
    Asked(FolderAsk),
}

pub fn to_hub(message: impl Into<ToHub>) {
    // (A `ToHub`, always: the looper takes nothing else.)
    let message: ToHub = message.into();
    // JobDone may already be ahead of this command in the hub’s queue.
    if matches!(message, ToHub::Asked(FolderAsk::UndoRedo(..))) && HISTORY_BUSY.load(Ordering::Acquire) {
        return;
    }
    olo_kit::proxy().send(message);
}

impl From<FolderAsk> for ToHub {
    fn from(ask: FolderAsk) -> ToHub {
        ToHub::Asked(ask)
    }
}

/// Tracker's own workspace (`TilingSettings::app_workspaces`), as
/// app_server's settings last said: where its new windows open, so where
/// a folder's window is looked for (`Hub::folder_window`).
static OWN_WORKSPACE: Mutex<Option<u32>> = Mutex::new(None);

/// This Tracker shows the desktop (`Hub::open_desktop`): it doesn't quit
/// when asked to.
static SHOWS_DESKTOP: AtomicBool = AtomicBool::new(false);

/// Tracker's one way out, whenever Quit is asked (a folder window's Quit,
/// Deskbar's Quit, an agent's `QuitApp`). The desktop's Tracker stays:
/// ending it would take the desktop away until the session started it
/// again; Close All still closes its folder windows as any window's close
/// box does.
fn quit() {
    if SHOWS_DESKTOP.load(Ordering::Acquire) {
        tracing::info!("tracker: asked to quit; the desktop keeps running");
    } else {
        olo_kit::close_all_and_quit();
    }
}

/// The file operations running (Tracker Status shows them; an upgrade
/// waits for them).
static JOBS: Mutex<Vec<Arc<ops::Job>>> = Mutex::new(Vec::new());

// The hub publishes this before starting an inverse or Empty Trash.
// A worker may have moved the files before their history is updated.
static HISTORY_BUSY: AtomicBool = AtomicBool::new(false);

// An in-place upgrade must wait for a rename to finish, including
// restoring any folder permissions changed for the move.
static RENAMING: AtomicUsize = AtomicUsize::new(0);

/// The app needs to receive the result even if its last folder closed.
/// An error may still have to open an alert.
pub struct Renaming {
    _window: olo_kit::ExpectedWindow,
    folder: Option<(u64, u64)>,
    desktop: Option<desktop::NameEdit>,
    verified: bool,
}

impl Renaming {
    fn start(folder: Option<(u64, u64)>, desktop: Option<desktop::NameEdit>) -> Self {
        RENAMING.fetch_add(1, Ordering::AcqRel);
        Self { _window: olo_kit::expect_window(), folder, desktop, verified: false }
    }
}

impl Drop for Renaming {
    fn drop(&mut self) {
        if RENAMING.fetch_sub(1, Ordering::AcqRel) == 1 {
            olo_kit::upgrade_may_be_free();
        }
    }
}

/// One exact rename, bound to the entry the worker checked. The descriptors
/// stay here while the alert is open. No worker waits for a button.
pub struct LocalRename {
    old: PathBuf,
    new: PathBuf,
    previous: undo::Identity,
    current: String,
    typed: String,
    pending: fs::PendingRename,
}

struct FolderEdit {
    attempt: u64,
    expected: Option<(u64, u64)>,
}

type RetryName = Box<dyn FnOnce() + Send>;

enum RenameAction {
    Retry(RetryName),
    File { folder: Option<(u64, u64)>, desktop: Option<desktop::NameEdit>, offer: Box<LocalRename> },
    Undo(u64, Box<ops::RenameQuestion>),
}

struct RenameWarning {
    message: String,
    action: RenameAction,
    // The last folder can close between the two warnings.
    _window: olo_kit::ExpectedWindow,
}

/// An unanswered alert grants nothing. Once the person chooses Rename
/// Anyway, keep the app and the worker alive through the reply.
#[derive(Default)]
pub struct RenameAnswer {
    answered: bool,
    approval: Option<Renaming>,
}

// The callback runs before the alert closes. Wait until the view drops,
// after the kit has posted the surface close, before asking for another.
struct ShowingWarning(Mutex<RenameAnswer>);

impl Drop for ShowingWarning {
    fn drop(&mut self) {
        let answer = std::mem::take(self.0.get_mut().unwrap_or_else(|e| e.into_inner()));
        to_hub(ToHub::RenameWarningClosed(answer));
    }
}

// Agent Screens can inject pointer events even into a protected app alert.
// Only Tracker on the person's desktop may ask for this exception.
fn can_ask_rename() -> bool {
    !olo_folder_view::holder().hosted() && std::env::var_os("OLO_SCREEN").is_none()
}

fn rename_alert(message: &str, ask: bool) -> WindowHandle<olo_kit::widgets::Alert> {
    let open = ShowingWarning(Mutex::new(RenameAnswer::default()));
    let reply = move |choice| {
        let approval = (ask && choice == Some(0) && can_ask_rename()).then(|| Renaming::start(None, None));
        *open.0.lock().unwrap_or_else(|e| e.into_inner()) = RenameAnswer { answered: true, approval };
    };
    if !ask {
        return open_app_alert("Tracker", "warning", message, &["OK"], reply);
    }
    let alert = olo_kit::widgets::alert::open_protected_alert("Tracker", "warning", message, &["Rename Anyway", "Cancel"], reply);
    alert.update(|alert, cx| alert.hold(false, cx));
    alert
}

fn rename_risk(from: &Path, to: &Path, identity_uncertain: bool, destination_risk: bool) -> String {
    // A lossy replacement character can make two different names look
    // the same. Show invalid bytes and controls as visible escapes.
    let name = |path: &Path| {
        use std::fmt::Write;
        if fs::is_remote(path) {
            return olo_xdg::launcher::shown_name(&fs::leaf_name(path));
        }
        let mut shown = String::new();
        for part in path.file_name().unwrap_or_default().as_encoded_bytes().utf8_chunks() {
            shown.push_str(&olo_xdg::launcher::shown_name(part.valid()));
            for byte in part.invalid() {
                let _ = write!(shown, "\\x{byte:02X}");
            }
        }
        shown
    };
    let (from, to) = (name(from), name(to));
    if !identity_uncertain {
        olo_kit::tr!("Rename “{}” to “{}”? If another file gets that name first, Tracker could replace it.", from, to)
    } else if destination_risk {
        olo_kit::tr!("Rename “{}” to “{}”? Tracker can’t tell if this is the item you renamed. If another file gets that name first, Tracker could replace it.", from, to)
    } else {
        olo_kit::tr!("Rename “{}” to “{}”? Tracker can’t tell if this is the item you renamed.", from, to)
    }
}

#[cfg(test)]
mod rename_tests {
    use super::*;
    use olo_kit::lint;

    fn in_tracker(test: impl FnOnce(&Path, &std::sync::mpsc::Receiver<ToHub>)) {
        let dir = test_dir::new("rename-choice-");
        if lint::own_program_with(std::thread::current().name().unwrap(), |child| {
            child.env_clear().env("HOME", dir.path()).env("XDG_RUNTIME_DIR", dir.path()).env("TMPDIR", dir.path()).env("OLO_POOL_PORT", "0");
        })
        .is_some()
        {
            return;
        }
        let (sent, replies) = std::sync::mpsc::channel();
        let ended = lint::program_that_ends(move |app| {
            olo_folder_view::set_holder(holder::Tracker { hosted: false });
            olo_kit::message_handler(app, move |message, _| {
                if let Ok(msg) = message.downcast::<ToHub>() {
                    let _ = sent.send(*msg);
                }
            });
        });
        let hold = olo_kit::expect_window();
        test(dir.path(), &replies);
        drop(hold);
        ended.recv_timeout(Duration::from_secs(8)).unwrap();
    }

    #[test]
    fn the_rename_warning_only_accepts_a_click_on_rename_anyway() {
        in_tracker(|_, replies| {
            use std::os::unix::ffi::OsStrExt;
            let from = Path::new(std::ffi::OsStr::from_bytes(b"draft\nA\xff"));
            let message = rename_risk(from, Path::new("notes\rB"), false, true);
            for action in ["enter", "escape", "close", "Cancel", "Rename Anyway"] {
                let alert = rename_alert(&message, true);
                let buttons = lint::drawn(&alert, |cx| {
                    assert!(olo_kit::agent::tree(cx).nodes.is_empty());
                    let nodes = cx.agent_nodes();
                    let text: String = nodes.iter().filter_map(|n| n.name.as_ref().map(|s| s.as_str())).collect();
                    assert!(text.contains(r"draft\nA\xFF") && text.contains(r"notes\rB"), "{text}");
                    nodes.into_iter().filter(|n| n.role == "Button").collect::<Vec<_>>()
                });
                assert!(!HostedFolders::busy());
                match action {
                    "close" => alert.close(),
                    "enter" | "escape" => lint::drawn(&alert, move |cx| cx.headless_key(action)).recv_timeout(lint::HANG_GUARD).unwrap(),
                    name => {
                        let at = buttons.iter().find(|b| b.name.as_ref().is_some_and(|s| s.as_str() == name)).unwrap().bounds.center();
                        for down in [true, false] {
                            lint::drawn(&alert, move |cx| cx.headless_button(at, olo_kit::MouseButton::Left, down)).recv_timeout(lint::HANG_GUARD).unwrap();
                        }
                    }
                }
                let ToHub::RenameWarningClosed(answer) = replies.recv_timeout(Duration::from_secs(8)).unwrap() else { panic!("expected one answer") };
                assert_eq!(answer.approval.is_some(), action == "Rename Anyway", "{action}");
                assert_eq!(HostedFolders::busy(), action == "Rename Anyway");
                drop(answer);
                assert!(!HostedFolders::busy());
            }
        });
    }

    #[test]
    fn replacing_a_listed_item_before_the_worker_runs_does_not_rename_its_replacement() {
        use std::os::unix::fs::MetadataExt;

        in_tracker(|dir, replies| {
            let held = hosted_tests::hold_disk();
            let old = dir.join("Draft");
            std::fs::write(&old, "first").unwrap();
            let original = std::fs::symlink_metadata(&old).unwrap();
            let expected = Some((original.dev(), original.ino()));
            Hub::rename(Some(1), old.clone(), "Note".into(), Some(FolderEdit { attempt: 2, expected }), None, None);
            let release = held.recv_timeout(Duration::from_secs(8)).unwrap();
            std::fs::rename(&old, dir.join("Original")).unwrap();
            std::fs::write(&old, "replacement").unwrap();
            release.send(()).unwrap();
            assert!(matches!(replies.recv_timeout(Duration::from_secs(8)).unwrap(), ToHub::Renamed { result: Err(_), again: None, .. }));
            assert_eq!(std::fs::read_to_string(&old).unwrap(), "replacement");
            assert!(!dir.join("Note").exists());
        });
    }
}

/// The file operations running.
pub fn jobs() -> Vec<Arc<ops::Job>> {
    JOBS.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// Jobs that finish sooner than this never show the status window.
const STATUS_DELAY: Duration = Duration::from_millis(400);
/// Jobs that ran this long notify when they finish.
const NOTIFY_AFTER: Duration = Duration::from_secs(10);
/// A Find window's results are followed in at most this many folders.

/// [`NOTIFY_AFTER`]; debug builds take `OLO_TRACKER_NOTIFY_AFTER_MS`
/// (tests have no ten-second copies).
fn notify_after() -> Duration {
    #[cfg(debug_assertions)]
    if let Some(ms) = std::env::var("OLO_TRACKER_NOTIFY_AFTER_MS").ok().and_then(|v| v.parse().ok()) {
        return Duration::from_millis(ms);
    }
    NOTIFY_AFTER
}

// ---- the app's looper ---------------------------------------------------------

enum Win {
    Folder(WindowHandle<FolderWin>),
    Pane(olo_kit::Messenger<FolderMsg>),
    Desktop(WindowHandle<Desktop>),
    Info(WindowHandle<InfoWin>),
    Find(WindowHandle<FindWin>),
}

/// One of Tracker's windows: the app's number for it, its window, and
/// (a folder's) the folder it was opened on, until it says what it shows.
struct Shown {
    id: u64,
    win: Win,
    path: Option<PathBuf>,
}

impl Shown {
    fn is_open(&self) -> bool {
        match &self.win {
            Win::Folder(w) => w.is_open(),
            Win::Pane(to) => to.is_valid(),
            Win::Desktop(w) => w.is_open(),
            Win::Info(w) => w.is_open(),
            Win::Find(w) => w.is_open(),
        }
    }

    fn raise(&self) {
        match &self.win {
            Win::Folder(w) => olo_kit::raise(Some(w)),
            Win::Pane(_) => return,
            Win::Desktop(w) => olo_kit::raise(Some(w)),
            Win::Info(w) => olo_kit::raise(Some(w)),
            Win::Find(w) => olo_kit::raise(Some(w)),
        };
    }
}

/// Quick Look, open: the window whose selection it shows, the item, and
/// its own window.
struct Looking {
    source: u64,
    path: PathBuf,
    window: WindowHandle<QuickLook>,
}

struct UndoJob {
    change: undo::Change,
    origin: Option<u64>,
    desktop: Option<desktop::NameEdit>,
    // Present only while this job is stopped for a Rename answer.
    stop_request: Option<Arc<AtomicBool>>,
}

struct Hub {
    /// In opening order.
    windows: Vec<Shown>,
    next: u64,
    /// How new folder windows show their folder (Preferences ▸ Tracker).
    default_view: ViewMode,
    /// Running file operations, each with the window that started it.
    jobs: Vec<(Arc<ops::Job>, Option<u64>)>,
    next_job: u64,
    /// Edit ▸ Undo and Redo, for every window; and the jobs running whose
    /// outcome becomes a step (what to call it, and why it runs).
    history: undo::History<undo::Change>,
    recording: HashMap<u64, (String, undo::Purpose)>,
    /// The step each Undo's (or Redo's) job is taking back: what of it the
    /// job doesn't manage stays the next to try (`Change::left_after`).
    undoing: HashMap<u64, UndoJob>,
    status: Option<WindowHandle<StatusWin>>,
    /// Passwords to keep in Passwords once their job has worked, by job.
    keep_password: HashMap<u64, String>,
    go_to: Option<WindowHandle<goto::GoToWin>>,
    /// Long jobs say when they're done; Show opens where the items went.
    notes: Notifier,
    note_dirs: HashMap<NoteId, PathBuf>,
    /// Live updates for every folder shown (None if inotify is missing).
    watcher: Option<watch::Watcher>,
    /// What the watcher was last given.
    watched: BTreeSet<PathBuf>,
    look: Option<Looking>,
    preview_generation: u64,
    /// Requests to show things, so an older one read late never takes a
    /// folder's selection from a newer one.
    reveals: Reveals,
    /// Each request to show things with parts still to come
    /// ([`Hub::reveal_all`]).
    revealing: HashMap<u64, Revealing>,
    // An alert over an alert loses the desktop that had the keyboard.
    rename_warnings: VecDeque<RenameWarning>,
    retry_names: Vec<RetryName>,
    rename_alert: Option<WindowHandle<olo_kit::widgets::Alert>>,
}

/// A request to show things with parts still to come, each shown as an
/// act ([`Hub::show`]).
#[derive(Default)]
struct Revealing {
    /// Each part's act not shown yet, in the order the parts come: made
    /// as it was asked, so a program's acts are in the order of its
    /// requests, and a newer request's act, once raised, leaves an older
    /// one read late unraised (app_server's raise_group.rs).
    acts: VecDeque<RaiseGroup>,
    /// The window each folder of it was shown in: a later part stacks
    /// that window again, never another of the folder.
    windows: HashMap<PathBuf, u64>,
    /// What isn't there, as its parts said: each later part's alerts open
    /// over those still open.
    alerts: AlertChain,
    /// Parts come while its alerts asked for before were still opening,
    /// in the order they came: each shown once they have (its alerts go
    /// over them, and its act holds them), [`Hub::show_queued`].
    queued: VecDeque<(Shows, bool)>,
    /// A [`ToHub::ShowQueued`] is on its way.
    waiting: bool,
}

/// Requests to show things (`--reveal`, a folder's Show), numbered as
/// they are asked. Each is read on a worker, so an older one can be read
/// after a newer one was shown: it is shown, but not in the folders the
/// newer one has selected in.
#[derive(Debug, Default)]
struct Reveals {
    asked: u64,
    /// Requests asked and not wholly shown yet.
    out: BTreeSet<u64>,
    /// Each folder's newest request that selected in it, while an older
    /// one is out.
    shown: HashMap<PathBuf, u64>,
}

impl Reveals {
    /// A new request's number.
    fn ask(&mut self) -> u64 {
        self.asked += 1;
        self.out.insert(self.asked);
        self.asked
    }

    /// What may be shown of a part of request `asked` (its last, `done`):
    /// its files in folders where no newer request has selected, every
    /// folder it asked for itself, and every path it couldn't show, so a
    /// newer request takes nothing else from it. (A folder opened or
    /// brought forward keeps its selection, so a request for the folder
    /// alone takes no older request's files from it.)
    fn take(&mut self, asked: u64, mut shows: Shows, done: bool) -> Shows {
        shows.folders.retain(|(folder, files)| {
            if files.is_empty() {
                return true;
            }
            let newer = self.shown.get(folder).is_some_and(|&shown| shown > asked);
            if !newer {
                self.shown.insert(folder.clone(), asked);
            }
            !newer
        });
        // Nor is such a folder stacked with the rest, an earlier part's
        // too: a newer request may have selected there since it was shown.
        shows.act.retain(|(folder, named)| *named || !self.shown.get(folder).is_some_and(|&shown| shown > asked));
        if done {
            self.out.remove(&asked);
        }
        // (A folder's number is kept only while an older request could
        // still come.)
        match self.out.first() {
            Some(&oldest) => self.shown.retain(|_, shown| *shown > oldest),
            None => self.shown.clear(),
        }
        shows
    }
}

/// What one request to show things comes to (`--reveal`, a folder's
/// Show): each folder to open with the files of it to select together,
/// in the order asked.
#[derive(Debug, Default, PartialEq)]
pub struct Shows {
    /// A folder and its files to select (none: the folder was asked for,
    /// or it is a host's path that couldn't be asked about, Rex not
    /// running or the host gone, whose window opens and says why).
    folders: Vec<(PathBuf, Vec<PathBuf>)>,
    /// Paths with nothing there, as the person reads them.
    nothing: Vec<String>,
    /// Connection names for the first listing only.
    via: HashMap<PathBuf, String>,
    changed_host: bool,
    needs_armada: bool,
    /// Every folder of the request read so far, in its order, and
    /// whether it was asked for itself (no file of it was): those of
    /// `folders`, and an earlier part's, whose windows this part's act
    /// stacks again with the rest.
    act: Vec<(PathBuf, bool)>,
}

/// One thing asked to be shown, as it was read.
#[derive(Clone, Debug, PartialEq)]
enum Found {
    Folder(PathBuf),
    File { folder: PathBuf, file: PathBuf },
    Via { folder: PathBuf, file: Option<PathBuf>, source: String },
    ChangedHost,
    NeedsArmada,
    Unreachable(PathBuf),
    Nothing(String),
}

impl Shows {
    /// What was found, each folder once with all its files.
    fn of(found: impl IntoIterator<Item = Found>) -> Shows {
        let mut shows = Shows::default();
        let (mut at, mut seen) = (HashMap::new(), HashSet::new());
        for found in found {
            let (folder, file, via) = match found {
                // (A host's path that couldn't be asked about, in its place
                // among the folders: its window comes up where the request
                // names it.)
                Found::Folder(folder) | Found::Unreachable(folder) => (folder, None, None),
                Found::File { folder, file } => (folder, Some(file), None),
                Found::Via { folder, file, source } => (folder, file, Some(source)),
                Found::NeedsArmada => {
                    shows.needs_armada = true;
                    continue;
                }
                Found::ChangedHost => {
                    shows.changed_host = true;
                    continue;
                }
                Found::Nothing(said) => {
                    shows.nothing.push(said);
                    continue;
                }
            };
            let i = match at.get(&folder) {
                Some(_) if shows.via.get(&folder) != via.as_ref() => {
                    // An entry from another connection cannot ride along
                    // with this folder's already requested selection.
                    shows.changed_host = true;
                    continue;
                }
                Some(&i) => i,
                None => {
                    if let Some(host) = via {
                        shows.via.insert(folder.clone(), host);
                    }
                    at.insert(folder.clone(), shows.folders.len());
                    shows.folders.push((folder, Vec::new()));
                    shows.folders.len() - 1
                }
            };
            // (Asked twice, or through a link to its folder: one row is
            // selected, so one path is asked of the window.)
            if let Some(file) = file
                && seen.insert(file.clone())
            {
                shows.folders[i].1.push(file);
            }
        }
        shows
    }

    /// The folders of what was found, in its order, each once, and
    /// whether it was asked for itself: each part's act (`Shows::act`).
    fn act_of<'a>(found: impl IntoIterator<Item = &'a Found>) -> Vec<(PathBuf, bool)> {
        let (mut act, mut at): (Vec<(PathBuf, bool)>, HashMap<&PathBuf, usize>) = (Vec::new(), HashMap::new());
        for found in found {
            let (folder, named) = match found {
                Found::Folder(folder) | Found::Unreachable(folder) => (folder, true),
                Found::File { folder, .. } => (folder, false),
                Found::Via { folder, file, .. } => (folder, file.is_none()),
                Found::Nothing(_) | Found::ChangedHost | Found::NeedsArmada => continue,
            };
            match at.get(folder) {
                Some(&i) => act[i].1 &= named,
                None => {
                    at.insert(folder, act.len());
                    act.push((folder.clone(), named));
                }
            }
        }
        act
    }
}

/// What `path` is: a folder to open, or a file to select in its folder
/// (a folder too, `in_parent`). Reads the disk, or asks its Rex host:
/// call it from a worker.
fn found(path: &Path, in_parent: bool) -> Found {
    if let Some(rp) = fs::rex_path(path) {
        if rp.scheme == fs::RemoteScheme::Armada {
            return Found::NeedsArmada;
        }
        if let Some(local) = rp.local_path() {
            return found(&local, in_parent);
        }
        let answer = rex::stat(&rp);
        if let Some(name) = olo_kit_base::tracker::reveal_name(&rp.host) {
            // Never retry this reveal as a new, unguarded folder lookup.
            let Ok(st) = answer else { return Found::ChangedHost };
            if st.host != rp.host {
                return Found::ChangedHost;
            }
            let path = fs::RexPath::new(name, &st.resolved);
            if !st.exists {
                return Found::Nothing(path.to_uri());
            }
            let parent = path.parent().filter(|_| in_parent || !st.entry.as_ref().is_some_and(|e| e.is_dir));
            let (folder, file) = match parent {
                Some(parent) => (parent.to_path_buf(), Some(path.to_path_buf())),
                None => (path.to_path_buf(), None),
            };
            return Found::Via { folder, file, source: rp.host };
        }
        return match answer {
            Ok(st) if st.exists => {
                let canon = fs::RexPath::new(&st.host, &st.resolved);
                let is_dir = st.entry.as_ref().is_some_and(|e| e.is_dir);
                match canon.parent() {
                    Some(parent) if !is_dir || in_parent => Found::File { folder: parent.to_path_buf(), file: canon.to_path_buf() },
                    _ => Found::Folder(canon.to_path_buf()),
                }
            }
            Ok(st) => Found::Nothing(fs::RexPath::new(&st.host, &st.resolved).to_uri()),
            // (Rex isn't running or the host is disconnected: its folder's
            // window shows the live status and the error.)
            Err(_) => Found::Unreachable(rp.to_path_buf()),
        };
    }
    // A dangling link is still a selectable entry. A file that
    // vanished after a notification went out has no row to select.
    let is_dir = match std::fs::symlink_metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Found::Nothing(fs::display_path(path)),
        Ok(meta) if meta.is_symlink() => !in_parent && path.is_dir(),
        Ok(meta) => meta.is_dir(),
        Err(_) => false,
    };
    let canonical = |p: &Path| p.canonicalize().unwrap_or_else(|_| p.to_owned());
    match (path.parent(), path.file_name()) {
        (Some(dir), Some(name)) if in_parent || !is_dir => {
            let folder = canonical(dir);
            let file = folder.join(name);
            Found::File { folder, file }
        }
        _ => Found::Folder(canonical(path)),
    }
}

/// A request's paths by when they can be shown, as places in the
/// request: this computer's at once, then each Rex host's (not this
/// computer's by Rex) as it answers, in the order the hosts first come.
fn parts(paths: &[PathBuf]) -> Vec<Vec<usize>> {
    let mut here = Vec::new();
    let mut hosts: Vec<(fs::RexPath, Vec<usize>)> = Vec::new();
    for (i, path) in paths.iter().enumerate() {
        match fs::rex_path(path).filter(|rp| rp.local_path().is_none()) {
            Some(rp) => match hosts.iter_mut().find(|(host, _)| host.same_host(&rp)) {
                Some((_, part)) => part.push(i),
                None => hosts.push((rp, vec![i])),
            },
            None => here.push(i),
        }
    }
    std::iter::once(here).chain(hosts.into_iter().map(|(_, part)| part)).filter(|part| !part.is_empty()).collect()
}

/// What an upgraded Tracker needs to reopen its windows as they were.
/// The desktop comes back from `--desktop`.
#[derive(serde::Serialize, serde::Deserialize)]
struct Saved {
    hidden: bool,
    folders: Vec<SavedFolder>,
    find: usize,
    #[serde(default)]
    desktop_selected: Vec<PathBuf>,
    /// A Tracker that shows the desktop keeps that role across an
    /// upgrade, even when `--desktop` reached it as a forwarded launch
    /// (its original arguments may say only `--file-manager`).
    #[serde(default)]
    desktop: bool,
}

/// What one window keeps for an upgrade (`View::save_state`).
#[derive(serde::Serialize, serde::Deserialize)]
pub enum SavedWindow {
    Folder(SavedFolder),
    Find,
    /// The desktop: what's selected on it.
    Desktop(Vec<PathBuf>),
}

/// Something couldn't be done: said as that, with a failure's icon (it
/// wore the blue "i" that news wears: QA 004).
fn error(message: String) {
    let _ = open_app_alert("Tracker", "warning", &message, &["OK"], |_| {});
}

impl Hub {
    fn new(settings: olo_protocol::TrackerSettings, watcher: Option<watch::Watcher>, notes: Notifier) -> Self {
        shared().show_navigator.store(settings.show_navigator, Ordering::Relaxed);
        columns::follow_settings(&settings);
        Self {
            windows: Vec::new(),
            next: 0,
            default_view: settings.default_view,
            jobs: Vec::new(),
            next_job: 1,
            history: undo::History::default(),
            recording: HashMap::new(),
            undoing: HashMap::new(),
            status: None,
            go_to: None,
            keep_password: HashMap::new(),
            notes,
            note_dirs: HashMap::new(),
            watcher,
            watched: BTreeSet::new(),
            look: None,
            preview_generation: 0,
            reveals: Reveals::default(),
            revealing: HashMap::new(),
            rename_warnings: VecDeque::new(),
            retry_names: Vec::new(),
            rename_alert: None,
        }
    }

    fn shown(&self, id: u64) -> Option<&Shown> {
        self.windows.iter().find(|s| s.id == id)
    }

    fn folder(&self, id: u64) -> Option<&WindowHandle<FolderWin>> {
        match self.shown(id).map(|s| &s.win) {
            Some(Win::Folder(f)) => Some(f),
            _ => None,
        }
    }

    fn folder_messages(&self, id: u64) -> Option<olo_kit::Messenger<FolderMsg>> {
        match &self.shown(id)?.win {
            Win::Pane(to) => Some(to.clone()),
            Win::Folder(window) => Some(window.messenger()),
            _ => None,
        }
    }

    fn desktop(&self) -> Option<&WindowHandle<Desktop>> {
        self.windows.iter().find_map(|s| match &s.win {
            Win::Desktop(d) => Some(d),
            _ => None,
        })
    }

    fn forget_desktop_rename(&self, edit: Option<desktop::NameEdit>) {
        if let Some(edit) = edit
            && let Some(d) = self.desktop()
        {
            d.messenger().send(DesktopMsg::ForgetRename(edit));
        }
    }

    fn take_id(&mut self) -> u64 {
        self.next += 1;
        self.next
    }

    /// The desktop (its window), unless this Tracker has it already: as it
    /// starts with `--desktop`, or told so by the session's Tracker when
    /// another, started by D-Bus as the file manager (`--file-manager`),
    /// was running first.
    fn open_desktop(&mut self, selected: Vec<PathBuf>) {
        if self.desktop().is_some() {
            return;
        }
        // The file manager can receive its first desktop by forwarding.
        static WATCH: std::sync::Once = std::sync::Once::new();
        WATCH.call_once(|| olo_kit::theme::on_free_areas_changed(|| to_hub(ToHub::FreeAreas)));
        olo_kit::stay_resident();
        SHOWS_DESKTOP.store(true, Ordering::Release);
        let id = self.take_id();
        let window = olo_kit::open_window(desktop::options(), move |cx| Desktop::new(id, selected, cx));
        let desktop = window.messenger();
        self.windows.push(Shown { id, win: Win::Desktop(window), path: None });
        self.sync_watches();
        let read = move || {
            desktop.send(desktop::first_listing());
        };
        if let Some(watcher) = &self.watcher {
            watcher.after_set(read);
        } else {
            olo_kit::pool::run(read).detach();
        }
    }

    fn open_folder(path: PathBuf, from: Option<PathBuf>, token: Option<String>) {
        let path = match fs::rex_path(&path) {
            Some(rp) if rp.scheme == fs::RemoteScheme::Armada => return error(olo_folder_view::remote::armada_address_error().to_owned()),
            Some(rp) => rp.local_path().unwrap_or_else(|| rp.to_path_buf()),
            None => path,
        };
        if fs::is_remote(&path) {
            return to_hub(ToHub::FolderReady { path, from, token });
        }
        olo_kit::app_kit::pool::run(move || {
            #[cfg(test)]
            hosted_tests::before_disk();
            Self::local_folder(path, from, token);
        })
        .detach();
    }

    /// Resolve links on the worker before matching open windows.
    fn local_folder(path: PathBuf, from: Option<PathBuf>, token: Option<String>) {
        let path = path.canonicalize().unwrap_or(path);
        to_hub(ToHub::FolderReady { path: path.clone(), from, token });
        olo_folder_view::visited(&path);
    }

    fn open_resolved_folder(&mut self, path: PathBuf, token: Option<String>) -> u64 {
        if let Some(id) = self.folder_window(&path) {
            if let Some(f) = self.folder(id) {
                f.messenger().send(FolderMsg::Activate(token));
            }
            return id;
        }
        self.new_folder_window(path, self.default_view, (560, 380), None, None, |_| {})
    }

    /// `path`'s window as a place in `act`: one open where a new one
    /// would open ([`Hub::folder_window`]) is added to it (the act brings
    /// it up, from behind another window, minimized or a tab at the back,
    /// with no raise of its own), else a new one opens in it.
    fn reveal_folder(&mut self, path: PathBuf, act: &mut RaiseGroup, source: Option<(String, Vec<PathBuf>)>) -> u64 {
        // (Past the act's last place: brought forward as without one.)
        if act.is_full() && source.is_none() {
            return self.open_resolved_folder(path, None);
        }
        if let Some(id) = self.folder_window(&path)
            && let Some(f) = self.folder(id)
        {
            act.add(f);
            if let Some((host, files)) = source {
                f.messenger().send(FolderMsg::RevealFrom { folder: path, host, files });
            }
            return id;
        }
        self.new_folder_window(path, self.default_view, (560, 380), (!act.is_full()).then_some(act), source, |_| {})
    }

    /// A new folder window, at the next place of `act` if given.
    fn new_folder_window(
        &mut self,
        path: PathBuf,
        view: ViewMode,
        (w, h): (u32, u32),
        act: Option<&mut RaiseGroup>,
        source: Option<(String, Vec<PathBuf>)>,
        setup: impl FnOnce(&mut FolderWin) + Send + 'static,
    ) -> u64 {
        let id = self.take_id();
        let (hidden, opened) = (hidden(), path.clone());
        let mut options = WindowOptions::new(fs::display_name(&path), w as f32, h as f32).min_size(240.0, 160.0);
        if let Some(act) = act {
            options = options.raised_with(act);
        }
        let window = olo_kit::open_window(options, move |cx| {
            let mut f = FolderWin::new_for_reveal(id, opened, view, hidden, source, cx);
            // (Its size as it's opened: what it keeps for an upgrade
            // before it has drawn and found out.)
            f.size = (w, h);
            setup(&mut f);
            f
        });
        self.windows.push(Shown { id, win: Win::Folder(window), path: Some(path) });
        self.sync_watches();
        id
    }

    /// `path`'s window, if there is one on the workspace where a new
    /// window of it would open: Tracker's own, if it has one, else the
    /// one shown.
    fn folder_window(&mut self, path: &Path) -> Option<u64> {
        self.windows.retain(|s| s.is_open());
        let own = *OWN_WORKSPACE.lock().unwrap_or_else(|e| e.into_inner());
        let there = |surface| match own {
            Some(workspace) => workspaces::on_workspace_surface(surface, workspace),
            None => workspaces::here_surface(surface),
        };
        // One known to be there; else one whose workspace isn't known yet
        // (just opened and not placed, it goes where a new one would).
        let mut unknown = None;
        for s in self.windows.iter().filter(|s| matches!(s.win, Win::Folder(_))) {
            let info = info_of(s.id);
            if info.as_ref().map(|i| i.path.as_path()).or(s.path.as_deref()) != Some(path) {
                continue;
            }
            match info.and_then(|i| i.surface).and_then(there) {
                Some(true) => return Some(s.id),
                Some(false) => {}
                None => {
                    unknown.get_or_insert(s.id);
                }
            }
        }
        unknown
    }

    /// Show `path`: a folder opens; anything else is selected in its
    /// folder's window (a folder too, `in_parent`). `rex://local/…` is
    /// this desktop's.
    fn reveal(&mut self, path: &Path, in_parent: bool) {
        self.reveal_all(vec![path.to_owned()], in_parent);
    }

    /// Shows each of `paths` as [`Hub::reveal`] does, the files of one
    /// folder together: its window opens once with every one of them
    /// selected, the first of them in the folder's order scrolled into
    /// view. (Each revealed alone replaced the selection, so "show these
    /// three files" left the last one selected.) Files of different
    /// folders get a window and a selection each. The paths are read on a
    /// worker, this computer's first and shown at once, then those on Rex
    /// hosts, whose answers can take long. A request read after a newer
    /// one leaves the folders the newer one selected in as they are
    /// ([`Reveals`]). Each part's windows come up as one act
    /// (`RaiseGroup`): every folder read so far, in the request's order,
    /// whichever of them were open, the first in front with the keyboard
    /// and each other directly under the one before it. So a host's
    /// folder that answers late slides in under the first folder, and the
    /// windows end in the request's order however slow a host is.
    fn reveal_all(&mut self, paths: Vec<PathBuf>, in_parent: bool) {
        if paths.is_empty() {
            return;
        }
        let asked = self.reveals.ask();
        // (Sorted here, which reads nothing, so that each part's act is
        // made now, before any later request's: app_server leaves an
        // older act read late unraised once a newer one has come up.)
        let parts = parts(&paths);
        self.revealing.insert(asked, Revealing { acts: parts.iter().map(|_| RaiseGroup::new()).collect(), ..Revealing::default() });
        std::thread::spawn(move || {
            let mut read: Vec<Option<Found>> = vec![None; paths.len()];
            let last = parts.len();
            for (n, part) in parts.into_iter().enumerate() {
                for &i in &part {
                    read[i] = Some(found(&paths[i], in_parent));
                }
                let mut shows = Shows::of(part.iter().filter_map(|&i| read[i].clone()));
                shows.act = Shows::act_of(read.iter().flatten());
                to_hub(ToHub::Show(asked, shows, n + 1 == last));
            }
        });
    }

    /// Shows a part of request `asked` (its last, `done`) as [`Hub::show_now`]
    /// does, once the request's alerts asked for before have opened and
    /// the parts that came before it are shown: held till then. (Its act
    /// takes the alerts open as it is shown, and its own go over them.)
    fn show(&mut self, asked: u64, shows: Shows, done: bool) {
        let request = self.revealing.entry(asked).or_default();
        if request.queued.is_empty() && request.alerts.is_idle() {
            return self.show_now(asked, shows, done);
        }
        request.queued.push_back((shows, done));
        Self::wait_for_alerts(asked, request);
    }

    /// Asks to hear when request `asked`'s alerts have opened, once.
    fn wait_for_alerts(asked: u64, request: &mut Revealing) {
        if !std::mem::replace(&mut request.waiting, true) {
            request.alerts.when_idle(move || to_hub(ToHub::ShowQueued(asked)));
        }
    }

    /// Request `asked`'s parts held for its alerts ([`Hub::show`]), shown
    /// in the order they came, each once the alerts of the one before
    /// have opened.
    fn show_queued(&mut self, asked: u64) {
        loop {
            let Some(request) = self.revealing.get_mut(&asked) else { return };
            request.waiting = false;
            if request.queued.is_empty() {
                return;
            }
            if !request.alerts.is_idle() {
                return Self::wait_for_alerts(asked, request);
            }
            let Some((shows, done)) = request.queued.pop_front() else { return };
            self.show_now(asked, shows, done);
        }
    }

    /// Shows a part of request `asked` (its last, `done`), but not in a
    /// folder a newer request has selected in, as that part's act: in
    /// front what isn't there, this part's newest, then the request's
    /// alerts still open, then its folders read so far, in its order.
    /// The alerts open go over the request's first folder from then on
    /// (OK hands the keyboard to it, and they close with it), unless a
    /// newer request has been asked meanwhile.
    fn show_now(&mut self, asked: u64, shows: Shows, done: bool) {
        let mut shows = self.reveals.take(asked, shows, done);
        let mut alerts: Vec<AppAlert> = shows.nothing.iter().map(|shown| AppAlert::new("Tracker", "warning", &olo_kit::tr!("There’s nothing at {}.", shown), &["OK"], |_| {})).collect();
        if shows.needs_armada {
            alerts.push(AppAlert::new("Tracker", "warning", olo_folder_view::remote::armada_address_error(), &["OK"], |_| {}));
        }
        if shows.changed_host {
            alerts.push(AppAlert::new("Tracker", "warning", olo_kit::words::tr("The host or its connection changed. Choose the host again."), &["OK"], |_| {}));
        }
        // The View setting may have changed while Rex was answering.
        // Select the visible files together and say why the others have no row.
        if !hidden() {
            for (folder, files) in &mut shows.folders {
                if !fs::is_remote(folder) {
                    continue;
                }
                files.retain(|path| {
                    let Some(file) = fs::rex_path(path).filter(|file| file.file_name().starts_with('.')) else { return true };
                    let message = olo_kit::tr!("“{}” is hidden. Turn on View ▸ Show Hidden Files.", file.file_name());
                    alerts.push(AppAlert::new("Tracker", "warning", &message, &["OK"], |_| {}));
                    false
                });
            }
        }
        let mut request = self.revealing.remove(&asked).unwrap_or_default();
        let mut act = request.acts.pop_front().unwrap_or_default();
        let visited: Vec<PathBuf> = shows.folders.iter().map(|(folder, _)| folder.clone()).filter(|folder| !fs::is_remote(folder)).collect();
        // The act's folders in the request's order: this part's, to open
        // or bring forward, and an earlier part's, whose window is stacked
        // again. (Each of this part's is in the request's list: any that
        // weren't would still open, after them.)
        let part: Vec<PathBuf> = shows.folders.iter().map(|(folder, _)| folder.clone()).collect();
        let mut new: HashMap<PathBuf, Vec<PathBuf>> = shows.folders.into_iter().collect();
        let mut order: Vec<PathBuf> = shows.act.into_iter().map(|(folder, _)| folder).collect();
        let listed: HashSet<PathBuf> = order.iter().cloned().collect();
        order.extend(part.into_iter().filter(|folder| !listed.contains(folder)));
        enum Slot {
            Open(PathBuf, Vec<PathBuf>),
            Again(u64),
        }
        let slots: Vec<Slot> = order
            .into_iter()
            .filter_map(|folder| match new.remove(&folder) {
                Some(files) => Some(Slot::Open(folder, files)),
                // An earlier part's: the window it was shown in, if it is
                // still open and shows the folder. Not selected in again
                // (the person may have chosen another file there since),
                // and neither opened again once closed nor another of the
                // folder taken in its place.
                None => request.windows.get(&folder).copied().filter(|&id| self.shows_folder(id, &folder)).map(Slot::Again),
            })
            .collect();
        if slots.is_empty() {
            // With no folder of their own the alerts open over the
            // active window. A newer request can have raised it since
            // we started reading. Give the alerts a fresh group then
            // so only the front one takes the keyboard.
            if self.reveals.asked > asked && !alerts.is_empty() {
                act = RaiseGroup::new();
            }
            let alerts = alerts.into_iter().map(|alert| alert.at(act.place())).collect();
            request.alerts.open(None::<&WindowHandle<FolderWin>>, alerts);
        } else {
            // In front: this part's alerts (their places now, their
            // windows once the window they go over is open), then the
            // request's still open, newest first, then the folders.
            let alerts: Vec<AppAlert> = alerts.into_iter().map(|alert| alert.at(act.place())).collect();
            let open = request.alerts.reserve(&mut act);
            let mut first = None;
            for slot in slots {
                match slot {
                    Slot::Open(folder, mut files) => {
                        let source = shows.via.remove(&folder).map(|via| (via, std::mem::take(&mut files)));
                        let id = self.reveal_folder(folder.clone(), &mut act, source);
                        request.windows.insert(folder, id);
                        first.get_or_insert(id);
                        if !files.is_empty()
                            && let Some(f) = self.folder(id)
                        {
                            f.messenger().send(FolderMsg::Select(files));
                        }
                    }
                    Slot::Again(id) if !act.is_full() => {
                        if let Some(f) = self.folder(id) {
                            act.add(f);
                            first.get_or_insert(id);
                        }
                    }
                    Slot::Again(_) => {}
                }
            }
            // The alerts open over the act's first folder from now on,
            // with the act. (Not once a newer request is asked: what it
            // shows may be the person's front window by now, and the
            // older alerts stay over the folder they were over.)
            let first = first.and_then(|id| self.folder(id)).cloned();
            let newer = self.reveals.asked > asked;
            open.add_over(first.as_ref().filter(|_| !newer));
            // (Over the request's front alert still open, else over the
            // act's first folder: OK hands the keyboard down to it.)
            request.alerts.open(first.as_ref(), alerts);
        }
        // (Every window of the act named: app_server raises it once each
        // has drawn.)
        drop(act);
        if !done || !request.queued.is_empty() {
            self.revealing.insert(asked, request);
        }
        // Recent folders now, for the Go menu and the file panels: once
        // shown and off the looper, so a slow disk under the settings
        // never holds a window back.
        if !visited.is_empty() {
            std::thread::spawn(move || visited.iter().for_each(|folder| olo_folder_view::visited(folder)));
        }
    }

    /// Whether window `id` is a folder window still open, showing
    /// `folder`.
    fn shows_folder(&self, id: u64, folder: &Path) -> bool {
        self.windows.iter().any(|s| s.id == id && matches!(s.win, Win::Folder(_)) && s.is_open() && info_of(id).map(|i| i.path).or_else(|| s.path.clone()).as_deref() == Some(folder))
    }

    fn open_info(&mut self, e: Entry) {
        let title = olo_kit::tr!("{} Info", e.name);
        let id = self.take_id();
        let window = olo_kit::open_window(WindowOptions::new(title, 360.0, 80.0).min_size(300.0, 80.0).fits_content().floating(), move |cx| InfoWin::new(id, e, cx));
        self.windows.push(Shown { id, win: Win::Info(window), path: None });
    }

    fn open_find(&mut self) {
        let id = self.take_id();
        let window = olo_kit::open_window(WindowOptions::new("Find", 680.0, 420.0).min_size(440.0, 260.0), move |cx| {
            FindWin::new(id, Arc::new(olo_folder_view::find::Local), serde_json::to_string(&SavedWindow::Find).ok(), cx)
        });
        self.windows.push(Shown { id, win: Win::Find(window), path: None });
    }

    /// Go to File or Folder, from the window whose folder is `base` (a
    /// relative path is from there): the one open brought forward, else
    /// a new one.
    fn open_go_to(&mut self, base: PathBuf) {
        if let Some(w) = self.go_to.as_ref().filter(|w| w.is_open()) {
            olo_kit::raise(Some(w));
            return;
        }
        self.go_to = Some(goto::open(base));
    }

    fn reload_all(&mut self) {
        self.reload_selecting(None, Vec::new(), None);
    }

    fn reload_selecting(&mut self, origin: Option<u64>, mut returned: Vec<(PathBuf, folder::PutBackIdentity)>, mut desktop: Option<desktop::RenameSelection>) {
        let hidden = hidden();
        for s in &self.windows {
            // Keep Undo's request and the listing it belongs to on one
            // window turn. Another refresh or a click can follow at once.
            let message = if origin == Some(s.id) && !returned.is_empty() { FolderMsg::ReloadPutBack { hidden, items: std::mem::take(&mut returned) } } else { FolderMsg::Reload(hidden) };
            let _ = match &s.win {
                Win::Folder(f) => f.messenger().send(message),
                Win::Pane(to) => to.send(message),
                Win::Desktop(d) => d.messenger().send(DesktopMsg::Reload(desktop.take())),
                _ => false,
            };
        }
    }

    /// Lay out the icons again when Deskbar or another panel moves.
    fn desktop_refresh(&self) {
        for s in &self.windows {
            if let Win::Desktop(d) = &s.win {
                d.messenger().send(DesktopMsg::Refresh);
            }
        }
    }

    /// The windows that show folders say what they show again (Undo's
    /// name, the places, marks, a thumbnail).
    fn refresh(&self) {
        for s in &self.windows {
            let _ = match &s.win {
                Win::Folder(f) => f.messenger().send(FolderMsg::Refresh),
                Win::Pane(to) => to.send(FolderMsg::Refresh),
                Win::Desktop(d) => d.messenger().send(DesktopMsg::Refresh),
                _ => false,
            };
        }
    }

    fn restore(&mut self, saved: Saved) {
        shared().hidden.store(saved.hidden, Ordering::Relaxed);
        if let Some(d) = self.desktop() {
            d.messenger().send(DesktopMsg::Select(saved.desktop_selected));
        }
        for f in saved.folders {
            let root = f.root_path();
            if !fs::is_remote(&root) && !root.is_dir() {
                continue;
            }
            let location = f.location_path();
            let selected = f.selected_paths();
            let sort = f.own_sort.then_some(f.sort);
            self.new_folder_window(root, f.view, f.size, None, None, move |w| {
                if sort.is_some() {
                    w.sort = sort;
                }
                w.restore_columns(location.as_deref(), &selected);
            });
        }
        for _ in 0..saved.find {
            self.open_find();
        }
    }

    fn handle_args(&mut self, args: &[String]) {
        // Never open operands from a Trash request on the ordinary launch socket.
        if requests_trash(args) {
            return;
        }
        let mut opened = false;
        let mut local = Vec::new();
        // What one request asks to show, shown together once it is read.
        let mut reveals: Vec<PathBuf> = Vec::new();
        let mut left = args.iter();
        while let Some(a) = left.next() {
            match a.as_str() {
                "--find" => {
                    self.open_find();
                    opened = true;
                }
                // Any app's Open in Tracker (`olo_kit_base::tracker`).
                "--reveal" => {
                    if let Some(p) = left.next() {
                        reveals.push(PathBuf::from(p));
                    }
                    opened = true;
                }
                // (A Tracker D-Bus started as the file manager, then
                // the session's: the desktop is this one's to show.)
                "--desktop" => self.open_desktop(Vec::new()),
                FILE_MANAGER_ARG => {}
                // Another window, always (not one brought forward): home.
                "--new-window" => {
                    self.new_folder_window(fs::home(), self.default_view, (560, 380), None, None, |_| {});
                    opened = true;
                }
                p => {
                    let path = PathBuf::from(p);
                    if fs::is_remote(&path) {
                        reveals.push(path);
                    } else {
                        local.push(path);
                    }
                    opened = true;
                }
            }
        }
        if !local.is_empty() {
            // Keep launch order without waiting for a mount on the hub.
            olo_kit::app_kit::pool::run(move || {
                for path in local {
                    #[cfg(test)]
                    hosted_tests::before_disk();
                    let Some(entry) = fs::entry(&path) else { continue };
                    if entry.is_dir {
                        Self::local_folder(path, None, None);
                    } else {
                        fs::open(&entry);
                    }
                }
            })
            .detach();
        }
        self.reveal_all(reveals, false);
        if !opened && !args.iter().any(|a| a == "--desktop" || a == FILE_MANAGER_ARG) {
            Self::open_folder(fs::home(), None, None);
        }
    }

    /// A local path can be on a slow mount. The worker also checks
    /// whether a .desktop file needs a label change or a file rename.
    fn rename(win: Option<u64>, old: PathBuf, name: String, edit: Option<FolderEdit>, desktop: Option<desktop::NameEdit>, edits_label: Option<bool>) {
        let current = fs::leaf_name(&old);
        let typed = if name == current { name.as_str() } else { name.trim() };
        let launcher = launchers::may_be(&old);
        if typed.is_empty() || (!launcher && typed == current) {
            return;
        }
        let typed = typed.to_owned();
        let expected = desktop.as_deref().copied().or_else(|| edit.as_ref().and_then(|e| e.expected)).filter(|(_, ino)| *ino != 0);
        let attempt = edit.map(|e| e.attempt);
        let request = (!fs::is_remote(&old)).then(|| Renaming::start(win.zip(attempt), desktop));
        std::thread::spawn(move || {
            let Some(request) = request else {
                let (result, again) = match rex::edit_name(&old, &typed) {
                    Ok(new) => (Ok(new), None),
                    Err(rex::NameError::Refused(why)) => (Err(why.to_owned()), Some(name)),
                    Err(rex::NameError::Unconfirmed(why)) => (Err(why), None),
                };
                to_hub(ToHub::RemoteRenamed { win, attempt, old, again, result });
                return;
            };
            #[cfg(test)]
            hosted_tests::before_disk();
            let current = olo_xdg::launcher::shown_name(&current);
            let previous = if let Some(id) = expected {
                use std::os::unix::fs::MetadataExt;
                match std::fs::symlink_metadata(&old) {
                    Ok(meta) if (meta.dev(), meta.ino()) == id => undo::Identity::local(&meta),
                    Ok(_) => {
                        let e = std::io::Error::other("The item or its folder changed. Try renaming it again.");
                        Self::name_result(request, old, undo::Identity::Unverified, current, None, Err(e));
                        return;
                    }
                    Err(e) => {
                        Self::name_result(request, old, undo::Identity::Unverified, current, None, Err(e));
                        return;
                    }
                }
            } else {
                undo::Identity::at(&old)
            };
            if launcher {
                match launchers::rename_label(&old, &typed, edits_label) {
                    Ok(launchers::RenameTarget::Unchanged) => return,
                    Ok(launchers::RenameTarget::Label(label, result, again)) => {
                        Self::name_result(request, old, previous, label, again.then_some(name), result);
                        return;
                    }
                    Ok(launchers::RenameTarget::File) => {}
                    Err(e) => return Self::name_result(request, old, previous, current, None, Err(e)),
                }
            }
            let result = if let Some(expected) = expected
                && can_ask_rename()
                && !typed.contains('/')
            {
                let new = old.with_file_name(&typed);
                match fs::try_rename_item(&old, &new, expected) {
                    Ok(fs::RenameAttempt::Renamed) => Ok(new),
                    Ok(fs::RenameAttempt::NeedsConfirmation(pending)) => {
                        let offer = Box::new(LocalRename { old, new, previous, current, typed: name, pending });
                        to_hub(ToHub::AskRename { request, offer });
                        return;
                    }
                    Err(e) => Err(fs::rename_error(e)),
                }
            } else {
                fs::rename(&old, &typed)
            };
            Self::name_result(request, old, previous, current, Some(name), result);
        });
    }

    /// Capture the new identity on the worker, including for a link.
    fn name_result(mut request: Renaming, old: PathBuf, previous: undo::Identity, current: String, again: Option<String>, result: std::io::Result<PathBuf>) {
        let mut fuse = None;
        let result = result.map(|new| {
            let (identity, observed) = previous.after_local_rename(&new);
            if old != new {
                request.verified = !matches!(identity, undo::Identity::Unverified);
                if !request.verified {
                    request.folder = None;
                } else if request.folder.is_some() || request.desktop.is_some() {
                    fuse = observed.map(fs::FuseFile::after_rename);
                }
            }
            (new.clone(), undo::Change::renamed(old.clone(), new, previous, identity))
        });
        to_hub(ToHub::Renamed { request, fuse, old, current, again, result: result.map_err(|e| e.to_string()) });
    }

    /// What renaming `old` (shown as `current`) came to: the new path, or
    /// the failure said, then the name field open again with `again`, what
    /// was typed, where it is given.
    fn renamed(
        &mut self,
        request: &Renaming,
        old: &Path,
        current: &str,
        again: Option<&str>,
        result: Result<(PathBuf, undo::Change), String>,
        fuse: &mut Option<Box<fs::FuseFile>>,
    ) -> Option<PathBuf> {
        let mut desktop = None;
        let result = result.map(|(new, change)| {
            if new != old {
                if let Some(d) = self.desktop() {
                    // A desktop icon keeps its place under its new name.
                    d.messenger().send(DesktopMsg::Renamed(vec![(old.to_owned(), new.clone())]));
                    desktop = request.desktop.as_ref().filter(|_| request.verified).map(|edit| desktop::RenameSelection { edit: edit.clone(), path: new.clone(), fuse: fuse.take() });
                }
                self.done("Rename", change);
            }
            new
        });
        if desktop.is_none() && (result.is_ok() || again.is_none()) {
            self.forget_desktop_rename(request.desktop.clone());
        }
        self.reload_selecting(None, Vec::new(), desktop);
        match result {
            Ok(new) => Some(new),
            Err(e) => {
                let why = match e.as_str() {
                    "a file with that name already exists" => "That name is already in the destination folder.",
                    _ => &e,
                };
                self.rename_warning(request.folder, request.desktop.clone(), old, current, again, why);
                None
            }
        }
    }

    fn retry_name(&self, origin: Option<(u64, u64)>, desktop: Option<desktop::NameEdit>, old: &Path, again: Option<&str>) -> RetryName {
        let folder = origin.and_then(|(win, attempt)| self.folder_messages(win).map(|to| (to, attempt)));
        let desktop = desktop.and_then(|edit| self.desktop().map(|d| (d.messenger(), edit)));
        let again = again.map(|typed| (old.to_owned(), typed.to_owned()));
        Box::new(move || {
            let Some((path, typed)) = again else { return };
            if let Some((folder, attempt)) = folder {
                folder.send(FolderMsg::RetryRename { path, typed, attempt });
            } else if let Some((desktop, edit)) = desktop {
                desktop.send(DesktopMsg::EditNameAgain(path, typed, edit));
            }
        })
    }

    fn rename_warning(&mut self, origin: Option<(u64, u64)>, desktop: Option<desktop::NameEdit>, old: &Path, current: &str, again: Option<&str>, why: &str) {
        let retry = self.retry_name(origin, desktop, old, again);
        let message = olo_kit::tr!("Couldn’t rename “{}”: {}", current, olo_kit::words::of_said(why));
        self.queue_rename_warning(message, RenameAction::Retry(retry));
    }

    fn queue_undo_rename(&mut self, id: u64, question: Box<ops::RenameQuestion>, message: String) {
        self.queue_rename_warning(message, RenameAction::Undo(id, question));
    }

    fn queue_rename_warning(&mut self, message: String, action: RenameAction) {
        self.rename_warnings.push_back(RenameWarning { message, action, _window: olo_kit::expect_window() });
        if self.rename_warnings.len() == 1 {
            self.show_rename_warning();
        }
    }

    fn rename_open(&self, folder: Option<(u64, u64)>, desktop: &Option<desktop::NameEdit>) -> bool {
        can_ask_rename()
            && match folder {
                Some((id, _)) => self.shown(id).is_some_and(Shown::is_open),
                None => desktop.is_some() && self.desktop().is_some_and(|w| w.is_open()),
            }
    }

    fn answered_rename(&mut self, action: RenameAction, answer: RenameAnswer) {
        match action {
            RenameAction::Retry(retry) => {
                if answer.answered {
                    self.retry_names.push(retry);
                }
            }
            RenameAction::Undo(id, question) => self.answer_undo_rename(id, question, answer.approval.is_some() && can_ask_rename()),
            RenameAction::File { folder, desktop, offer } => {
                if !self.rename_open(folder, &desktop) {
                    return;
                }
                let Some(mut request) = answer.approval else {
                    if answer.answered {
                        let retry = self.retry_name(folder, desktop, &offer.old, Some(&offer.typed));
                        self.retry_names.push(retry);
                    }
                    return;
                };
                request.folder = folder;
                request.desktop = desktop;
                std::thread::spawn(move || {
                    let LocalRename { old, new, previous, current, typed, pending } = *offer;
                    // Recheck the original entry and the destination once.
                    // A refusal here must never grant another attempt.
                    let result = launchers::still_file(&old).and_then(|()| pending.confirm());
                    let again = result.as_ref().is_err_and(|e| e.kind() == std::io::ErrorKind::AlreadyExists).then_some(typed);
                    Self::name_result(request, old, previous, current, again, result.map(|()| new).map_err(fs::rename_error));
                });
            }
        }
    }

    // Queue both ends of the warning on the same loopers that receive
    // focus changes. The desktop can receive the keyboard back from one
    // alert after the next is already open.
    fn mark_rename_warning(&self, opening: bool) {
        for shown in &self.windows {
            let _ = match &shown.win {
                Win::Folder(f) => f.messenger().send(FolderMsg::RenameWarning(opening)),
                Win::Pane(to) => to.send(FolderMsg::RenameWarning(opening)),
                Win::Desktop(d) => d.messenger().send(DesktopMsg::RenameWarning(opening)),
                _ => false,
            };
        }
    }

    fn rename_current(&self, action: &RenameAction) -> bool {
        match action {
            RenameAction::Retry(_) => true,
            RenameAction::File { folder, desktop, .. } => self.rename_open(*folder, desktop),
            RenameAction::Undo(id, question) => can_ask_rename() && self.current_rename(*id, question),
        }
    }

    fn show_rename_warning(&mut self) {
        while let Some(warning) = self.rename_warnings.front() {
            if !self.rename_current(&warning.action) {
                if let Some(warning) = self.rename_warnings.pop_front() {
                    self.answered_rename(warning.action, RenameAnswer::default());
                }
                continue;
            }
            self.mark_rename_warning(true);
            self.rename_alert = Some(rename_alert(&warning.message, !matches!(warning.action, RenameAction::Retry(_))));
            return;
        }
        // The last edit can fail first. Let each view check its
        // selection and attempt only after every warning has gone.
        for retry in self.retry_names.drain(..) {
            retry();
        }
    }

    /// Watch exactly the local folders on screen: every folder window's folder
    /// and columns, the desktop's, items' Info and Find's results.
    fn sync_watches(&mut self) {
        self.windows.retain(|s| s.is_open());
        let mut want = BTreeSet::new();
        for s in &self.windows {
            match &s.win {
                Win::Desktop(_) => want.extend(desktop::watched()),
                // (A folder's window before it has said what it shows:
                // its folder.)
                _ => match info_of(s.id) {
                    Some(info) => want.extend(info.watched.into_iter().filter(|p| !fs::is_remote(p))),
                    None => want.extend(s.path.clone().filter(|p| !fs::is_remote(p))),
                },
            }
        }
        if want != self.watched {
            self.watched = want.clone();
            if let Some(w) = &mut self.watcher {
                w.set(want);
            }
            // (DiskBackup's marks for the folders shown now.)
            backups::shown(&self.watched, &olo_kit::proxy());
        }
    }

    // ---- Quick Look -------------------------------------------------------

    /// Space / ⌘Y: show the selection in Quick Look, or close it.
    fn toggle_quick_look(&mut self, source: u64) {
        if let Some(l) = self.look.as_ref().filter(|l| l.window.is_open())
            && l.source == source
        {
            l.window.messenger().send(QuickMsg::Close);
            return;
        }
        let Some(entry) = info_of(source).and_then(|i| i.selected) else { return };
        self.show_quick_look(source, entry);
    }

    fn show_quick_look(&mut self, source: u64, entry: Entry) {
        self.preview_generation += 1;
        let generation = self.preview_generation;
        let path = entry.path.clone();
        if let Some(l) = self.look.as_mut().filter(|l| l.window.is_open()) {
            l.source = source;
            l.path = path;
            l.window.messenger().send(QuickMsg::Show(source, entry, generation));
            return;
        }
        let window = olo_kit::open_window(quicklook::window_options(quicklook::window_title(&entry)), move |cx| QuickLook::new(source, entry, generation, cx));
        self.look = Some(Looking { source, path, window });
    }

    /// While Quick Look shows a window's selection, follow it as it moves.
    fn follow_selection(&mut self, id: u64) {
        let Some(l) = self.look.as_ref().filter(|l| l.window.is_open() && l.source == id) else { return };
        match info_of(id).and_then(|i| i.selected) {
            Some(e) if e.path != l.path => self.show_quick_look(id, e),
            _ => {}
        }
    }

    // ---- jobs ---------------------------------------------------------------

    /// Run a file operation in the background. Short ones finish without a
    /// trace; longer ones show in the Tracker Status window.
    fn start_job(&mut self, kind: ops::Kind, sources: Vec<PathBuf>, dest: Option<PathBuf>, origin: Option<u64>) {
        // (What it does is a step Undo takes back; emptying the Trash, permanent
        // remote deletes, and remote copies/cross-host moves aren't.)
        let any_remote = sources.iter().any(|s| fs::is_remote(s)) || dest.as_deref().is_some_and(fs::is_remote);
        let same_host_move = kind == ops::Kind::Move && dest.as_deref().and_then(fs::rex_path).is_some_and(|dr| sources.iter().all(|s| fs::rex_path(s).is_some_and(|sr| sr.same_host(&dr))));
        let record = (kind != ops::Kind::EmptyTrash && kind != ops::Kind::Delete && (!any_remote || same_host_move)).then(|| (undo::name_of(kind).to_owned(), undo::Purpose::Do));
        let targets = if kind == ops::Kind::EmptyTrash { undo::emptying(&mut self.history) } else { ops::Targets::Paths(Vec::new()) };
        self.run_job(kind, sources, dest, targets, origin, record);
    }

    /// Edit ▸ Undo (or Redo): the step's inverse run as a job, what it
    /// does then the step for the other way (`undo.rs`).
    fn undo_redo(&mut self, redo: bool, origin: Option<u64>) {
        // This command may already have been queued when the job started.
        if HISTORY_BUSY.load(Ordering::Acquire) {
            return;
        }
        // Leave a Rename in place until it runs. A new action while a
        // question is open must stay above an Undo and invalidate a Redo.
        let next = if redo { self.history.next_redo() } else { self.history.next_undo() };
        let step = if next.is_some_and(|s| s.change.rename_id().is_some()) {
            next.cloned()
        } else if redo {
            self.history.take_redo()
        } else {
            self.history.take_undo()
        };
        let Some(step) = step else { return };
        let purpose = if redo { undo::Purpose::Redo } else { undo::Purpose::Undo };
        match step.change.inverse() {
            Some((kind, sources, targets)) => {
                let desktop = if let ops::Targets::UndoRename { identity, .. } = &targets
                    && let Some(id) = identity.local_id()
                    && let [from] = sources.as_slice()
                    && from.parent() == Some(desktop::desktop_dir().as_path())
                    && let Some(d) = self.desktop()
                {
                    let edit = Arc::new(id);
                    d.messenger().send(DesktopMsg::UndoRename(from.clone(), edit.clone()));
                    Some(edit)
                } else {
                    None
                };
                self.undoing.insert(self.next_job, UndoJob { change: step.change, origin, desktop, stop_request: None });
                self.run_job(kind, sources, None, targets, origin, Some((step.name, purpose)));
            }
            // Desktop icons: back where they were, at once.
            None => {
                if let undo::Change::Placed(moved) = &step.change {
                    if let Some(d) = self.desktop() {
                        d.messenger().send(DesktopMsg::PutPlaces(moved.clone()));
                    }
                    self.history.record(purpose, step.name, undo::Change::swapped(moved));
                }
                self.refresh_menus();
            }
        }
    }

    /// A step done here and now (a rename, a new folder, icons placed: no
    /// job).
    fn done(&mut self, name: &str, change: undo::Change) {
        if change.is_empty() {
            return;
        }
        undo::done(&mut self.history, name, change);
        self.refresh_menus();
    }

    /// The windows' menus again (Undo's name changed).
    fn refresh_menus(&self) {
        let h = &self.history;
        // (Each says which step it takes: "Undo Move “notes 3.txt”".)
        let said = |label: String, step: Option<&olo_kit::undo::Step<undo::Change>>| match step.map(|s| s.change.what()).filter(|w| !w.is_empty()) {
            Some(what) => format!("{label} {what}"),
            None => label,
        };
        let ready = !HISTORY_BUSY.load(Ordering::Acquire);
        *shared().undo.lock().unwrap_or_else(|e| e.into_inner()) = [(said(h.undo_label(), h.next_undo()), ready && h.can_undo()), (said(h.redo_label(), h.next_redo()), ready && h.can_redo())];
        self.refresh();
    }

    fn run_job(&mut self, kind: ops::Kind, sources: Vec<PathBuf>, dest: Option<PathBuf>, targets: ops::Targets, origin: Option<u64>, record: Option<(String, undo::Purpose)>) {
        self.run_job_with(kind, sources, dest, targets, origin, record, None);
    }

    fn start_remote_save(&mut self, dir: PathBuf, save: PendingRemoteSave, origin: Option<u64>) {
        let Some(rex_dir) = fs::rex_path(&dir) else { return };
        let id = self.next_job;
        self.next_job += 1;
        let preview_name = save.preview_name().to_owned();
        let initial_len = save.raw_len() as u64;
        let progress = Arc::new(ops::Progress::default());
        progress.total_bytes.store(initial_len, Ordering::Relaxed);
        progress.total_items.store(1, Ordering::Relaxed);
        progress.counting.store(false, Ordering::Relaxed);
        if let Ok(mut c) = progress.current.lock() {
            c.clone_from(&preview_name);
        }
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_wake = Arc::new(ops::CancelWake::new());
        let job = Arc::new(ops::Job {
            id,
            kind: ops::Kind::Copy,
            folder: Some(ops::Destination::new(&dir)),
            saving: Some(preview_name.clone()),
            dest: Some(dir),
            sources: vec![PathBuf::from(&preview_name)],
            progress: progress.clone(),
            cancel: cancel.clone(),
            cancel_wake: cancel_wake.clone(),
            started: Instant::now(),
        });
        std::thread::Builder::new()
            .name("tracker-paste".into())
            .spawn(move || {
                let mut out = ops::Outcome::default();
                let Some((name, data)) = save.materialize() else {
                    to_hub(ToHub::JobDone(id, out));
                    return;
                };
                progress.total_bytes.store(data.len() as u64, Ordering::Relaxed);
                if let Ok(mut c) = progress.current.lock() {
                    c.clone_from(&name);
                }
                let target = rex_dir.join(&name);
                match rex::write_file_with_progress(&target, true, &data, &progress, &cancel, Some(&cancel_wake)) {
                    Ok(made) => {
                        progress.done_bytes.store(data.len() as u64, Ordering::Relaxed);
                        progress.done_items.store(1, Ordering::Relaxed);
                        out.created.push(made.to_path_buf());
                    }
                    // Classify cancellation strictly from the operation result
                    // so a simultaneous Stop never masks an independent disk or
                    // permission error.
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {
                        out.cancelled = true;
                    }
                    Err(e) => {
                        out.error = Some(e.to_string());
                    }
                }
                to_hub(ToHub::JobDone(id, out));
            })
            .expect("thread");
        std::thread::spawn(move || {
            std::thread::sleep(STATUS_DELAY);
            to_hub(ToHub::JobSlow(id));
        });
        self.jobs.push((job, origin));
        self.share_jobs();
    }

    #[allow(clippy::too_many_arguments)]
    fn run_job_with(
        &mut self,
        kind: ops::Kind,
        sources: Vec<PathBuf>,
        dest: Option<PathBuf>,
        targets: ops::Targets,
        origin: Option<u64>,
        record: Option<(String, undo::Purpose)>,
        password: Option<String>,
    ) {
        let id = self.next_job;
        self.next_job += 1;
        if kind == ops::Kind::EmptyTrash || self.undoing.contains_key(&id) {
            HISTORY_BUSY.store(true, Ordering::Release);
            self.refresh_menus();
        }
        let tracked = record.as_ref().and_then(|_| undo::Tracked::for_move(&mut self.history, kind, &sources));
        if let Some(r) = record {
            self.recording.insert(id, r);
        }
        let options = ops::JobOptions { password, tracked };
        let job = Arc::new(ops::start_recorded(id, kind, sources, dest, targets, options, move |outcome| to_hub(ToHub::JobDone(id, outcome))));
        std::thread::spawn(move || {
            std::thread::sleep(STATUS_DELAY);
            to_hub(ToHub::JobSlow(id));
        });
        self.jobs.push((job, origin));
        self.share_jobs();
    }

    fn share_jobs(&self) {
        *JOBS.lock().unwrap_or_else(|e| e.into_inner()) = self.jobs.iter().map(|(j, _)| j.clone()).collect();
        if self.jobs.is_empty() {
            olo_kit::upgrade_may_be_free();
        }
    }

    fn current_rename(&self, id: u64, question: &ops::RenameQuestion) -> bool {
        let Some(job) = self.undoing.get(&id) else { return false };
        if job.stop_request.as_ref().is_some_and(|stop| stop.load(Ordering::Acquire)) || !job.origin.and_then(|origin| self.shown(origin)).is_some_and(Shown::is_open) {
            return false;
        }
        let next = match self.recording.get(&id).map(|(_, purpose)| *purpose) {
            Some(undo::Purpose::Undo) => self.history.next_undo(),
            Some(undo::Purpose::Redo) => self.history.next_redo(),
            _ => return false,
        };
        next.is_some_and(|step| step.change == job.change && job.change.asks_about(question.from(), question.to()))
    }

    fn answer_undo_rename(&mut self, id: u64, question: Box<ops::RenameQuestion>, approved: bool) {
        if !self.undoing.get(&id).is_some_and(|job| job.stop_request.is_some()) {
            return;
        }
        let proceed = approved && can_ask_rename() && self.current_rename(id, &question);
        let mut job = self.undoing.remove(&id).unwrap();
        job.stop_request = None;
        let record = self.recording.remove(&id);
        if proceed {
            let origin = job.origin;
            self.undoing.insert(self.next_job, job);
            self.run_job(ops::Kind::PutBack, vec![question.from().to_owned()], None, question.approved(), origin, record);
        } else {
            self.forget_desktop_rename(job.desktop);
            self.history_ready();
        }
    }

    fn history_ready(&self) {
        // Another job can finish during an inverse or a second emptying.
        if self.undoing.is_empty() && !self.jobs.iter().any(|(job, _)| job.kind == ops::Kind::EmptyTrash) {
            HISTORY_BUSY.store(false, Ordering::Release);
        }
        self.refresh_menus();
    }

    fn job_done(&mut self, id: u64, mut outcome: ops::Outcome) {
        let Some(i) = self.jobs.iter().position(|(j, _)| j.id == id) else { return };
        let (job, origin) = self.jobs.remove(i);
        self.share_jobs();
        // What it did, for Undo (or Redo): some of it, if it stopped part
        // way. A desktop icon moved back by an undone rename keeps its place.
        if let Some(question) = outcome.rename_question.take() {
            if !outcome.cancelled && outcome.error.is_none() && !job.cancel.load(Ordering::Acquire) && self.current_rename(id, &question) {
                if !can_ask_rename() {
                    outcome.error = Some(if question.identity_uncertain() {
                        undo::source_error(question.from(), false).to_string()
                    } else {
                        olo_kit::words::tr("Renaming on this drive could replace another file.").to_owned()
                    });
                } else {
                    self.undoing.get_mut(&id).unwrap().stop_request = Some(job.cancel.clone());
                    let message = rename_risk(question.from(), question.to(), question.identity_uncertain(), question.destination_risk());
                    self.queue_undo_rename(id, question, message);
                    return;
                }
            } else {
                outcome.cancelled = true;
            }
        }
        let (mut undoing, desktop) = match self.undoing.remove(&id) {
            Some(job) => (Some(job.change), job.desktop),
            None => (None, None),
        };
        if let Some(rename) = undoing.as_ref().and_then(undo::Change::rename_id) {
            if outcome.stale_source || !outcome.moved.is_empty() {
                self.history.retain(|step| step.rename_id() != Some(rename));
            } else {
                // A conflict or Stop leaves the original step where it was.
                undoing = None;
            }
        }
        if let Some((name, purpose)) = self.recording.remove(&id) {
            // The worker has already checked each source. A published item
            // can change hands before this message reaches the hub.
            if matches!(job.kind, ops::Kind::Move | ops::Kind::PutBack)
                && !outcome.moved.is_empty()
                && let Some(d) = self.desktop()
            {
                d.messenger().send(DesktopMsg::Renamed(outcome.moved.clone()));
            }
            undo::finish(&mut self.history, undoing, purpose, name, job.kind, &outcome);
        }
        if job.kind == ops::Kind::EmptyTrash {
            undo::emptied(&mut self.history, &outcome);
        }
        if matches!(job.kind, ops::Kind::Copy | ops::Kind::Move)
            && let Some(Win::Desktop(d)) = origin.and_then(|k| self.shown(k)).map(|s| &s.win)
        {
            // A stopped job can still have finished some files.
            d.messenger().send(DesktopMsg::DropFinished { job: id, created: outcome.created.clone() });
        }
        self.history_ready();
        if job.kind == ops::Kind::PutBack && outcome.created.first().is_some_and(|p| fs::RexPath::is_rex(p)) {
            let items = outcome
                .created
                .iter()
                .enumerate()
                .filter_map(|(i, path)| {
                    let expected = match (outcome.identities.get(i), outcome.previous.get(i)) {
                        (Some(undo::Identity::Remote(now)), _) if now.location() == *path => now.selection(true)?,
                        // Stop can interrupt the final stat after the move.
                        (Some(undo::Identity::Unverified), Some(undo::Identity::Remote(before))) => before.selection(false)?,
                        _ => return None,
                    };
                    Some((path.clone(), expected))
                })
                .collect();
            self.reload_selecting(origin, items, None);
        } else {
            let selected = desktop.and_then(|edit| {
                if let [(_, to)] = outcome.moved.as_slice()
                    && let [identity] = outcome.identities.as_slice()
                    && let Some(id) = identity.local_id()
                    && (id == *edit || outcome.renamed_fuse.is_some())
                {
                    Some(desktop::RenameSelection { edit, path: to.clone(), fuse: outcome.renamed_fuse.take() })
                } else {
                    self.forget_desktop_rename(Some(edit));
                    None
                }
            });
            self.reload_selecting(None, Vec::new(), selected);
            // New items come up selected, as after a drop.
            if let Some(f) = origin.and_then(|k| self.folder_messages(k))
                && !outcome.created.is_empty()
            {
                f.send(FolderMsg::Select(outcome.created.clone()));
            }
        }
        // What an emptying couldn't remove stayed in the Trash, and why: a
        // warning alert over the window it was asked in, always (it is no
        // failure, and the person should know before they try again). It
        // is the emptying's only word: a note, "Finished emptying the
        // Trash", would say nothing more.
        let stayed = outcome.stayed.clone();
        if let Some(left) = stayed.clone() {
            match origin.and_then(|k| self.windows.iter().find(|s| s.id == k)).map(|s| &s.win) {
                Some(Win::Folder(f)) => {
                    f.messenger().send(FolderMsg::Leftovers(left));
                }
                Some(Win::Pane(to)) => {
                    to.send(FolderMsg::Leftovers(left));
                }
                Some(Win::Desktop(d)) => {
                    d.messenger().send(DesktopMsg::Leftovers(left));
                }
                _ => say_leftovers_alone(left),
            }
        }
        // A long job may have been left to run in the background: say it's
        // done.
        if stayed.is_none() && outcome.error.is_none() && !outcome.cancelled && job.started.elapsed() >= notify_after() {
            let n = self.notes.show(None, job.notification());
            if let Some(d) = job.dest.clone() {
                self.note_dirs.insert(n, d);
            }
        }
        // A password that worked, kept in Passwords as asked: the archive
        // made, or each one extracted.
        if let Some(pw) = self.keep_password.remove(&id)
            && outcome.error.is_none()
            && !outcome.cancelled
            && outcome.needs_password.is_none()
        {
            let archives = if matches!(job.kind, ops::Kind::Compress(_)) { outcome.created.clone() } else { job.sources.clone() };
            std::thread::spawn(move || {
                for a in archives {
                    if let Err(e) = archives::keep_password(&a, &pw) {
                        to_hub(FolderAsk::Said(olo_kit::tr!("The password of “{}” couldn’t be kept: {}", a.file_name().unwrap_or_default().to_string_lossy(), e)));
                    }
                }
            });
        }
        // An archive wants its password: asked for, then done again.
        if let Some(wrong) = outcome.needs_password {
            archives::AskPassword::open(archives::Again { kind: job.kind, sources: job.sources.clone(), dest: job.dest.clone(), origin }, wrong);
        }
        if let Some(e) = outcome.error {
            if outcome.stale_trash || outcome.stale_source {
                error(e);
                return;
            }
            error(format!("{}\n\n{}", job.title(), olo_kit::tr!("Error: {}", e)));
        }
    }

    // ---- messages ---------------------------------------------------------

    fn message(&mut self, message: Box<dyn std::any::Any + Send>) {
        use olo_kit::tracker::{TrashLaunch, TrashRequest};

        let message = match message.downcast::<TrashLaunch>() {
            Ok(launch) => {
                match launch.take() {
                    Some(TrashRequest::Move(paths)) => self.start_job(ops::Kind::RequestedTrash, paths, None, None),
                    Some(TrashRequest::Empty) => {
                        std::thread::spawn(|| {
                            let path = fs::trash_files();
                            to_hub(ToHub::ShowTrash(path.canonicalize().unwrap_or(path), !fs::trash_is_empty()));
                        });
                    }
                    None => {}
                }
                return;
            }
            Err(m) => m,
        };
        let message = match message.downcast::<Launch>() {
            Ok(launch) => return self.handle_args(&launch.args),
            Err(m) => m,
        };
        let message = match message.downcast::<NoteEvent>() {
            Ok(e) => {
                match *e {
                    NoteEvent::Action { id, token, .. } => {
                        if let Some(dir) = self.note_dirs.remove(&id) {
                            Self::open_folder(dir, None, token);
                        }
                    }
                    NoteEvent::Closed { id } => {
                        self.note_dirs.remove(&id);
                    }
                    NoteEvent::Replied { .. } => {}
                }
                return;
            }
            Err(m) => m,
        };
        let Ok(msg) = message.downcast::<ToHub>() else { return };
        match *msg {
            ToHub::Pane(id, to) => {
                self.windows.push(Shown { id, win: Win::Pane(to), path: None });
            }
            ToHub::Settings(s) => {
                self.default_view = s.default_view;
                let nav_changed = shared().show_navigator.swap(s.show_navigator, Ordering::Relaxed) != s.show_navigator;
                // (The columns' width: every window in columns draws
                // again at it.)
                if columns::follow_settings(&s) || nav_changed {
                    self.refresh();
                }
            }
            ToHub::Deskbar(spot, folded) => {
                if desktop::set_deskbar(spot, folded) {
                    self.desktop_refresh();
                }
            }
            ToHub::FreeAreas => self.desktop_refresh(),
            ToHub::Thumb | ToHub::Asked(FolderAsk::Refresh) => self.refresh(),
            ToHub::JobSlow(id) => {
                if self.jobs.iter().any(|(j, _)| j.id == id) && self.status.as_ref().is_none_or(|w| !w.is_open()) {
                    self.status = Some(olo_kit::open_window(panels::status_options(), StatusWin::new));
                }
            }
            ToHub::JobDone(id, outcome) => self.job_done(id, outcome),
            ToHub::TrashRecoveryWarning(left) => say_leftovers_alone(left),
            ToHub::Changed(changes) => self.changed(changes),
            ToHub::Marks(dir, names) => {
                if backups::answered(dir, names, &olo_kit::proxy()) {
                    self.refresh();
                }
            }
            ToHub::Backup(on, last_ok) => {
                if backups::followed(&self.watched, &olo_kit::proxy(), on, last_ok) {
                    self.refresh();
                }
            }
            ToHub::Asked(FolderAsk::Told(id)) => {
                self.sync_watches();
                self.follow_selection(id);
            }
            ToHub::Asked(FolderAsk::Closed(id)) => {
                self.windows.retain(|s| s.id != id);
                // The visible warning receives its own close reply. A
                // queued question has no window to send that reply.
                for i in (1..self.rename_warnings.len()).rev() {
                    if !self.rename_current(&self.rename_warnings[i].action)
                        && let Some(warning) = self.rename_warnings.remove(i)
                    {
                        self.answered_rename(warning.action, RenameAnswer::default());
                    }
                }
                if let Some(alert) = &self.rename_alert
                    && self.rename_warnings.front().is_some_and(|w| !self.rename_current(&w.action))
                {
                    alert.close();
                }
                shared().infos.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
                self.sync_watches();
            }
            ToHub::Asked(FolderAsk::Open { path, from }) => Self::open_folder(path, from, None),
            ToHub::FolderReady { path, from, token } => {
                let id = self.open_resolved_folder(path, token);
                if let (Some(from), Some(f)) = (from, self.folder(id)) {
                    f.messenger().send(FolderMsg::CameFrom(from));
                }
            }
            ToHub::Asked(FolderAsk::GoIn { win, path, .. }) => match self.folder_messages(win) {
                Some(f) => {
                    f.send(FolderMsg::GoTo(path));
                }
                None => Self::open_folder(path, None, None),
            },
            ToHub::Asked(FolderAsk::NewWindow(path, view)) => {
                self.new_folder_window(path, view.unwrap_or(self.default_view), (560, 380), None, None, |_| {});
            }
            ToHub::Asked(FolderAsk::Reveal(path, in_parent)) => self.reveal(&path, in_parent),
            ToHub::RevealPaths(paths) => self.reveal_all(paths, false),
            ToHub::Show(asked, shows, done) => self.show(asked, shows, done),
            ToHub::ShowQueued(asked) => self.show_queued(asked),
            ToHub::RemoteRenamed { win, attempt, old, again, result } => match result {
                Ok((new, change)) => {
                    self.done("Rename", change);
                    if let Some(f) = win.and_then(|w| self.folder_messages(w)) {
                        if let Some(attempt) = attempt {
                            f.send(FolderMsg::Renamed { attempt, old, new, fuse: None });
                        } else {
                            f.send(FolderMsg::Select(vec![new]));
                        }
                    }
                    self.reload_all();
                }
                Err(why) => {
                    self.rename_warning(win.zip(attempt), None, &old, &olo_xdg::launcher::shown_name(&fs::leaf_name(&old)), again.as_deref(), &why);
                    // After a refusal the original view verifies its listing
                    // when the alert closes. A lost reply may mean a move.
                    if again.is_none() || attempt.is_none() {
                        self.reload_all();
                    }
                }
            },
            ToHub::Asked(FolderAsk::ToggleNavigator) => {
                let now = !shared().show_navigator.load(Ordering::Relaxed);
                shared().show_navigator.store(now, Ordering::Relaxed);
                if !olo_folder_view::holder().hosted() {
                    olo_kit_base::settings::update(move |s| s.tracker.show_navigator = now);
                }
                self.refresh();
            }
            ToHub::Asked(FolderAsk::GetInfo(entries)) => {
                for e in entries {
                    self.open_info(e);
                }
            }
            ToHub::Asked(FolderAsk::Find) => self.open_find(),
            ToHub::Asked(FolderAsk::GoTo(base)) => self.open_go_to(base),
            ToHub::Asked(FolderAsk::Rename { win, path, name }) => Self::rename(win, path, name, None, None, None),
            ToHub::EditName { win, path, name, attempt, expected, edits_label } => Self::rename(Some(win), path, name, Some(FolderEdit { attempt, expected }), None, edits_label),
            ToHub::AskRename { request, offer } => {
                let message = rename_risk(&offer.old, &offer.new, false, true);
                self.queue_rename_warning(message, RenameAction::File { folder: request.folder, desktop: request.desktop.clone(), offer });
            }
            ToHub::Renamed { request, mut fuse, old, current, again, result } => {
                if let Some(new) = self.renamed(&request, &old, &current, again.as_deref(), result, &mut fuse)
                    && let Some((win, attempt)) = request.folder
                    && let Some(f) = self.folder_messages(win)
                {
                    f.send(FolderMsg::Renamed { old, new, attempt, fuse });
                }
            }
            ToHub::RenameWarningClosed(answer) => {
                self.rename_alert = None;
                self.mark_rename_warning(false);
                if let Some(warning) = self.rename_warnings.pop_front() {
                    self.answered_rename(warning.action, answer);
                }
                self.show_rename_warning();
            }
            ToHub::Asked(FolderAsk::Job { kind, sources, dest, origin }) => self.start_job(kind.into(), sources, dest, origin),
            ToHub::DesktopDrop { kind, sources, dest, origin, at, snap } => {
                if let Some(Win::Desktop(d)) = self.shown(origin).map(|s| &s.win) {
                    d.messenger().send(DesktopMsg::ReserveDrop { job: self.next_job, count: sources.len(), at, snap });
                }
                self.start_job(kind.into(), sources, Some(dest), Some(origin));
            }
            ToHub::Asked(FolderAsk::Incoming { .. }) => {}
            ToHub::Asked(FolderAsk::RemoteSave { dir, save, origin }) => self.start_remote_save(dir, save, origin),
            ToHub::Asked(FolderAsk::OpenArchive(path)) => {
                let options = archive_win::options(&path);
                olo_kit::open_window(options, move |cx| archive_win::ArchiveWin::new(path, cx));
            }
            ToHub::ArchiveJob { kind, sources, dest, targets, origin, password, keep } => {
                let record = Some((undo::name_of(kind).to_owned(), undo::Purpose::Do));
                if keep && let Some(pw) = &password {
                    self.keep_password.insert(self.next_job, pw.clone());
                }
                self.run_job_with(kind, sources, dest, targets, origin, record, password);
            }
            ToHub::Asked(FolderAsk::Said(message)) => error(message),
            ToHub::Done(name, change) => self.done(&name, change),
            ToHub::Asked(FolderAsk::Made(name, made)) => {
                let (paths, identities) = made.into_iter().map(|(path, metadata)| (path, metadata.as_ref().map_or(undo::Identity::Unverified, undo::Identity::local))).unzip();
                self.done(&name, undo::Change::made(paths, identities));
            }
            ToHub::Asked(FolderAsk::UndoRedo(redo, origin)) => self.undo_redo(redo, origin),
            ToHub::Asked(FolderAsk::Hidden) => {
                shared().hidden.fetch_xor(true, Ordering::Relaxed);
                self.reload_all();
            }
            ToHub::Asked(FolderAsk::ReloadAll) => self.reload_all(),
            ToHub::Asked(FolderAsk::Reread(paths)) => {
                if let Some(watcher) = &self.watcher {
                    watcher.reread(paths);
                } else {
                    std::thread::spawn(move || {
                        let read = fs::worker_reader();
                        let changes = paths.into_iter().filter_map(|path| Some(watch::Change::Item { dir: path.parent()?.to_owned(), entry: read(&path), path })).collect();
                        to_hub(ToHub::Changed(changes));
                    });
                }
            }
            ToHub::Asked(FolderAsk::QuickLook(source)) => self.toggle_quick_look(source),
            ToHub::Asked(FolderAsk::Look(source, entry)) => self.show_quick_look(source, entry),
            ToHub::LookStep(d) => {
                let Some(source) = self.look.as_ref().map(|l| l.source) else { return };
                let _ = match self.shown(source).map(|s| &s.win) {
                    Some(Win::Folder(f)) => f.messenger().send(FolderMsg::Step(d)),
                    Some(Win::Pane(to)) => to.send(FolderMsg::Step(d)),
                    Some(Win::Find(f)) => f.messenger().send(FindMsg::Step(d)),
                    _ => false,
                };
            }
            ToHub::LookClosed => {
                // The window it showed the selection of has the keyboard
                // again.
                if let Some(l) = self.look.take()
                    && let Some(s) = self.shown(l.source)
                {
                    s.raise();
                }
            }
            ToHub::StopJob(id) => {
                if let Some((job, _)) = self.jobs.iter().find(|(j, _)| j.id == id) {
                    job.request_cancel();
                }
            }
            ToHub::Gone(id) => {
                let _ = match self.shown(id).map(|s| &s.win) {
                    Some(Win::Folder(f)) => f.messenger().send(FolderMsg::Close),
                    Some(Win::Pane(to)) => to.send(FolderMsg::Close),
                    Some(Win::Find(f)) => f.messenger().send(FindMsg::Close),
                    _ => false,
                };
            }
            ToHub::ShowTrash(path, ask) => {
                let id = self.open_resolved_folder(path, None);
                if ask && let Some(f) = self.folder(id) {
                    f.messenger().send(FolderMsg::AskEmptyTrash);
                }
            }
            ToHub::Asked(FolderAsk::Quit) => quit(),
        }
    }

    /// Changes seen on disk, to the windows showing them.
    fn changed(&mut self, changes: Vec<watch::Change>) {
        // (DiskBackup's marks of a folder changed: asked again.)
        let dirs: BTreeSet<&Path> = changes
            .iter()
            .filter_map(|c| match c {
                watch::Change::Item { dir, .. } | watch::Change::Rescan(dir) => Some(dir.as_path()),
                // (DiskBackup is asked of a folder as it is shown.)
                watch::Change::Watched(_) | watch::Change::Mounts => None,
            })
            .collect();
        let proxy = olo_kit::proxy();
        for dir in dirs {
            backups::changed(dir, &proxy);
        }
        let changes = Arc::new(changes);
        for s in &self.windows {
            match &s.win {
                Win::Folder(f) => f.messenger().send(FolderMsg::Changed(changes.clone())),
                Win::Pane(to) => to.send(FolderMsg::Changed(changes.clone())),
                Win::Desktop(d) => d.messenger().send(DesktopMsg::Changed(changes.clone())),
                Win::Info(i) => i.messenger().send(InfoMsg::Changed(changes.clone())),
                Win::Find(f) => f.messenger().send(FindMsg::Changed(changes.clone())),
            };
        }
    }
}

/// One window to another display (an agent screen's, or from one to the
/// person's): a folder or Find window goes as a Tracker there opens it,
/// as it was; the desktop and the rest stay.
fn move_window(surface: u32) -> Result<olo_kit::WindowMove, String> {
    let (id, info) =
        shared().infos.lock().unwrap_or_else(|e| e.into_inner()).iter().find(|(_, i)| i.surface == Some(surface)).map(|(id, i)| (*id, i.clone())).ok_or_else(olo_kit::WindowMove::missing_window)?;
    let mut saved = Saved { hidden: hidden(), folders: Vec::new(), find: 0, desktop_selected: Vec::new(), desktop: false };
    match (info.folder, info.find) {
        (Some(f), _) => saved.folders.push(f),
        (None, true) => saved.find = 1,
        (None, false) if info.path == fs::home().join("Desktop") => return Err(olo_kit::words::tr("the desktop stays with its display").into()),
        _ => return Err(olo_kit::words::tr("Only folder and Find windows can be moved.").into()),
    }
    Ok(olo_kit::WindowMove { args: Vec::new(), state: serde_json::to_string(&saved).ok(), gone: Box::new(move || to_hub(ToHub::Gone(id))) })
}

/// Started by D-Bus to be the file manager other programs ask
/// (`filemanager`): serving `org.freedesktop.FileManager1` without the
/// desktop and without opening a window of its own (Olo Doctor's "Always
/// Use Tracker" names it in the user's activation file for the name, so
/// D-Bus starts Tracker, never another file manager, when no Tracker has
/// it: as Olo restarts after an upgrade, or outside an Olo session).
/// Passed to a Tracker running already, it changes nothing.
pub const FILE_MANAGER_ARG: &str = "--file-manager";

// These invocations can finish before the kit starts the window loop.
fn command_language() {
    let settings = olo_kit_base::settings::current();
    olo_kit::words::start(settings.as_ref().map_or("en", |s| s.language.as_str()));
}

fn requests_trash(args: &[String]) -> bool {
    args.iter().any(|a| matches!(a.split_once('=').map_or(a.as_str(), |(name, _)| name), "--trash" | "--empty-trash"))
}

/// File operations for a process that already owns its windows and launch
/// messages. Only standalone Tracker listens for desktop or Trash requests.
pub struct HostedFolders(Hub);

impl HostedFolders {
    /// Start Quick Look's text readers before the app starts other threads.
    pub fn prepare_previews() {
        olo_preview::kit::at_start();
        olo_preview::audio::set_identity("Tracker (otalk)", "otalk");
    }

    /// Register the process callbacks before the first FolderPane asks
    /// to be added. A mixed app can wait for that request to start its
    /// folder watcher and notification service.
    pub fn prepare_host() {
        static READY: std::sync::Once = std::sync::Once::new();
        READY.call_once(|| {
            olo_folder_view::set_holder(holder::Tracker { hosted: true });
            olo_folder_view::remote::set(olo_kit_base::tracker::RemoteScheme::Rex, holder::Rex);
            thumbs::init(olo_kit::proxy());
        });
    }

    pub fn new() -> Self {
        Self::prepare_host();
        let watcher = watch::Watcher::new(|changes| to_hub(ToHub::Changed(changes)));
        let notes = Notifier::new(olo_kit::proxy(), "Tracker (otalk)", olo_kit::app_id());
        Self(Hub::new(Default::default(), watcher, notes))
    }

    /// A notification from another service must not start Tracker.
    pub fn is_request(message: &(dyn std::any::Any + Send)) -> bool {
        message.is::<ToHub>()
    }

    pub fn accepts(message: &(dyn std::any::Any + Send)) -> bool {
        Self::is_request(message) || message.is::<NoteEvent>()
    }

    pub fn message(&mut self, message: Box<dyn std::any::Any + Send>) {
        if Self::accepts(message.as_ref()) {
            self.0.message(message);
        }
    }

    pub fn busy() -> bool {
        RENAMING.load(Ordering::Acquire) != 0 || !JOBS.lock().unwrap_or_else(|e| e.into_inner()).is_empty()
    }
}

impl Default for HostedFolders {
    fn default() -> Self {
        Self::new()
    }
}

pub fn standalone() {
    // A session or install from before the rename (Tabula) carries on.
    olo_xdg::legacy::adopt();
    let Ok(args) = std::env::args_os().skip(1).map(|arg| arg.into_string()).collect::<Result<Vec<_>, _>>() else {
        command_language();
        eprintln!("{}", olo_kit::words::tr("Tracker needs file names in UTF-8."));
        std::process::exit(2);
    };
    if requests_trash(&args) {
        command_language();
        if let Err(e) = olo_kit::tracker::send_trash(&args) {
            eprintln!("{e}");
            std::process::exit(1);
        }
        return;
    }
    if instance::forward(APP_ID, &args) {
        // The session's desktop, handed to a Tracker D-Bus started first
        // (as the file manager, `FILE_MANAGER_ARG`), which shows it now.
        // This process is the one the session looks after: it stays
        // while that one runs, so when that one goes the session starts
        // the desktop's Tracker again (gone at once, it was started
        // again and again, then left stopped).
        if args.iter().any(|a| a == "--desktop")
            && let Some(pid) = instance::running_pid(APP_ID)
        {
            instance::wait_for_exit(pid);
        }
        return;
    }
    // (Before any other thread: the few that read the text in pictures,
    // for Quick Look.)
    olo_preview::kit::at_start();
    olo_preview::audio::set_identity("Tracker", "olo-tracker");
    // (Tracker holds its folder windows, and reaches `rex://` through Rex.)
    olo_folder_view::set_holder(holder::Tracker { hosted: false });
    olo_folder_view::remote::set(olo_kit_base::tracker::RemoteScheme::Rex, holder::Rex);
    olo_kit::run_with_settings(APP_ID, move |app, initial| {
        olo_kit::tracker::listen_trash(olo_kit::proxy());
        olo_kit::menu::on_quit_shortcut(quit);
        instance::listen(APP_ID, olo_kit::proxy());
        // (What an emptying that never finished left hidden in the Trash —
        // Tracker killed, the power gone — is put back as this one starts:
        // off the window thread, and seen by whoever watches the Trash.)
        let _ = std::thread::Builder::new().name("trash-recover".into()).spawn(|| {
            let (back, kept) = ops::recover_trash(&fs::trash_dir());
            if back > 0 {
                tracing::info!("tracker: {back} items an emptying cut short left are back in the Trash");
            }
            for (name, dir) in &kept.items {
                tracing::warn!(item = ?name, stage = ?dir, "tracker: an item could not be put back in the Trash");
            }
            for (dir, error) in &kept.unreadable {
                tracing::warn!(folder = ?dir, error = %error, "tracker: could not read a Trash recovery folder");
            }
            if let Some(left) = ops::recovery_leftovers(&kept) {
                to_hub(ToHub::TrashRecoveryWarning(left));
            }
        });
        workspaces::follow();
        thumbs::init(olo_kit::proxy());
        let watcher = watch::Watcher::new(|changes| to_hub(ToHub::Changed(changes)));
        // Open the first folders with the Kit's settings. The watcher
        // takes over once it has read its own snapshot.
        let current = initial.unwrap_or_default();
        *OWN_WORKSPACE.lock().unwrap_or_else(|e| e.into_inner()) = current.tiling.app_workspace(APP_ID);
        olo_kit_base::settings::watch(|s| {
            if let Ok(mut u) = fs::UNGROUPED.lock() {
                *u = s.tiling.ungrouped_apps.clone();
            }
            *OWN_WORKSPACE.lock().unwrap_or_else(|e| e.into_inner()) = s.tiling.app_workspace(APP_ID);
            to_hub(ToHub::Deskbar(s.deskbar.spot(), s.deskbar.is_folded()));
            to_hub(ToHub::Settings(s.tracker))
        });
        let desktop_arg = args.iter().any(|a| a == "--desktop");
        desktop::set_deskbar(current.deskbar.spot(), current.deskbar.is_folded());
        let mut hub = Hub::new(current.tracker, watcher, Notifier::new(olo_kit::proxy(), "Tracker", "olo-tracker"));
        // DiskBackup, followed: its ticks (`backups`). Its state file is
        // written every 2 s while it backs up: looked at on the watch's
        // thread, the app told only when it went on or off or finished one.
        // Its state file only while it's set up (`backups::follow_state`).
        let following = Arc::new(Mutex::new(backups::set_up()));
        let backup_watch: Arc<OnceLock<olo_kit::watch::Watch>> = Arc::new(OnceLock::new());
        // What it shows told now, before the watch can tell anything newer,
        // and each later look read and told under `was`'s lock, so none
        // older comes after a newer one. (It had been read before the watch
        // and told after it, a newer state the watch had told then put back:
        // Astra's review, 2026-11-29.)
        let first = backups::state();
        to_hub(ToHub::Backup(first.0, first.1));
        let was = Arc::new(Mutex::new(first));
        let tell = move || {
            let mut was = was.lock().unwrap_or_else(|e| e.into_inner());
            let now = backups::state();
            if *was != now {
                *was = now;
                to_hub(ToHub::Backup(now.0, now.1));
            }
        };
        let followed_now = *following.lock().unwrap_or_else(|e| e.into_inner());
        let paths = std::iter::once(olo_protocol::diskbackup::Settings::path()).chain(followed_now.then(olo_protocol::diskbackup::State::path));
        let (kept, follows, told) = (backup_watch.clone(), following.clone(), tell.clone());
        let watch = olo_kit::watch::watch(paths, move |_| {
            if let Some(w) = kept.get() {
                backups::follow_state(w, &follows);
            }
            told();
        });
        // (Tracker's for as long as it runs. Set up or not, or its state
        // changed, since they were looked at, before the watch was kept
        // here: caught up with.)
        if let Some(w) = watch {
            let _ = backup_watch.set(w);
        }
        if let Some(w) = backup_watch.get() {
            backups::follow_state(w, &following);
        }
        tell();
        std::mem::forget(backup_watch);
        // What each window keeps, as one state: its folder windows as they
        // are, how many Find windows, what's selected on the desktop.
        olo_kit::on_upgrade(|windows| {
            let mut saved = Saved { hidden: hidden(), folders: Vec::new(), find: 0, desktop_selected: Vec::new(), desktop: SHOWS_DESKTOP.load(Ordering::Acquire) };
            for w in windows.iter().filter_map(|s| serde_json::from_str::<SavedWindow>(s).ok()) {
                match w {
                    SavedWindow::Folder(f) => saved.folders.push(f),
                    SavedWindow::Find => saved.find += 1,
                    SavedWindow::Desktop(selected) => saved.desktop_selected = selected,
                }
            }
            serde_json::to_string(&saved).ok()
        });
        olo_kit::on_move_window(move_window);
        // A file operation under way: the new version waits for it.
        olo_kit::upgrade_waits_while(HostedFolders::busy);
        let restored = olo_kit::restored_state().and_then(|s| serde_json::from_str::<Saved>(&s).ok());
        // (A desktop role acquired by a forwarded `--desktop` is kept
        // across the upgrade, though the re-executed arguments only say
        // how this Tracker was started.)
        let desktop = desktop_arg || restored.as_ref().is_some_and(|s| s.desktop);
        let file_manager = desktop || args.iter().any(|a| a == FILE_MANAGER_ARG);
        if desktop {
            hub.open_desktop(restored.as_ref().map(|s| s.desktop_selected.clone()).unwrap_or_default());
        }
        // The desktop doesn't quit: Deskbar offers no Quit for it, and an
        // agent's `QuitApp` leaves it running, logged. Ending it would take
        // the desktop away for the session to start again; closing its
        // folder windows instead is Close All, which an agent can ask for
        // by name. Asked of a Tracker showing no desktop (D-Bus's file
        // manager), its folder windows close and it quits, as any app's.
        // (Set here, decided when asked: a file manager is given the
        // desktop later, by `--desktop`.)
        olo_kit::on_quit_requested(app, |_| quit());
        if file_manager {
            // (Started by D-Bus for the name alone: it stays to answer.)
            olo_kit::stay_resident();
            // Other programs' "show in folder", while the desktop's Tracker
            // runs, or one D-Bus started for it (`filemanager`).
            let proxy = olo_kit::proxy();
            let _ = std::thread::Builder::new().name("tracker-filemanager".into()).spawn(move || {
                let reveal = move |paths| {
                    proxy.send(ToHub::RevealPaths(paths));
                };
                match filemanager::serve(reveal) {
                    Ok((_conn, ours)) => {
                        if !ours {
                            tracing::info!("tracker: {} is another program's for now: waiting for it", filemanager::NAME);
                        }
                        loop {
                            std::thread::park();
                        }
                    }
                    Err(e) => tracing::info!("tracker: not serving {}: {e}", filemanager::NAME),
                }
            });
        }
        match restored {
            Some(saved) => hub.restore(saved),
            None => hub.handle_args(&args),
        }
        olo_kit::message_handler(app, move |message, _| hub.message(message));
    });
}

#[cfg(test)]
mod reveal_tests {
    use super::*;

    /// One request's files are one selection in their folder's window, on
    /// this computer and on a Rex host alike, and a folder asked for
    /// itself opens once beside them.
    #[test]
    fn a_requests_files_are_one_selection_in_each_folder() {
        let file = |folder: &str, name: &str| Found::File { folder: folder.into(), file: Path::new(folder).join(name) };
        let shows = Shows::of([
            file("/home/ada/Papers", "Untitled.txt"),
            file("rex://dev-box/home/dev/src", "Cargo.toml"),
            Found::Folder("/home/ada/Letters".into()),
            file("/home/ada/Papers", "Budget.txt"),
            file("rex://dev-box/home/dev/src", "README.md"),
        ]);
        let paths = |folder: &str, names: &[&str]| (PathBuf::from(folder), names.iter().map(|n| Path::new(folder).join(n)).collect::<Vec<_>>());
        assert_eq!(shows.folders, [paths("/home/ada/Papers", &["Untitled.txt", "Budget.txt"]), paths("rex://dev-box/home/dev/src", &["Cargo.toml", "README.md"]), paths("/home/ada/Letters", &[])]);
    }

    /// A file asked for twice, or once more through a link to its folder,
    /// is asked of its window once. (Asked twice, the window selected one
    /// row for two paths and kept waiting for the second: the next change
    /// in the folder selected the file again, over what the person had
    /// selected since.)
    #[test]
    fn a_file_asked_for_twice_is_selected_once() {
        let scratch = crate::test_dir::new("reveal-");
        let real = scratch.path().join("Papers");
        std::fs::create_dir(&real).unwrap();
        std::fs::write(real.join("Budget.txt"), "words").unwrap();
        let link = scratch.path().join("Papers link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let asked = [real.join("Budget.txt"), link.join("Budget.txt"), real.join("Budget.txt")];
        let shows = Shows::of(asked.iter().map(|path| found(path, false)));
        let real = real.canonicalize().unwrap();
        assert_eq!(shows.folders, [(real.clone(), vec![real.join("Budget.txt")])]);
    }

    #[test]
    fn a_missing_local_file_is_reported_but_a_dangling_link_can_still_be_shown() {
        let scratch = crate::test_dir::new("reveal-gone-");
        let folder = scratch.path().canonicalize().unwrap();
        let missing = folder.join("report.txt");
        let link = folder.join("reference");
        std::os::unix::fs::symlink(&missing, &link).unwrap();
        let shows = Shows::of([found(&missing, false), found(&link, false)]);
        assert_eq!(shows.nothing, [fs::display_path(&missing)]);
        assert_eq!(shows.folders, [(folder, vec![link])]);
    }

    /// A request read after a newer one leaves the folders the newer one
    /// selected in as they are, and out of its acts (a later part's
    /// too, and one a newer request selected in between its parts)
    /// unless it asked for the folder itself, and still shows the rest
    /// of what it asked for and what it couldn't show, its parts on Rex
    /// hosts too. A newer request for a folder
    /// alone selects nothing, so it holds nothing back.
    #[test]
    fn an_older_request_read_late_still_shows_what_no_newer_one_has() {
        let (papers, letters, notes, src) = (PathBuf::from("/home/ada/Papers"), PathBuf::from("/home/ada/Letters"), PathBuf::from("/home/ada/Notes"), PathBuf::from("rex://dev-box/home/dev/src"));
        let files = |folder: &Path, names: &[&str]| (folder.to_owned(), names.iter().map(|n| folder.join(n)).collect::<Vec<_>>());
        let mut reveals = Reveals::default();
        let older = reveals.ask();
        let newer = reveals.ask();
        let newest = reveals.ask();
        // The newer request is read first: Budget.txt in Papers.
        let shown = reveals.take(newer, Shows { folders: vec![files(&papers, &["Budget.txt"])], ..Shows::default() }, true);
        assert_eq!(shown.folders, [files(&papers, &["Budget.txt"])]);
        // The newest one found nothing: that takes nothing from the older.
        let gone = Shows { nothing: vec!["rex://dev-box/home/dev/gone.txt".into()], ..Shows::default() };
        assert_eq!(reveals.take(newest, gone, true).nothing, ["rex://dev-box/home/dev/gone.txt"]);
        // The older one's paths on this computer: Papers stays as the newer
        // one left it, Letters is shown, and so are Notes, asked for
        // itself, and a path it couldn't show.
        let far = PathBuf::from("rex://far-box/notes.txt");
        let file = |folder: &Path, name: &str| Found::File { folder: folder.to_owned(), file: folder.join(name) };
        let read = [
            file(&papers, "Untitled.txt"),
            file(&letters, "Council.txt"),
            Found::Nothing("/home/ada/Gone.txt".into()),
            Found::Folder(notes.clone()),
            file(&src, "Cargo.toml"),
            Found::Unreachable(far.clone()),
        ];
        let here = Shows { act: Shows::act_of(&read[..4]), ..Shows::of(read[..4].iter().cloned()) };
        let shown = reveals.take(older, here, false);
        assert_eq!(
            (shown.folders, shown.nothing, shown.act),
            (vec![files(&letters, &["Council.txt"]), files(&notes, &[])], vec!["/home/ada/Gone.txt".to_owned()], vec![(letters.clone(), false), (notes.clone(), true)])
        );
        // A newer request selects in Letters and Notes before the older
        // one's host answers.
        let between = reveals.ask();
        reveals.take(between, Shows { folders: vec![files(&letters, &["Draft.txt"]), files(&notes, &["Ideas.txt"])], ..Shows::default() }, true);
        // Then its files on a host, which no newer request has touched,
        // as an act of all it read: Papers and Letters left out of it,
        // Notes kept, since the older request asked for it itself.
        let hosts = Shows { act: Shows::act_of(&read), ..Shows::of(read[4..].iter().cloned()) };
        let shown = reveals.take(older, hosts, true);
        assert_eq!((shown.folders, shown.act), (vec![files(&src, &["Cargo.toml"]), files(&far, &[])], vec![(notes.clone(), true), (src.clone(), false), (far.clone(), true)]));
        // A newer request for Papers itself, read first, opens it and
        // changes no selection, so the older request's Budget.txt is still
        // selected there.
        let file = reveals.ask();
        let folder = reveals.ask();
        assert_eq!(reveals.take(folder, Shows { folders: vec![files(&papers, &[])], ..Shows::default() }, true).folders, [files(&papers, &[])]);
        assert_eq!(reveals.take(file, Shows { folders: vec![files(&papers, &["Budget.txt"])], ..Shows::default() }, true).folders, [files(&papers, &["Budget.txt"])]);
    }
}
