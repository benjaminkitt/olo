//! A File value names a choice made in this window. Only the worker
//! knows the path. A new revision starts with an empty table of choices.

mod activity;
mod capture;
mod folders;

#[cfg(test)]
pub(crate) use activity::snapshot_at;

use std::{
    collections::HashMap,
    io::{self, Read},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, Ordering},
        mpsc,
    },
};

use olo_kit::{
    WindowHandle,
    file_panel::{self, Answer, FilePanel, PanelResult, PanelView},
    files::{
        Identity,
        entry::{Entry, System},
    },
};
use otalk_runtime::{DesktopRequest, Files};

const MAX_TEXT: u64 = 16 * 1024 * 1024;
const MAX_FILES: usize = 128;

struct PendingPermission {
    handle: WindowHandle<olo_kit::widgets::Alert>,
    activity_epoch: Option<u64>,
}

#[derive(Clone, Default)]
pub(crate) struct Cancellation {
    parent: Option<olo_kit::WindowId>,
    pub(crate) stop: Arc<AtomicBool>,
    pub(crate) stop_desktop: Arc<AtomicBool>,
    panel: Arc<Mutex<Option<WindowHandle<PanelView>>>>,
    permission: Arc<Mutex<Option<PendingPermission>>>,
    pub(crate) surface: Arc<AtomicU32>,
    server: Arc<Mutex<Option<std::os::unix::net::UnixStream>>>,
}

impl Cancellation {
    pub(crate) fn bind_window(&mut self, cx: &olo_kit::WindowCx) {
        self.parent = Some(cx.window_id());
        self.surface.store(cx.surface_id().unwrap_or_default(), Ordering::Relaxed);
    }

    pub(crate) fn cancel(&self) {
        self.stop.store(true, Ordering::Relaxed);
        self.close_desktop();
    }

    // Close native prompts before waiting for the worker. The VM still
    // gets to finish the current turn and handle the close event.
    pub(crate) fn close_desktop(&self) {
        self.stop_desktop.store(true, Ordering::Release);
        if let Ok(mut stream) = self.server.lock()
            && let Some(server) = stream.take()
        {
            let _ = server.shutdown(std::net::Shutdown::Both);
        }
        if let Ok(mut permission) = self.permission.lock()
            && let Some(question) = permission.take()
        {
            question.handle.close();
        }
        if let Ok(mut panel) = self.panel.lock()
            && let Some(handle) = panel.take()
        {
            handle.close();
        }
    }
}

#[derive(Clone)]
pub(crate) struct Choices {
    pub(crate) remembered: olo_kit::app_access::RememberedAccess,
    app: String,
    pub(crate) live_clock: bool,
    grants: Arc<Mutex<HashMap<String, Grant>>>,
    folders: Arc<Mutex<folders::Folders>>,
    activity: Arc<Mutex<activity::Samples>>,
    capture: Arc<Mutex<capture::Preview>>,
    pub(crate) used_desktop: Arc<AtomicBool>,
    cancel: Cancellation,
    private: bool,
}

struct Grant {
    entry: Entry,
    read: Option<Identity>,
    write: bool,
    readable: bool,
}

impl Choices {
    pub(crate) fn new(cancel: Cancellation) -> Self {
        Self {
            remembered: Default::default(),
            live_clock: false,
            app: String::new(),
            grants: Arc::default(),
            folders: Arc::default(),
            activity: Arc::default(),
            capture: Arc::default(),
            used_desktop: Arc::default(),
            cancel,
            private: false,
        }
    }

    pub(crate) fn for_app(mut self, app: &str) -> Self {
        self.app = app.to_owned();
        self
    }

    pub(crate) fn preview(&self, token: &str) -> Option<Arc<olo_kit::RenderImage>> {
        self.capture.lock().ok()?.preview(token)
    }

    pub(crate) fn private(mut self, private: bool) -> Self {
        self.private = private;
        self
    }

    // Only this worker waits. The panel has its own looper and a Cancel
    // button. Closing the document also stops any panel it opened.
    fn choose(&self, title: &str, panel: FilePanel) -> Result<Answer, String> {
        // The panel is a separate window. It cannot inherit this
        // window's protected tree and would publish suggested names.
        if self.private {
            return Err("File panels are unavailable in private windows.".to_owned());
        }
        let closed = || self.cancel.stop_desktop.load(Ordering::Acquire) || self.cancel.stop.load(Ordering::Acquire);
        let cancelled = file_panel::cancelled(&panel);
        if closed() {
            return Ok(cancelled);
        }
        let parent = self.cancel.parent.ok_or("The file panel closed.")?;
        let (send, receive) = mpsc::channel();
        let handle = file_panel::show_over(parent, title.to_owned(), panel, move |answer| {
            let _ = send.send(answer);
        });
        {
            let mut pending = self.cancel.panel.lock().map_err(|_| "The file panel stopped.")?;
            if closed() {
                handle.close();
                return Ok(cancelled);
            }
            *pending = Some(handle);
        }
        let answer = receive.recv().map_err(|_| "The file panel closed.".to_owned());
        self.cancel.panel.lock().map_err(|_| "The file panel stopped.")?.take();
        if closed() { Ok(cancelled) } else { answer }
    }

