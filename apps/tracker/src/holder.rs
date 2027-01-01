//! Tracker as the app that holds its folder windows (`olo-folder-view`):
//! what a window asks goes to the hub's looper ([`ToHub::Asked`]); its
//! thumbnails, DiskBackup's marks, the archive commands and AppImages'
//! icons are Tracker's; `rex://` paths are reached through Olo Rex
//! (`rex.rs`, as it is).

use std::{
    path::{Path, PathBuf},
    sync::atomic::AtomicBool,
};

use olo_folder_view::{
    FolderAsk, Holder, SavedFolder,
    remote::{HostInfo, HostState, ListResult, Remote, StatResult},
    thumbs::{Of, Thumb},
};
use olo_kit::Menu;
use olo_kit_base::tracker::RexPath;

use crate::{Entry, SavedWindow, ToHub, appimages, archives, backups, ops::CancelWake, rex, thumbs};

pub struct Tracker {
    pub hosted: bool,
}

impl Holder for Tracker {
    fn hosted(&self) -> bool {
        self.hosted
    }

    fn register(&self, id: u64, to: olo_kit::Messenger<olo_folder_view::folder::FolderMsg>) {
        crate::to_hub(ToHub::Pane(id, to));
    }

    fn ask(&self, ask: FolderAsk) {
        crate::to_hub(ToHub::Asked(ask));
    }

    fn rename_local(&self, win: u64, path: PathBuf, name: String, attempt: u64) {
        crate::to_hub(ToHub::EditName { win, path, name, attempt, expected: None, edits_label: None });
    }

    fn rename_listed(&self, win: u64, path: PathBuf, name: String, attempt: u64, expected: Option<(u64, u64)>, edits_label: bool) {
        crate::to_hub(ToHub::EditName { win, path, name, attempt, expected: expected.filter(|_| !self.hosted), edits_label: Some(edits_label) });
    }

    fn rename_remote(&self, win: u64, path: PathBuf, name: String, attempt: u64) {
        crate::to_hub(ToHub::EditName { win, path, name, attempt, expected: None, edits_label: None });
    }

    fn saved(&self, folder: SavedFolder) -> Option<String> {
        serde_json::to_string(&SavedWindow::Folder(folder)).ok()
    }

    fn thumb(&self, entry: &Entry, of: Of, px: u32, scale: f32) -> Option<Thumb> {
        thumbs::of(entry, of, px, scale)
    }

    fn project_summary(&self, entry: &Entry, cancel: &AtomicBool) -> Option<std::sync::Arc<str>> {
        thumbs::summary(entry).or_else(|| crate::projects::summary(&entry.path, entry.kind, cancel).map(Into::into))
    }

    fn thumbs_made(&self) -> u64 {
        thumbs::made()
    }

    fn backups_on(&self) -> bool {
        backups::on()
    }

    fn backed_up(&self, path: &Path) -> bool {
        backups::backed_up(path)
    }

    fn older_versions(&self, path: &Path) {
        backups::older_versions(path);
    }

    fn archive_items(&self, menu: Menu, entries: &[Entry]) -> Menu {
        archives::menu_items(menu, entries)
    }

    fn archive_command(&self, command: &str, selected: Vec<PathBuf>, dir: PathBuf, origin: u64) -> bool {
        archives::command(command, selected, dir, origin)
    }

    fn app_icon(&self, entry: &Entry) -> Option<&'static str> {
        appimages::icon(entry)
    }
}

/// Olo Rex's hosts, for the windows' `rex://` paths.
pub struct Rex;

impl Remote for Rex {
    fn hosts(&self) -> Result<Vec<HostInfo>, String> {
        rex::hosts()
    }

    fn host_state(&self, host: &str) -> HostState {
        rex::host_state(host)
    }

    fn list(&self, at: &RexPath, hidden: bool) -> Result<ListResult, String> {
        rex::list(at, hidden)
    }

    fn list_cancellable(&self, at: &RexPath, hidden: bool, cancel: &AtomicBool, wake: Option<&CancelWake>) -> Result<ListResult, String> {
        rex::list_cancellable(at, hidden, cancel, wake)
    }

    fn stat(&self, at: &RexPath) -> Result<StatResult, String> {
        rex::stat(at)
    }

    fn stat_cancellable(&self, at: &RexPath, cancel: &AtomicBool, wake: Option<&CancelWake>) -> Result<StatResult, String> {
        rex::stat_cancellable(at, cancel, wake)
    }

    fn mkdir(&self, at: &RexPath, unique: bool) -> Result<(RexPath, Option<Entry>), String> {
        rex::mkdir(at, unique)
    }

    fn rename(&self, from: &RexPath, to: &RexPath, unique: bool) -> Result<RexPath, String> {
        rex::rename(from, to, unique)
    }

    fn write_file(&self, at: &RexPath, unique: bool, bytes: &[u8]) -> Result<RexPath, String> {
        rex::write_file(at, unique, bytes)
    }

    fn read_to_cache(&self, at: &RexPath) -> Result<PathBuf, String> {
        rex::read_to_cache(at)
    }
}
