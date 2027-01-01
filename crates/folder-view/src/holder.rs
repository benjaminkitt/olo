//! The app that holds folder views: what a view asks of it ([`FolderAsk`],
//! on the app's looper: opening windows, every job that changes files,
//! Undo, Quick Look…), and what it shows of an item that isn't the view's
//! own (a thumbnail, a backup's mark, an archive's commands, an AppImage's
//! icon), each nothing where the app has none. Given once as the app
//! starts ([`set_holder`]): Tracker's sends each ask to its hub.

use std::{
    path::{Path, PathBuf},
    sync::OnceLock,
};

use olo_kit::Menu;

use crate::{PendingRemoteSave, SavedFolder, ViewMode, fs::Entry, thumbs};

/// A file job a view asks for (the app runs it on a worker, with progress
/// and Stop).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobKind {
    Copy,
    Move,
    Duplicate,
    Trash,
    /// Put items in the Trash back where they came from.
    Restore,
    EmptyTrash,
    /// Permanently delete remote items (confirmed first).
    Delete,
}

/// Files offered to a pane whose holder copies them to another host.
pub enum IncomingFiles {
    Paths(Vec<PathBuf>),
    /// Cut, to be moved: copied there, checked, then put in this computer's Trash.
    Cut(Vec<PathBuf>),
    Named {
        name: String,
        data: Vec<u8>,
    },
}

/// What a folder view (or what it shares with the app) asks of the app.
pub enum FolderAsk {
    /// A window said what it shows now ([`crate::publish`]).
    Told(u64),
    Closed(u64),
    /// A folder, in its window (brought forward, or opened); `from`: the
    /// folder of the window it was opened in, where its Back goes.
    Open {
        path: PathBuf,
        from: Option<PathBuf>,
    },
    /// A folder, in folder window `win` (it was opened there: a link found
    /// a folder as it was opened, `fs::open_files`); in a window of its
    /// own if that one's gone. `select`: the item in it to select (Show in Folder, from a
    /// Find window's result on a host).
    GoIn {
        win: u64,
        path: PathBuf,
        select: Option<PathBuf>,
    },
    /// Another window, always: on a folder, shown this way (None: as
    /// Preferences has it).
    NewWindow(PathBuf, Option<ViewMode>),
    /// Show a path: a folder opens (`.1`: its parent does, with it
    /// selected); anything else is selected in its folder's window.
    Reveal(PathBuf, bool),
    /// View ▸ Show Navigator toggled in a window.
    ToggleNavigator,
    GetInfo(Vec<Entry>),
    Find,
    /// Go to File or Folder, asked in a window on this folder.
    GoTo(PathBuf),
    /// A name edited in place, taken (`win`: the folder window it was
    /// edited in, which selects it under its new name).
    Rename {
        win: Option<u64>,
        path: PathBuf,
        name: String,
    },
    /// A file operation, run in the background.
    Job {
        kind: JobKind,
        sources: Vec<PathBuf>,
        dest: Option<PathBuf>,
        origin: Option<u64>,
    },
    /// A copy from this desktop, with the displayed location, exact drop
    /// destination and its host's connection ([`Holder::connection_of`])
    /// captured at the time of the paste or drop.
    Incoming {
        win: u64,
        from: PathBuf,
        dest: PathBuf,
        connection: Option<u64>,
        files: IncomingFiles,
    },
    /// A clipboard paste or content drop into a remote `rex://` folder, run as
    /// a tracked background job with live progress and Stop support (zero UI copy).
    RemoteSave {
        dir: PathBuf,
        save: PendingRemoteSave,
        origin: Option<u64>,
    },
    /// Made there and then (a new folder, a paste, links), under this name
    /// for Undo.
    Made(String, Vec<crate::fs::Created>),
    /// Edit ▸ Undo (false) or Redo, asked in a window.
    UndoRedo(bool, Option<u64>),
    /// Show Hidden Files, on or off (every window).
    Hidden,
    ReloadAll,
    /// Refresh these paths on the worker even if their files did not change.
    Reread(Vec<PathBuf>),
    /// Something every window shows changed (the places): shown again.
    Refresh,
    /// Space / ⌘Y in a window: its selection in Quick Look, or Quick
    /// Look closed.
    QuickLook(u64),
    /// This item of a window's, in Quick Look (it stepped there).
    Look(u64, Entry),
    /// An archive, looked into in a window of its own.
    OpenArchive(PathBuf),
    /// Something to tell the person, from a worker.
    Said(String),
    Quit,
}

