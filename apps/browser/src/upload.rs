//! The picker owns the selection. The renderer gets read-only handles
//! for the chosen files. Folder uploads include only relative paths.

use crate::{Browser, Msg, next_id, session};
use olo_browser_engine::{Action, FileDrop, Identity, MAX_UPLOADS};
use olo_kit::{
    Cx, DragAction, DropAccept, DropOffer, Dropped, LocalWindow, Pixels, Point, agent,
    file_panel::{self, FilePanel, Filter, PanelResult, PanelView},
    widgets::{Alert, open_alert},
    words::{count, tr},
};
use std::{
    fs::{File, Metadata},
    io::{self, Read},
    os::{fd::AsRawFd, unix::fs::MetadataExt},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Picker {
    Single,
    Multiple,
    Folder,
}

enum Stage {
    Opening,
    Choosing(LocalWindow<PanelView>),
    Scanning,
    Confirming(Selection, Option<LocalWindow<Alert>>),
    Copying(u8),
}

pub struct Upload {
    // A later picker can reuse an engine request number. Give callbacks
    // from our panels and workers a fresh ID on every selection.
    id: u64,
    tab: Identity,
    document: u64,
    request: u64,
    drop_at: Option<FileDrop>,
    picker: Picker,
    origin: String,
    stage: Stage,
    cancelled: Arc<AtomicBool>,
}

impl Drop for Upload {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Release);
    }
}

/// The one HTML file in a dropped URI list. A drag's own list of paths
/// leaves out what is on another computer, so count the URIs again here.
fn dropped_page(list: &[u8]) -> Option<url::Url> {
    let mut uris = std::str::from_utf8(list).ok()?.lines().map(str::trim).filter(|line| !line.is_empty() && !line.starts_with('#'));
    let uri = uris.next()?;
    if uris.next().is_some() {
        return None;
    }
    session::page_of(uri)
}

struct Source {
    name: String,
    file: File,
    info: Metadata,
}