    pub(crate) fn opened(&self, path: &Path) -> Result<String, String> {
        let entry = Entry::open_to_read(path).map_err(|e| e.to_string())?.ok_or("The file no longer exists.")?;
        let file = entry.read_file().map_err(|e| e.to_string())?;
        let read = Identity::of(&file.metadata().map_err(|e| e.to_string())?);
        self.grant(Grant { entry, read: Some(read), write: false, readable: true })
    }

    fn destination(&self, path: &Path, replacing: Option<Identity>) -> Result<String, String> {
        let entry = if replacing.is_none() {
            Entry::leaf(path.parent().ok_or("Choose a folder.")?, path.file_name().ok_or("Choose a file name.")?).map_err(|e| e.to_string())?
        } else {
            Entry::open(path).map_err(|e| e.to_string())?.ok_or("The selected folder no longer exists.")?
        };
        self.grant(Grant { entry, read: replacing, write: true, readable: false })
    }

    pub(crate) fn export(&mut self, name: &str, bytes: &[u8]) -> Result<bool, String> {
        let Some(file) = self.choose_place(name)? else { return Ok(false) };
        if self.cancel.stop.load(Ordering::Relaxed) {
            return Ok(false);
        }
        self.grants.lock().map_err(|_| "The file panel stopped.")?.get_mut(&file).ok_or("Choose a destination.")?.save(bytes)?;
        Ok(true)
    }

    fn grant(&self, grant: Grant) -> Result<String, String> {
        let mut random = [0; 16];
        getrandom::fill(&mut random).map_err(|e| e.to_string())?;
        let token = u128::from_be_bytes(random);
        let name = format!("{token:032x}/{}", grant.entry.name().to_string_lossy());
        let mut grants = self.grants.lock().map_err(|_| "The file panel stopped.")?;
        if grants.len() >= MAX_FILES {
            return Err("Close this window before opening more files.".into());
        }
        grants.insert(name.clone(), grant);
        Ok(name)
    }
}

impl Files for Choices {
    fn desktop_clock(&self) -> Option<i64> {
        if !self.live_clock {
            return None;
        }
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).ok()?;
        i64::try_from(now.as_millis()).ok()
    }

    fn desktop(&mut self, request: DesktopRequest) -> Result<String, String> {
        request.validate()?;
        if self.cancel.stop.load(Ordering::Acquire) {
            return Ok(String::new());
        }
        let mut scope = self.clone();
        scope.cancel.stop = self.cancel.stop_desktop.clone();
        if scope.cancel.stop.load(Ordering::Acquire) {
            return Ok(String::new());
        }
        match request {
            DesktopRequest::Browse(cursor) => folders::browse(&mut scope, &cursor, false),
            DesktopRequest::Usage(cursor) => folders::browse(&mut scope, &cursor, true),
            DesktopRequest::FileAction(item, command) => folders::file_action(&mut scope, &item, &command),
            DesktopRequest::Activity => activity::snapshot(&mut scope),
            DesktopRequest::Capture { window, border, pointer, delay } => capture::take(&mut scope, window, border, pointer, delay),
        }
    }

    fn choose_files(&mut self) -> Result<Vec<String>, String> {
        let answer = self.choose("Open", FilePanel::open(PathBuf::new()).multiple())?;
        let paths = match answer.result {
            PanelResult::Chosen(path) => vec![path],
            PanelResult::Several(paths) => paths,
            PanelResult::Cancelled => return Ok(Vec::new()),
        };
        paths.iter().map(|p| self.opened(p)).collect()
    }

    fn choose_place(&mut self, name: &str) -> Result<Option<String>, String> {
        let name = Path::new(name).file_name().and_then(|s| s.to_str()).unwrap_or("Untitled");
        let answer = self.choose("Save", FilePanel::save(PathBuf::new(), name))?;
        match answer.result {
            PanelResult::Chosen(path) => self.destination(&path, answer.replacing).map(Some),
            _ => Ok(None),
        }
    }

    fn read_text(&mut self, file: &str) -> Result<Option<String>, String> {
        let grants = self.grants.lock().map_err(|_| "The file panel stopped.")?;
        let grant = grants.get(file).ok_or("Choose this file in the Open panel first.")?;
        if !grant.readable {
            return Ok(None);
        }
        let Some(expected) = grant.read else { return Ok(None) };
        let f = match grant.entry.read_file() {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.to_string()),
        };
        let before = Identity::of(&f.metadata().map_err(|e| e.to_string())?);
        if before != expected {
            // The selected version is gone. The app may offer Save As,
            // but this grant still cannot replace the new version.
            return Ok(None);
        }
        if before.size > MAX_TEXT {
            return Err("The file exceeds the 16 MiB text limit.".into());
        }
        let mut text = String::new();
        match (&f).take(MAX_TEXT + 1).read_to_string(&mut text) {
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::InvalidData => return Ok(None),
            Err(e) => return Err(e.to_string()),
        }
        if text.len() as u64 != before.size || Identity::of(&f.metadata().map_err(|e| e.to_string())?) != before {
            return Ok(None);
        }
        Ok(Some(text))
    }

    fn save_text(&mut self, text: &str, file: &str) -> Result<Option<String>, String> {
        let mut grants = self.grants.lock().map_err(|_| "The file panel stopped.")?;
        let grant = grants.get_mut(file).filter(|g| g.write).ok_or("Choose a file in the Save panel first.")?;
        if self.cancel.stop.load(Ordering::Relaxed) {
            return Err("Save was cancelled.".into());
        }
        Ok(grant.save(text.as_bytes()).err())
    }
}