/// The app that holds folder views.
pub trait Holder: Send + Sync + 'static {
    /// A local folder hosted by another app keeps separate view preferences.
    fn hosted(&self) -> bool {
        false
    }

    /// A folder and its secondary windows have the same command source.
    /// In a hosted session the native menus belong to the user.
    fn accepts_file_command(&self, invoked: bool) -> bool {
        !invoked || !self.hosted()
    }

    /// Send job results and directory changes to the child view itself.
    fn register(&self, _id: u64, _to: olo_kit::Messenger<crate::folder::FolderMsg>) {}

    /// Takes what a view asks, on the app's looper.
    fn ask(&self, ask: FolderAsk);

    /// A local rename can finish after another edit of the same name.
    /// Tracker returns the attempt number with its reply.
    fn rename_local(&self, win: u64, path: PathBuf, name: String, _attempt: u64) {
        self.ask(FolderAsk::Rename { win: Some(win), path, name });
    }
    /// The item selected for Edit Name can change before the worker runs.
    fn rename_listed(&self, win: u64, path: PathBuf, name: String, attempt: u64, _expected: Option<(u64, u64)>, _edits_label: bool) {
        self.rename_local(win, path, name, attempt);
    }
    /// A Rex reply belongs to the edit that sent it.
    fn rename_remote(&self, win: u64, path: PathBuf, name: String, _attempt: u64) {
        self.ask(FolderAsk::Rename { win: Some(win), path, name });
    }

    /// Opening a second folder can finish after the user has switched projects or windows.
    /// A holder that groups views can put the new one beside its source.
    fn open_from(&self, _win: u64, path: PathBuf, from: Option<PathBuf>) {
        self.ask(FolderAsk::Open { path, from });
    }
    /// A folder window's state for an upgrade, as the app keeps its windows'
    /// (`View::save_state`).
    fn saved(&self, folder: SavedFolder) -> Option<String>;
    /// The listed file made small ([`thumbs::of`]).
    fn thumb(&self, _entry: &Entry, _of: thumbs::Of, _px: u32, _scale: f32) -> Option<thumbs::Thumb> {
        None
    }
    /// Get Info asks for project facts on a worker for a local file.
    fn project_summary(&self, _entry: &Entry, _cancel: &std::sync::atomic::AtomicBool) -> Option<std::sync::Arc<str>> {
        None
    }
    /// How many thumbnails have been made ([`thumbs::made`]).
    fn thumbs_made(&self) -> u64 {
        0
    }
    /// Whether backups are on (DiskBackup's marks shown).
    fn backups_on(&self) -> bool {
        false
    }
    /// Whether the file at `path` is backed up as it is now.
    fn backed_up(&self, _path: &Path) -> bool {
        false
    }
    /// Older versions of `path` shown (File ▸ Older Versions…).
    fn older_versions(&self, _path: &Path) {}
    /// The archive commands for what's selected, added to `menu`.
    fn archive_items(&self, menu: Menu, _entries: &[Entry]) -> Menu {
        menu
    }
    /// An archive command chosen: whether it was one.
    fn archive_command(&self, _command: &str, _selected: Vec<PathBuf>, _dir: PathBuf, _origin: u64) -> bool {
        false
    }
    /// An item's own icon, where it carries one (an AppImage's).
    fn app_icon(&self, _entry: &Entry) -> Option<&'static str> {
        None
    }
    /// What Copy of `paths` puts on the clipboard, or Cut (`cut`: the items as the view shows
    /// them, each to be told from another that has its name by the time it is pasted), where
    /// the app offers them its own way (a host's items, as a promise other apps claim): none,
    /// as files.
    fn clip_of(&self, _paths: &[PathBuf], _cut: Option<&[Entry]>) -> Option<olo_kit_base::clipboard::Clip> {
        None
    }
    /// Which connection of its host remote folder `dir` is on now: another once its host's
    /// address leads to another computer. What is asked of a folder and answered later is
    /// that connection's alone.
    fn connection_of(&self, _dir: &Path) -> Option<u64> {
        None
    }
    /// Types a drag of `paths` offers besides the files (a host's items' promise).
    fn drag_extra(&self, _paths: &[PathBuf]) -> Vec<(String, std::sync::Arc<[u8]>)> {
        Vec::new()
    }
    /// A command of a pane's own app (`upload`), chosen in pane `win`.
    fn pane_command(&self, _win: u64, _command: &str) {}
}

/// Before an app gives its own (and in tests): asks go nowhere.
struct Nobody;

impl Holder for Nobody {
    fn ask(&self, _: FolderAsk) {}