impl Source {
    fn check(&self) -> io::Result<()> {
        let stamp = |m: &Metadata| (m.len(), m.mtime(), m.mtime_nsec(), m.ctime(), m.ctime_nsec());
        if stamp(&self.file.metadata()?) != stamp(&self.info) {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(())
    }
}

#[derive(Default)]
pub struct Selection {
    sources: Vec<Source>,
    total: u64,
    name_bytes: usize,
}

impl Selection {
    fn add(&mut self, name: String, fd: &File, info: Metadata) -> io::Result<()> {
        if self.sources.len() == MAX_UPLOADS {
            return Err(io::ErrorKind::FileTooLarge.into());
        }
        // Leave room for JSON escaping and the rest of the command.
        self.name_bytes += name.len();
        if self.name_bytes > 30_000 || name.chars().any(char::is_control) || !info.is_file() {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        self.total = self.total.checked_add(info.len()).ok_or(io::ErrorKind::InvalidInput)?;
        // Open only a regular file. A FIFO or a device must never be
        // opened for reading, even if the directory entry changed.
        let file = File::open(format!("/proc/self/fd/{}", fd.as_raw_fd()))?;
        self.sources.push(Source { name, file, info });
        Ok(())
    }
}

fn check_cancelled(cancelled: &AtomicBool) -> io::Result<()> {
    if cancelled.load(Ordering::Acquire) || crate::capture::locked() {
        return Err(io::ErrorKind::Interrupted.into());
    }
    Ok(())
}

fn folder_name(name: &str) -> io::Result<()> {
    // Keep the recipient readable and each path component unambiguous
    // when another system interprets backslashes as separators.
    if name.len() > 255
        || name.starts_with('.')
        || name.contains('\\')
        || name.chars().any(|c| c.is_control() || matches!(c, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}'))
    {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    Ok(())
}

// Walk by descriptor. Keep the selected files open across the question
// so a rename cannot substitute a different tree while the user decides.
fn folder_files(root: &Path, cancelled: &AtomicBool) -> io::Result<Selection> {
    use rustix::fs::{Dir, Mode, OFlags, ResolveFlags, openat2};
    fn walk(dir: &File, prefix: &str, files: &mut Selection, remaining: &mut usize, depth: usize, cancelled: &AtomicBool) -> io::Result<()> {
        if depth > 128 {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        for entry in Dir::read_from(dir)? {
            check_cancelled(cancelled)?;
            let entry = entry?;
            let name = entry.file_name();
            if name.to_bytes() == b"." || name.to_bytes() == b".." {
                continue;
            }
            *remaining = remaining.checked_sub(1).ok_or(io::ErrorKind::InvalidInput)?;
            if name.to_bytes().starts_with(b".") {
                continue;
            }
            let fd = File::from(openat2(dir, name, OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC, Mode::empty(), ResolveFlags::BENEATH | ResolveFlags::NO_XDEV | ResolveFlags::NO_SYMLINKS)?);
            let info = fd.metadata()?;
            if !info.is_dir() && !info.is_file() {
                continue;
            }
            let name = name.to_str().map_err(|_| io::ErrorKind::InvalidInput)?;
            folder_name(name)?;
            let path = format!("{prefix}/{name}");
            if path.len() >= 4096 {
                return Err(io::ErrorKind::InvalidInput.into());
            }
            if info.is_dir() {
                let pinned = File::open(format!("/proc/self/fd/{}", fd.as_raw_fd()))?;
                walk(&pinned, &path, files, remaining, depth + 1, cancelled)?;
            } else {
                files.add(path, &fd, info)?;
            }
        }
        Ok(())
    }
    check_cancelled(cancelled)?;
    let name = root.file_name().and_then(|name| name.to_str()).ok_or(io::ErrorKind::InvalidInput)?;
    folder_name(name)?;
    let dir = File::from(openat2(rustix::fs::CWD, root, OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC, Mode::empty(), ResolveFlags::NO_SYMLINKS)?);
    let mut files = Selection::default();
    let mut remaining = 4096;
    walk(&dir, name, &mut files, &mut remaining, 1, cancelled)?;
    files.sources.sort_unstable_by(|a, b| a.name.cmp(&b.name));
    Ok(files)
}

fn chosen_files(paths: Vec<PathBuf>, cancelled: &AtomicBool) -> io::Result<Selection> {
    use rustix::fs::{Mode, OFlags, open};
    let mut files = Selection::default();
    for path in paths {
        check_cancelled(cancelled)?;
        let name = path.file_name().and_then(|name| name.to_str()).ok_or(io::ErrorKind::InvalidInput)?;
        let fd = File::from(open(&path, OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC, Mode::empty())?);
        files.add(name.to_owned(), &fd, fd.metadata()?)?;
    }
    Ok(files)
}

fn snapshot(files: Selection, drop_at: Option<FileDrop>, scratch: impl Fn() -> io::Result<File>, mut progress: impl FnMut(u64, u64) -> io::Result<()>) -> io::Result<Action> {
    // The renderer can map this snapshot even if another program later
    // truncates the original. Keep the write handle here on the worker.
    let mut handles = Vec::new();
    let mut names = Vec::new();
    let mut done = 0;
    for mut source in files.sources {
        progress(done, files.total)?;
        source.check()?;
        let mut copy = scratch()?;
        let mut remaining = source.info.len();
        while remaining > 0 {
            // Budget for the full logical size, including sparse files.
            // Other writers can consume space while we copy.
            let space = rustix::fs::fstatvfs(&copy)?;
            let available = space.f_bavail.saturating_mul(space.f_frsize);
            let reserve = (space.f_blocks.saturating_mul(space.f_frsize) / 100).min(64 * 1024 * 1024);
            if available.saturating_sub(reserve) < files.total - done {
                return Err(io::ErrorKind::StorageFull.into());
            }
            let chunk = remaining.min(1024 * 1024);
            if io::copy(&mut source.file.by_ref().take(chunk), &mut copy)? != chunk {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            remaining -= chunk;
            done += chunk;
            progress(done, files.total)?;
        }
        source.check()?;
        copy.set_modified(source.info.modified()?)?;
        let read = File::open(format!("/proc/self/fd/{}", copy.as_raw_fd()))?;
        handles.push(read.into());
        names.push(source.name);
    }
    Ok(Action::Files { names, handles, drop_at })
}

fn panel(accepts: Vec<String>, picker: Picker) -> FilePanel {
    let home = std::env::home_dir().unwrap_or_default();
    let dir = olo_xdg::user_dir("DOCUMENTS").unwrap_or(home);
    if picker == Picker::Folder {
        return FilePanel::folder(dir);
    }
    let mut open = FilePanel::open(dir);
    let mut allowed = Filter::new(tr("Requested files"));
    for item in accepts {
        let item = item.to_ascii_lowercase();
        if let Some((group, kind)) = item.split_once('/') {
            if group.bytes().all(|b| b.is_ascii_alphanumeric()) && kind.bytes().all(|b| b.is_ascii_alphanumeric() || b".*+-".contains(&b)) {
                allowed.types.push(item);
            }
        } else {
            let extension = item.trim_start_matches('.');
            if !extension.is_empty() && extension.bytes().all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b)) {
                allowed.globs.push(format!("*.{extension}"));
            }
        }
    }
    if !allowed.globs.is_empty() || !allowed.types.is_empty() {
        open = open.filters(vec![allowed, Filter::new(tr("All files")).glob("*")], 0);
    }
    if picker == Picker::Multiple { open.multiple() } else { open }
}

impl Browser {
    pub fn preparing_files(&self) -> Option<u8> {
        match &self.upload.as_ref()?.stage {
            Stage::Scanning | Stage::Confirming(_, None) => Some(0),
            Stage::Copying(percent) => Some(*percent),
            _ => None,
        }
    }

    pub fn picker_closed(&mut self, tab: Identity, request: u64, cx: &mut Cx<Self>) {
        if self.upload.as_ref().is_some_and(|u| u.drop_at.is_none() && (u.tab, u.request) == (tab, request)) {
            self.cancel_upload(cx);
        }
    }

    pub fn cancel_upload(&mut self, cx: &mut Cx<Self>) {
        if let Some(upload) = self.upload.take() {
            match &upload.stage {
                Stage::Choosing(panel) => panel.close(cx),
                Stage::Confirming(_, Some(alert)) => alert.close(cx),
                _ => {}
            }
            if upload.drop_at.is_none()
                && let Some(tab) = self.tabs.iter().find(|tab| tab.id == upload.tab)
            {
                let _ = tab.post(&self.profile, upload.request, Action::Files { names: Vec::new(), handles: Vec::new(), drop_at: None });
            }
            cx.invalidate();
        }
    }

    /// The tab a dropped HTML file opens in. A web page takes a drop as
    /// files for its site (`drop_target`), so no tab does both.
    fn open_target(&self) -> Option<String> {
        let tab = self.tab();
        let ready = self.shown && self.panel.is_none() && self.prompt.is_none() && self.upload.is_none() && !crate::capture::locked();
        let settled = tab.pending_url.is_none() && !tab.hung && tab.state.certificate_error.is_none();
        let opens = tab.start_page() || tab.error.is_some() || (settled && (tab.state.error_document || tab.committed.starts_with("file:")));
        (ready && opens).then(|| format!("open:{}:{}", tab.surface, tab.generation))
    }

    fn drop_target(&self) -> Option<String> {
        let tab = self.tab();
        if !self.showing_page()
            || !tab.visible_frame
            || tab.state.loading
            || self.upload.is_some()
            || crate::capture::locked()
            || tab.state.error_document
            || tab.pending_url.is_some()
            || tab.state.document_serial == 0
            || !(tab.committed.starts_with("https://") || tab.committed.starts_with("http://"))
        {
            return None;
        }
        Some(format!("{}:{}:{}:{}", tab.surface, tab.generation, tab.state.document_space, tab.state.document_serial))
    }

    pub fn file_offer(&self, offer: &DropOffer, at: Point<Pixels>) -> Option<DropAccept> {
        if !offer.copy || !offer.has("text/uri-list") {
            return None;
        }
        let target = if let Some(target) = self.open_target() {
            let [path] = offer.paths.as_slice() else { return None };
            session::page_at(path)?;
            target
        } else {
            self.drop_position(at)?;
            self.drop_target()?
        };
        Some(DropAccept { target, mime: "text/uri-list".into(), action: DragAction::Copy, allow_copy: false })
    }

    pub fn offer_files(&mut self, dropped: Dropped, cx: &mut Cx<Self>) {
        if dropped.action != DragAction::Copy || dropped.mime != "text/uri-list" || dropped.data.len() > 128 * 1024 {
            return;
        }
        if self.open_target().as_ref() == Some(&dropped.target) {
            if let Some(url) = dropped_page(&dropped.data) {
                cx.activate_window();
                self.navigate(url.into(), cx);
            }
            return;
        }
        if self.drop_target().as_ref() != Some(&dropped.target) || self.tab().origin().is_empty() {
            return;
        }
        let Some((x, y)) = self.drop_position(dropped.position) else { return };
        // A URI list is a suggestion from another client. Only Open in
        // Browser's own panel can give this document access to a file.
        let Ok(text) = std::str::from_utf8(&dropped.data) else { return };
        let mut paths = Vec::new();
        for line in text.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')) {
            let Some(path) = url::Url::parse(line).ok().and_then(|url| url.to_file_path().ok()) else { return };
            if paths.len() >= MAX_UPLOADS || path.file_name().and_then(|name| name.to_str()).is_none() {
                return;
            }
            paths.push(path);
        }
        let Some(dir) = paths.first().and_then(|path| path.parent()).map(ToOwned::to_owned) else { return };
        if paths.iter().any(|path| path.parent() != Some(&dir)) {
            return;
        }
        let state = &self.tab().state;
        let target = FileDrop { space: state.document_space, serial: state.document_serial, x, y };
        cx.activate_window();
        self.start_upload(next_id(), self.tab().origin(), Some(target), Picker::Multiple, move || FilePanel::open(dir).multiple().preselect(paths), cx);
    }

    pub fn choose_files(&mut self, index: usize, request: u64, origin: String, picker: Picker, accepts: Vec<String>, cx: &mut Cx<Self>) {
        if self.selected != index || !self.showing_page() || !cx.is_window_active() || self.upload.is_some() || self.file_panel_open(cx) || crate::capture::locked() {
            let _ = self.tabs[index].post(&self.profile, request, Action::Files { names: Vec::new(), handles: Vec::new(), drop_at: None });
            return;
        }
        self.start_upload(request, origin, None, picker, move || panel(accepts, picker), cx);
    }

    fn start_upload(&mut self, request: u64, origin: String, drop_at: Option<FileDrop>, picker: Picker, open: impl FnOnce() -> FilePanel + Send + 'static, cx: &mut Cx<Self>) {
        let id = next_id();
        self.upload = Some(Upload { id, tab: self.tab().id, document: self.tab().generation, request, drop_at, picker, origin: origin.clone(), stage: Stage::Opening, cancelled: Arc::default() });
        // The site comes from the active document in Hub. Never shorten
        // the host or hide the port to make a recipient fit the panel.
        if origin.len() > 270 || (origin != "file://" && !url::Url::parse(&origin).is_ok_and(|url| matches!(url.scheme(), "http" | "https") && url.origin().ascii_serialization() == origin)) {
            return self.cancel_upload(cx);
        }
        let message = if picker == Picker::Folder { olo_kit::tr!("Share the files in this folder and its subfolders with {}", origin) } else { olo_kit::tr!("Share files with {}", origin) };
        cx.work(move || open().message(message), move |panel| Msg::FilePanel(id, Box::new(panel)));
    }

    fn current_upload(&mut self, id: u64, cx: &mut Cx<Self>) -> Option<&mut Upload> {
        let upload = self.upload.as_ref().filter(|u| u.id == id)?;
        if !self.showing_page() || self.file_panel_open(cx) || (self.tab().id, self.tab().generation) != (upload.tab, upload.document) || crate::capture::locked() {
            self.cancel_upload(cx);
            return None;
        }
        self.upload.as_mut()
    }

    pub fn show_files(&mut self, id: u64, panel: FilePanel, cx: &mut Cx<Self>) {
        let Some(upload) = self.current_upload(id, cx) else { return };
        let title = if upload.picker == Picker::Folder { tr("Choose a Folder") } else { tr("Choose Files") };
        if upload.drop_at.is_none() && !cx.is_window_active() {
            return self.cancel_upload(cx);
        }
        let target = cx.messenger();
        let Some(handle) = file_panel::show_here(cx, title, panel, move |answer| {
            let paths = match answer.result {
                PanelResult::Chosen(file) => vec![file],
                PanelResult::Several(files) => files,
                PanelResult::Cancelled => vec![],
            };
            target.send(Msg::ChosenFiles(id, paths));
        }) else {
            return self.cancel_upload(cx);
        };
        if self.profile.private || !self.profile.agent {
            handle.with(cx, |window| agent::protect(window, true));
        }
        self.upload.as_mut().unwrap().stage = Stage::Choosing(handle);
    }

    pub fn files(&mut self, id: u64, paths: Vec<PathBuf>, cx: &mut Cx<Self>) {
        let Some(upload) = self.current_upload(id, cx) else { return };
        upload.stage = Stage::Scanning;
        let picker = upload.picker;
        if paths.is_empty() || (picker != Picker::Multiple && paths.len() != 1) {
            return self.cancel_upload(cx);
        }
        if paths.len() > MAX_UPLOADS {
            self.status = olo_kit::tr!("Choose up to {} files at a time.", MAX_UPLOADS);
            return self.cancel_upload(cx);
        }
        let cancelled = upload.cancelled.clone();
        self.status.clear();
        cx.invalidate();
        cx.work(
            move || match picker {
                Picker::Folder => folder_files(&paths[0], &cancelled),
                _ => chosen_files(paths, &cancelled),
            },
            move |result| Msg::ScannedFiles(id, result),
        );
    }

    pub fn scanned_files(&mut self, id: u64, result: io::Result<Selection>, cx: &mut Cx<Self>) {
        let Some(upload) = self.current_upload(id, cx) else { return };
        let files = match result {
            Ok(files) => files,
            Err(error) => {
                self.status = match (upload.picker, error.kind()) {
                    (Picker::Folder, io::ErrorKind::FileTooLarge) => olo_kit::tr!("Choose a folder with up to {} files.", MAX_UPLOADS),
                    (Picker::Folder, io::ErrorKind::InvalidInput) => tr("This folder is too large or has unsupported file names.").into(),
                    _ => tr("Browser couldn’t open the selected files.").into(),
                };
                return self.cancel_upload(cx);
            }
        };
        if upload.picker != Picker::Folder {
            return self.copy_files(id, files, cx);
        }
        if files.sources.is_empty() {
            self.status = tr("This folder has no visible files to share.").into();
            return self.cancel_upload(cx);
        }
        upload.stage = Stage::Confirming(files, None);
        self.show_folder_confirmation(cx);
    }

    pub fn show_folder_confirmation(&mut self, cx: &mut Cx<Self>) {
        // The panel answers before Browser regains focus. A slow scan
        // can also finish after the user switches to another application.
        let Some(upload) = &self.upload else { return };
        if !matches!(upload.stage, Stage::Confirming(_, None)) || !cx.is_window_active() {
            return;
        }
        let id = upload.id;
        let protect = self.profile.private || !self.profile.agent;
        let Some(upload) = self.current_upload(id, cx) else { return };
        let Stage::Confirming(files, window) = &mut upload.stage else { return };
        let Some((root, _)) = files.sources.first().and_then(|s| s.name.split_once('/')) else { return self.cancel_upload(cx) };
        let question = olo_kit::tr!("Share files from “{}” with {}?", root, format!("\n{}", upload.origin));
        let detail =
            count(files.sources.len() as u64, "The selection contains one file. Browser skips hidden files and links.", "The selection contains {n} files. Browser skips hidden files and links.");
        let target = cx.messenger();
        let Some(alert) = open_alert(cx, "Upload Folder", "warning", &format!("{question}\n\n{detail}"), &["Upload Folder", "Cancel"], move |answer, _| {
            target.send(Msg::ConfirmFolder(id, *answer == Some(0)));
        }) else {
            return self.cancel_upload(cx);
        };
        if protect {
            alert.with(cx, |window| agent::protect(window, true));
        }
        *window = Some(alert);
        cx.invalidate();
    }

    pub fn confirm_folder(&mut self, id: u64, share: bool, cx: &mut Cx<Self>) {
        let Some(upload) = self.current_upload(id, cx) else { return };
        let Stage::Confirming(files, Some(_)) = &mut upload.stage else { return };
        if !share {
            return self.cancel_upload(cx);
        }
        let files = std::mem::take(files);
        self.copy_files(id, files, cx);
    }

    fn copy_files(&mut self, id: u64, files: Selection, cx: &mut Cx<Self>) {
        let upload = self.upload.as_mut().unwrap();
        upload.stage = Stage::Copying(0);
        let at = upload.drop_at;
        let cancelled = upload.cancelled.clone();
        let target = cx.messenger();
        cx.invalidate();
        cx.work(
            move || {
                let mut last = 0;
                snapshot(files, at, olo_xdg::scratch_file, |done, total| {
                    check_cancelled(&cancelled)?;
                    let percent = ((done as u128 * 100) / total.max(1) as u128) as u8;
                    if percent > last && percent < 100 {
                        last = percent;
                        target.send(Msg::PreparingFiles(id, percent));
                    }
                    Ok(())
                })
            },
            move |result| Msg::Upload(id, result),
        );
    }

    pub fn upload_progress(&mut self, id: u64, percent: u8, cx: &mut Cx<Self>) {
        if let Some(upload) = self.upload.as_mut().filter(|u| u.id == id)
            && let Stage::Copying(progress) = &mut upload.stage
        {
            *progress = percent;
            cx.invalidate();
        }
    }

    pub fn upload_ready(&mut self, id: u64, result: io::Result<Action>, cx: &mut Cx<Self>) {
        let Some(upload) = self.current_upload(id, cx) else { return };
        let request = upload.request;
        let action = match result {
            Ok(action) => action,
            Err(error) => {
                self.status = match error.kind() {
                    io::ErrorKind::StorageFull => tr("Browser needs more disk space to prepare these files."),
                    io::ErrorKind::InvalidData | io::ErrorKind::UnexpectedEof => tr("A selected file changed. Choose the files again."),
                    _ => tr("Browser couldn’t open the selected files."),
                }
                .into();
                return self.cancel_upload(cx);
            }
        };
        self.upload = None;
        cx.invalidate();
        let _ = self.tab().post(&self.profile, request, action);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::window_test;
    use olo_kit::View;
    use std::{fs, os::unix::fs::symlink};

    #[test]
    fn a_folder_swap_during_confirmation_cannot_substitute_files() {
        use rustix::fs::{CWD, Mode, mkfifoat};
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("Survey");
        let other = dir.path().join("Private");
        for path in [root.join("East"), root.join(".notes"), other.join("East")] {
            fs::create_dir_all(path).unwrap();
        }
        fs::write(root.join("East/map"), b"selected").unwrap();
        fs::write(root.join(".draft"), b"draft").unwrap();
        fs::write(root.join(".notes/map"), b"notes").unwrap();
        fs::write(other.join("East/map"), b"private").unwrap();
        symlink(&other, root.join("West")).unwrap();
        mkfifoat(CWD, root.join("pipe"), Mode::RUSR).unwrap();

        let files = folder_files(&root, &AtomicBool::default()).unwrap();
        fs::rename(&root, dir.path().join("Moved")).unwrap();
        symlink(&other, &root).unwrap();
        assert!(folder_files(&root, &AtomicBool::default()).is_err());
        let Action::Files { names, mut handles, .. } = snapshot(files, None, || tempfile::tempfile_in(dir.path()), |_, _| Ok(())).unwrap() else { unreachable!() };
        assert_eq!(names, ["Survey/East/map"]);
        let mut text = String::new();
        File::from(handles.pop().unwrap()).read_to_string(&mut text).unwrap();
        assert_eq!(text, "selected");
    }

    #[test]
    fn editing_one_file_during_confirmation_withholds_the_whole_folder() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("Survey");
        fs::create_dir(&root).unwrap();
        fs::write(root.join("a"), b"ridge").unwrap();
        fs::write(root.join("b"), b"creek").unwrap();
        let files = folder_files(&root, &AtomicBool::default()).unwrap();
        // Keep the size the same, even on filesystems with coarse timestamps.
        fs::write(root.join("b"), b"river").unwrap();
        File::open(root.join("b")).unwrap().set_modified(std::time::UNIX_EPOCH).unwrap();
        let result = snapshot(files, None, || tempfile::tempfile_in(dir.path()), |_, _| Ok(()));
        assert!(matches!(result, Err(e) if e.kind() == io::ErrorKind::InvalidData));
    }

    #[test]
    fn an_unsafe_or_oversized_folder_never_delivers_a_partial_selection() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("Survey");
        fs::create_dir(&root).unwrap();
        let scan = || folder_files(&root, &AtomicBool::default());
        for i in 0..MAX_UPLOADS {
            File::create(root.join(i.to_string())).unwrap();
        }
        assert!(scan().is_ok());
        for name in [".private", "Maps\u{202e}", "Maps\u{2028}with example.org", "Maps\\East"] {
            let unsafe_root = dir.path().join(name);
            fs::rename(&root, &unsafe_root).unwrap();
            assert!(folder_files(&unsafe_root, &AtomicBool::default()).is_err(), "{name:?}");
            fs::rename(&unsafe_root, &root).unwrap();
        }
        File::create(root.join("extra")).unwrap();
        assert!(matches!(scan(), Err(e) if e.kind() == io::ErrorKind::FileTooLarge));
    }

    #[test]
    fn cancelling_an_upload_while_copying_withholds_every_file() {
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("note.txt");
        let second = dir.path().join("survey.csv");
        fs::write(&first, b"note").unwrap();
        File::create(&second).unwrap().set_len(2 << 20).unwrap();
        let result = snapshot(
            chosen_files(vec![first, second], &AtomicBool::default()).unwrap(),
            None,
            || tempfile::tempfile_in(dir.path()),
            |done, total| {
                if done > 4 && done < total {
                    return Err(io::ErrorKind::Interrupted.into());
                }
                Ok(())
            },
        );
        assert!(matches!(result, Err(error) if error.kind() == io::ErrorKind::Interrupted));
    }

    #[test]
    fn upload_delivers_only_the_chosen_file_even_if_its_path_changes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("report.txt");
        fs::write(&path, b"selected").unwrap();
        let pick = |path| snapshot(chosen_files(vec![path], &AtomicBool::default())?, None, || tempfile::tempfile_in(dir.path()), |_, _| Ok(()));
        let Action::Files { names, mut handles, .. } = pick(path.clone()).unwrap() else { unreachable!() };
        fs::write(&path, b"changed").unwrap();
        fs::rename(&path, dir.path().join("moved")).unwrap();
        fs::write(&path, b"replacement").unwrap();
        let mut file = fs::File::from(handles.pop().unwrap());
        let mut content = String::new();
        file.read_to_string(&mut content).unwrap();
        assert_eq!(content, "selected");
        assert_eq!(names, ["report.txt"]);
        assert!(file.set_len(0).is_err());
        let link = dir.path().join("link");
        symlink(&path, &link).unwrap();
        assert!(pick(link).is_err());
        assert!(pick(dir.path().into()).is_err());
    }