impl Grant {
    fn save(&mut self, text: &[u8]) -> Result<(), String> {
        if text.len() as u64 > MAX_TEXT {
            return Err("The document exceeds the 16 MiB text limit.".into());
        }
        let mut draft = self.entry.draft(0o600).map_err(|e| e.to_string())?;
        draft.write(text).map_err(|e| e.to_string())?;
        let mode = if self.read.is_some() { self.entry.mode().map_err(|e| e.to_string())?.map(|m| m & 0o777) } else { None };
        let saved = draft.seal(mode).map_err(|e| e.to_string())?;
        let result = match self.read {
            Some(old) => self.entry.replace(draft, &old, &System),
            None => self.entry.put_new(draft, &System),
        };
        result.map_err(|_| "Couldn’t save this version. Check the file on disk or choose a new name.")?;
        self.read = Some(saved);
        self.readable = true;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn denied_and_cancelled_operations_leave_unrelated_drafts_intact() {
        let mut files = Choices::new(Cancellation::default()).private(true);
        for request in
            [DesktopRequest::Capture { window: false, border: false, pointer: false, delay: 0 }, DesktopRequest::Activity, DesktopRequest::Usage(String::new()), DesktopRequest::Browse(String::new())]
        {
            let answer = files.desktop(request).unwrap();
            let status: serde_json::Value = serde_json::from_str(&answer).unwrap();
            assert!(!status["error"].as_str().unwrap_or_default().is_empty(), "{answer}");
            assert!(!files.used_desktop.load(Ordering::Acquire));
        }
        let mut files = files.private(false);
        files.cancel.close_desktop();
        assert!(files.desktop(DesktopRequest::Activity).unwrap().is_empty());
        assert!(files.choose_files().unwrap().is_empty());
        assert!(files.choose_place("Draft").unwrap().is_none());
        assert!(files.cancel.panel.lock().unwrap().is_none());
        assert!(!files.used_desktop.load(Ordering::Acquire));
        assert!(!files.cancel.stop.load(Ordering::Acquire));
    }

    #[test]
    fn only_the_file_confirmed_in_the_save_panel_can_be_replaced() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("notes.onote");
        let mut files = Choices::new(Cancellation::default());
        let dest = files.destination(&path, None).unwrap();
        assert!(!dest.contains(root.path().to_str().unwrap()));
        assert_eq!(files.save_text("α", &dest).unwrap(), None);
        let read = files.opened(&path).unwrap();
        assert_eq!(files.read_text(&read).unwrap().as_deref(), Some("α"));
        assert!(files.save_text("β", &read).is_err());
        assert!(Choices::new(Cancellation::default()).read_text(&dest).is_err());
        assert_eq!(files.save_text("β", &dest).unwrap(), None);
        std::fs::write(&path, "another editor").unwrap();
        assert!(files.read_text(&read).unwrap().is_none());
        assert!(files.read_text(&dest).unwrap().is_none());
        assert!(files.save_text("γ", &dest).unwrap().is_some());
        assert_eq!(std::fs::read_to_string(path).unwrap(), "another editor");
    }
}