    fn saved(&self, _: SavedFolder) -> Option<String> {
        None
    }
}

static HOLDER: OnceLock<Box<dyn Holder>> = OnceLock::new();

/// The app holding the views, given once as it starts.
pub fn set_holder(holder: impl Holder) {
    let _ = HOLDER.set(Box::new(holder));
}

/// The app holding the views (one whose asks go nowhere, before one is
/// given).
pub fn holder() -> &'static dyn Holder {
    HOLDER.get().map_or(&Nobody, |h| &**h)
}

/// Asks the app ([`Holder::ask`]).
pub fn ask(ask: FolderAsk) {
    holder().ask(ask);
}

/// What views ask of the app in tests, by path: each job's destination,
/// each remote save's folder, each thing made and each file to reread.
#[cfg(test)]
pub(crate) mod asked {
    use std::{
        path::{Path, PathBuf},
        sync::Mutex,
    };

    use super::{FolderAsk, Holder, SavedFolder};

    static ASKED: Mutex<Vec<(&str, PathBuf)>> = Mutex::new(Vec::new());

    pub struct Edit {
        path: PathBuf,
        name: String,
        pub attempt: u64,
        pub expected: Option<(u64, u64)>,
    }

    static RENAMES: Mutex<Vec<Edit>> = Mutex::new(Vec::new());

    pub fn take_edit(path: &Path) -> Option<Edit> {
        let mut sent = RENAMES.lock().unwrap_or_else(|e| e.into_inner());
        let at = sent.iter().position(|e| e.path == path)?;
        Some(sent.remove(at))
    }

    pub fn take_rename(path: &Path) -> Option<(String, u64)> {
        take_edit(path).map(|e| (e.name, e.attempt))
    }

    struct Recorder;

    impl Holder for Recorder {
        fn rename_local(&self, _: u64, path: PathBuf, name: String, attempt: u64) {
            RENAMES.lock().unwrap_or_else(|e| e.into_inner()).push(Edit { path, name, attempt, expected: None });
        }

        fn rename_listed(&self, _: u64, path: PathBuf, name: String, attempt: u64, expected: Option<(u64, u64)>, _edits_label: bool) {
            RENAMES.lock().unwrap_or_else(|e| e.into_inner()).push(Edit { path, name, attempt, expected });
        }

        fn rename_remote(&self, win: u64, path: PathBuf, name: String, attempt: u64) {
            self.rename_local(win, path, name, attempt);
        }

        fn ask(&self, ask: FolderAsk) {
            let mut asked = ASKED.lock().unwrap_or_else(|e| e.into_inner());
            match ask {
                FolderAsk::Job { dest: Some(dest), .. } => asked.push(("job", dest)),
                FolderAsk::RemoteSave { dir, .. } => asked.push(("remote save", dir)),
                FolderAsk::Made(_, items) => asked.extend(items.into_iter().map(|(path, _)| ("made", path))),
                FolderAsk::Reread(paths) => asked.extend(paths.into_iter().map(|p| ("reread", p))),
                _ => {}
            }
        }

        fn saved(&self, _: SavedFolder) -> Option<String> {
            None
        }
    }

    /// Records what views ask from now on (the holder in every test after).
    pub fn record() {
        super::set_holder(Recorder);
    }

    /// What has been asked for in or into `dir`.
    pub fn into(dir: &Path) -> Vec<&'static str> {
        ASKED.lock().unwrap_or_else(|e| e.into_inner()).iter().filter(|(_, p)| p.starts_with(dir)).map(|(what, _)| *what).collect()
    }
}

/// What of the app's the views show, by the names they had in Tracker.
pub(crate) mod backups {
    use std::path::Path;

    pub fn on() -> bool {
        super::holder().backups_on()
    }

    pub fn backed_up(path: &Path) -> bool {
        super::holder().backed_up(path)
    }

    pub fn older_versions(path: &Path) {
        super::holder().older_versions(path);
    }
}

pub(crate) mod archives {
    use std::path::PathBuf;

    use olo_kit::Menu;

    use crate::fs::Entry;

    pub fn menu_items(menu: Menu, entries: &[Entry]) -> Menu {
        super::holder().archive_items(menu, entries)
    }

    pub fn command(command: &str, selected: Vec<PathBuf>, dir: PathBuf, origin: u64) -> bool {
        super::holder().archive_command(command, selected, dir, origin)
    }
}

pub(crate) mod appimages {
    use crate::fs::Entry;

    pub fn icon(e: &Entry) -> Option<&'static str> {
        super::holder().app_icon(e)
    }
}