    /// A web page takes a dropped file as an upload, never as a page to
    /// open. The drag's own paths leave out another computer's file.
    #[test]
    fn one_dropped_html_file_opens_and_anything_else_stays_out() {
        let Some(opened) = window_test::open("upload::tests::one_dropped_html_file_opens_and_anything_else_stays_out") else { return };
        const RIDGE: &str = "file:///srv/Field%20notes/ridge.html";
        let drop = |committed: &'static str, stopped: bool, uris: &'static [&'static str]| {
            opened.with(move |browser, cx| {
                browser.perform("new-tab", cx);
                let tab = browser.tab_mut();
                tab.committed = committed.into();
                tab.requested = !committed.is_empty() && !stopped;
                tab.error = stopped.then_some(crate::tabs::PageError::Stopped);
                let paths = uris.iter().filter_map(|uri| url::Url::parse(uri).ok()?.to_file_path().ok()).collect();
                let offer = DropOffer { types: vec!["text/uri-list".into()], copy: true, paths, ..DropOffer::default() };
                let at = Point::default();
                let accept = browser.drop_over(Some(&offer), at, cx)?;
                let data = uris.join("\r\n").into_bytes();
                browser.dropped(Dropped { target: accept.target, mime: accept.mime, data, action: accept.action, position: at, types: offer.types, from_us: false }, cx);
                Some(browser.tab().pending_url.clone())
            })
        };
        let opens = Some(Some(RIDGE.to_owned()));
        assert_eq!(drop("", false, &[RIDGE]), opens, "the Start Page");
        assert_eq!(drop("file:///srv/south.html", false, &[RIDGE]), opens, "a local page");
        assert_eq!(drop("https://example.org/", true, &[RIDGE]), opens, "a page that stopped");
        // Refused while the drag is still over the window.
        assert_eq!(drop("https://example.org/", false, &[RIDGE]), None, "a web page");
        for uris in [&[RIDGE, "file:///srv/south.html"][..], &["file:///srv/notes.txt"], &["file://other-host/srv/ridge.html"], &["https://example.org/ridge.html"], &[]] {
            assert_eq!(drop("", false, uris), None, "{uris:?}");
        }
        // The drag showed one path. The list it dropped names two files.
        assert_eq!(drop("", false, &[RIDGE, "file://other-host/srv/south.html"]), Some(None));
        opened.close();
    }
}
