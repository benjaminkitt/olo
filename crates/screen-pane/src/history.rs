//! What was done on each screen: every action `olo-screen` takes on it
//! (as it was asked, what it matched or where it went, how it went and how
//! long it took), one JSON object a line in
//! `$XDG_STATE_HOME/olo/screens/NAME/actions.jsonl`, appended as each one
//! ends. It outlives the screen until cleared (`olo-screen history NAME
//! --clear`), and is kept under `MAX_BYTES` by dropping its oldest half.

use std::{
    collections::BTreeMap,
    ffi::CString,
    fs::File,
    io::{self, Read, Seek, SeekFrom, Write},
    os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd},
    os::unix::ffi::OsStrExt as _,
    os::unix::fs::MetadataExt as _,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};

pub use olo_screen_codec::history_files::{FillComplete, FillOutcome};

/// The commands that act on a screen (its history). Reads (`tree`,
/// `look`, `windows`, `menus`, `wait`) change nothing and are left out.
pub const ACTIONS: &[&str] = &[
    "start",
    "stop",
    "run",
    "browser",
    "take",
    "give",
    "click",
    "move",
    "down",
    "up",
    "drag",
    "scroll",
    "wheel",
    "key",
    "type",
    "set",
    "select",
    "scroll-to",
    "invoke",
    "focus",
    "close",
    "minimize",
    "zoom",
    "resize",
    "place",
];

/// The most a screen's history takes on disk.
const MAX_BYTES: u64 = (olo_screen_codec::history_files::MAX_ACTION_LOG_READ_BYTES / 2) as u64;

/// Stretches without an action longer than this don't count as the
/// screen being in use.
pub const IDLE_MS: u64 = 60_000;

/// One action on a screen.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Action {
    /// When it began (milliseconds since the epoch), and how long it took.
    pub at: u64,
    #[serde(default)]
    pub ms: u64,
    pub kind: String,
    /// Its arguments after the screen's name, as given.
    #[serde(default)]
    pub args: Vec<String>,
    /// Its answer: what it matched, where it clicked, the focus after.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<FillOutcome>,
}

impl Action {
    /// True when this entry is an index-preserving placeholder emitted by the
    /// host helper (`olo-rex-link screen history-stream`) for a recorded line
    /// that exceeded wire record limits (`{"at":0,"ms":0,"kind":"oversized","args":[]}`).
    /// Its 0-based index stays aligned with `--part`, while display and timing
    /// treat it as an action that cannot be shown.
    pub fn is_oversized(&self) -> bool {
        self.kind == "oversized" && self.at == 0 && self.ms == 0 && self.args.is_empty() && self.result.is_none() && self.error.is_none()
    }

    /// A line for people: the time, what was done, and what it found.
    pub fn line(&self) -> String {
        if self.is_oversized() {
            return "—  Action too large to show".to_owned();
        }
        let time = clock(self.at);
        if let Some(outcome) = self.outcome {
            let status = match outcome {
                FillOutcome::Completed(_) => "Dispatched.",
                FillOutcome::Refused(reason) => reason.words(),
            };
            return format!("{time}  fill  {}  {status}", self.actor.as_deref().unwrap_or_default());
        }
        let args = self.args.iter().map(|a| if a.contains(' ') || a.is_empty() { format!("{a:?}") } else { a.clone() }).collect::<Vec<_>>().join(" ");
        let what = if args.is_empty() { self.kind.clone() } else { format!("{} {args}", self.kind) };
        let outcome = match (&self.error, self.matched()) {
            (Some(e), _) => format!("  ✗ {e}"),
            (None, Some(m)) => format!("  → {m}"),
            (None, None) => String::new(),
        };
        format!("{time}  {what}{outcome}  ({} ms)", self.ms)
    }

    /// What it found to act on, as `Role "name" at X,Y`.
    pub fn matched(&self) -> Option<String> {
        let m = self.result.as_ref()?.get("matched")?;
        let role = m.get("role").and_then(|r| r.as_str()).unwrap_or("");
        let name = m.get("name").and_then(|r| r.as_str()).unwrap_or("");
        let at = m.get("center").and_then(|c| Some((c.get(0)?.as_f64()?, c.get(1)?.as_f64()?)));
        Some(match at {
            Some((x, y)) => format!("{role} {name:?} at {x:.0},{y:.0}"),
            None => format!("{role} {name:?}"),
        })
    }

    /// Whether `text` is in it anywhere (its kind, arguments, what it
    /// matched, its error), regardless of case.
    pub fn mentions(&self, text: &str) -> bool {
        let t = text.to_lowercase();
        self.kind.to_lowercase().contains(&t)
            || self.args.iter().any(|a| a.to_lowercase().contains(&t))
            || self.matched().is_some_and(|m| m.to_lowercase().contains(&t))
            || self.error.as_ref().is_some_and(|e| e.to_lowercase().contains(&t))
    }
}

/// Root folder holding all local screens' histories (`$XDG_STATE_HOME/olo/screens`).
pub fn root() -> PathBuf {
    root_dir()
}

/// Root folder holding all local screens' histories (`$XDG_STATE_HOME/olo/screens`).
pub(crate) fn root_dir() -> PathBuf {
    crate::screens::state_screens_dir()
}

/// Whether screen `name` is one the lists show: its folder is there with
/// what makes it a screen in it, its actions or what it was started with
/// (`names_in`'s rule: a folder holding a title alone, left by a rename
/// of a name that names nothing, is no screen). Asked before an action is
/// recorded: recording writes its actions, and so makes a screen of it.
pub fn has(name: &str) -> bool {
    is_listed_in(&root_dir(), name)
}

/// [`has`], under `root`.
pub(crate) fn is_listed_in(root: &Path, name: &str) -> bool {
    open_screen_dir_fd(root, name).is_ok_and(|dfd| is_listed_directory(&dfd))
}

fn is_listed_directory(dfd: &OwnedFd) -> bool {
    is_regular_at(dfd, "actions.jsonl") || is_regular_at(dfd, "screen.json")
}

/// Open the configured screens `root` as a directory fd (`O_DIRECTORY | O_CLOEXEC`).
/// Every per-screen entry below `root` (`screens/NAME` and files inside it) is
/// opened via `openat(root_fd, ..., O_NOFOLLOW)` so no screen name can ever
/// follow a symlink or escape the configured root.
fn open_root_dir(root: &Path) -> Result<OwnedFd, std::io::Error> {
    let c = CString::new(root.as_os_str().as_bytes()).map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "invalid root path"))?;
    // SAFETY: `c` is a valid NUL-terminated path; returned fd is wrapped in `OwnedFd`.
    let fd = unsafe { libc::open(c.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC) };
    if fd < 0 { Err(std::io::Error::last_os_error()) } else { Ok(unsafe { OwnedFd::from_raw_fd(fd) }) }
}

/// Missing paths are checked from an opened parent. A dangling link is an
/// existing directory entry, even though opening through it returns ENOENT.
fn open_history_root_if_present(root: &Path) -> std::io::Result<Option<OwnedFd>> {
    let error = match open_root_dir(root) {
        Ok(fd) => return Ok(Some(fd)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => error,
        Err(error) => return Err(error),
    };
    let Some(leaf) = root.file_name() else { return Err(error) };
    let parent = root.parent().filter(|path| !path.as_os_str().is_empty()).unwrap_or(Path::new("."));
    let Some(parent) = open_history_root_if_present(parent)? else { return Ok(None) };
    let leaf = CString::new(leaf.as_bytes()).map_err(|_| std::io::ErrorKind::InvalidInput)?;
    let mut metadata = std::mem::MaybeUninit::<libc::stat>::uninit();
    // SAFETY: the parent and filename are valid and metadata is writable.
    if unsafe { libc::fstatat(parent.as_raw_fd(), leaf.as_ptr(), metadata.as_mut_ptr(), libc::AT_SYMLINK_NOFOLLOW) } == 0 {
        // It may have appeared since the first open. An unresolved link is
        // still an error when opened again.
        return open_root_dir(root).map(Some);
    }
    let error = std::io::Error::last_os_error();
    if error.kind() == std::io::ErrorKind::NotFound { Ok(None) } else { Err(error) }
}

/// Open screen `name`'s existing directory under `root` via `openat` with
/// `O_DIRECTORY | O_NOFOLLOW` so a symlink at `root/name` is rejected atomically.
pub(crate) fn open_screen_dir_fd(root: &Path, name: &str) -> Result<OwnedFd, String> {
    open_screen_dir_if_present(root, name)?.ok_or_else(|| format!("couldn't open screen folder {name:?}: {}", std::io::Error::from_raw_os_error(libc::ENOENT)))
}

/// An absent screen folder is established only relative to an opened root.
pub(crate) fn open_screen_dir_if_present(root: &Path, name: &str) -> Result<Option<OwnedFd>, String> {
    crate::screens::require_valid_name(name)?;
    let root_fd = open_root_dir(root).map_err(|e| format!("couldn't open screens folder: {e}"))?;
    open_screen_child(&root_fd, name)
}

fn open_screen_child(root_fd: &OwnedFd, name: &str) -> Result<Option<OwnedFd>, String> {
    let cname = CString::new(name).map_err(|_| format!("{name:?} can't name a screen"))?;
    // SAFETY: `root_fd` and `cname` are valid; `O_NOFOLLOW | O_DIRECTORY` refuses symlinks and non-dirs.
    let fd = unsafe { libc::openat(root_fd.as_raw_fd(), cname.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC) };
    if fd < 0 {
        let e = std::io::Error::last_os_error();
        if e.kind() == std::io::ErrorKind::NotFound {
            return Ok(None);
        }
        if e.raw_os_error() == Some(libc::ELOOP) || e.raw_os_error() == Some(libc::ENOTDIR) {
            return Err(format!("refusing to follow symlink or non-directory for screen {name:?}"));
        }
        return Err(format!("couldn't open screen folder {name:?}: {e}"));
    }
    // SAFETY: `fd >= 0` is a freshly opened owned descriptor.
    Ok(Some(unsafe { OwnedFd::from_raw_fd(fd) }))
}

/// Create (if absent) and open screen `name`'s directory under `root` without
/// following symlinks (`mkdirat` + `openat(O_DIRECTORY | O_NOFOLLOW)`).
fn ensure_screen_dir_fd(root: &Path, name: &str) -> Result<OwnedFd, String> {
    crate::screens::require_valid_name(name)?;
    if let Ok(m) = std::fs::metadata(root)
        && !m.file_type().is_dir()
    {
        return Err("screens history root is not a directory".into());
    }
    std::fs::create_dir_all(root).map_err(|e| format!("couldn't create screens folder: {e}"))?;
    let root_fd = open_root_dir(root).map_err(|e| format!("couldn't open screens folder: {e}"))?;
    let cname = CString::new(name).map_err(|_| format!("{name:?} can't name a screen"))?;
    // SAFETY: `root_fd` and `cname` are valid.
    let rc = unsafe { libc::mkdirat(root_fd.as_raw_fd(), cname.as_ptr(), 0o755) };
    if rc != 0 {
        let e = std::io::Error::last_os_error();
        if e.kind() != std::io::ErrorKind::AlreadyExists {
            return Err(format!("couldn't create folder for {name}: {e}"));
        }
    }
    // SAFETY: `openat` with `O_NOFOLLOW | O_DIRECTORY` atomically rejects a symlink.
    let fd = unsafe { libc::openat(root_fd.as_raw_fd(), cname.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC) };
    if fd < 0 {
        let e = std::io::Error::last_os_error();
        if e.raw_os_error() == Some(libc::ELOOP) || e.raw_os_error() == Some(libc::ENOTDIR) {
            return Err(format!("refusing to follow symlink or non-directory for screen {name:?}"));
        }
        return Err(format!("couldn't open screen folder {name:?}: {e}"));
    }
    // SAFETY: `fd >= 0` is freshly opened.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// Open a regular file relative to a verified screen-directory fd without
/// following symlinks or blocking on FIFOs.
fn openat_regular(dir_fd: &OwnedFd, file: &str, flags: i32, mode: libc::mode_t) -> std::io::Result<File> {
    let cfile = CString::new(file).map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "invalid filename"))?;
    // SAFETY: `dir_fd` and `cfile` are valid; `O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC` prevents symlink follow and FIFO hang.
    let fd = unsafe { libc::openat(dir_fd.as_raw_fd(), cfile.as_ptr(), flags | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC, mode) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: `fd >= 0` is freshly opened.
    let f = unsafe { File::from_raw_fd(fd) };
    let meta = f.metadata()?;
    if !meta.file_type().is_file() {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, format!("{file} is not a regular file")));
    }
    Ok(f)
}

struct StateFilePin {
    _file: File,
    metadata: std::fs::Metadata,
}

impl StateFilePin {
    fn capture(dir: &OwnedFd, name: &str) -> io::Result<Option<Self>> {
        let file = match openat_regular(dir, name, libc::O_RDONLY, 0) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        let metadata = file.metadata()?;
        // A pinned inode cannot be reused during the operation. Its metadata
        // also identifies an in-place change made by an older writer.
        Ok(Some(Self { _file: file, metadata }))
    }

    fn unchanged(a: &Option<Self>, b: &Option<Self>) -> bool {
        match (a, b) {
            (None, None) => true,
            (Some(a), Some(b)) => {
                let stamp = |m: &std::fs::Metadata| (m.dev(), m.ino(), m.len(), m.mtime(), m.mtime_nsec(), m.ctime(), m.ctime_nsec());
                stamp(&a.metadata) == stamp(&b.metadata)
            }
            _ => false,
        }
    }
}

/// The state directory and the files that identify a stopped screen. Keep
/// these descriptors open across a command so a deleted and recreated screen
/// cannot be mistaken for its predecessor. Actions may append to its log.
pub struct StoppedStateIdentity {
    dir: OwnedFd,
    screen: Option<StateFilePin>,
    owner: Option<StateFilePin>,
    listed: bool,
}

impl StoppedStateIdentity {
    pub fn capture(dir: OwnedFd) -> io::Result<Self> {
        let screen = StateFilePin::capture(&dir, "screen.json")?;
        let owner = StateFilePin::capture(&dir, "owner.json")?;
        let listed = screen.is_some() || is_regular_at(&dir, "actions.jsonl");
        Ok(Self { dir, screen, owner, listed })
    }

    pub fn matches(&self, current: &OwnedFd) -> io::Result<bool> {
        let directory = |fd: &OwnedFd| -> io::Result<(u64, u64)> {
            let metadata = File::from(fd.try_clone()?).metadata()?;
            Ok((metadata.dev(), metadata.ino()))
        };
        if directory(&self.dir)? != directory(current)? {
            return Ok(false);
        }
        Ok(StateFilePin::unchanged(&self.screen, &StateFilePin::capture(current, "screen.json")?) && StateFilePin::unchanged(&self.owner, &StateFilePin::capture(current, "owner.json")?))
    }

    pub fn was_listed(&self) -> bool {
        self.listed
    }
}

fn read_regular_at(dir_fd: &OwnedFd, file: &str, max_bytes: usize) -> Option<Vec<u8>> {
    let f = openat_regular(dir_fd, file, libc::O_RDONLY, 0).ok()?;
    let len = f.metadata().ok()?.len();
    if len > max_bytes as u64 {
        return None;
    }
    let mut buf = Vec::with_capacity((len as usize).min(64 << 10));
    f.take(max_bytes as u64 + 1).read_to_end(&mut buf).ok()?;
    (buf.len() <= max_bytes).then_some(buf)
}

fn is_regular_at(dir_fd: &OwnedFd, file: &str) -> bool {
    let Ok(cfile) = CString::new(file) else { return false };
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: `dir_fd`, `cfile`, and `&mut st` are valid; `AT_SYMLINK_NOFOLLOW` never follows symlinks.
    unsafe { libc::fstatat(dir_fd.as_raw_fd(), cfile.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) == 0 && (st.st_mode & libc::S_IFMT) == libc::S_IFREG }
}

/// Validated folder for screen `name` inside `root`: refuses empty, long,
/// path-shaped names, and symlinks before any filesystem operation touches disk.
pub(crate) fn screen_dir_in(root: &Path, name: &str) -> Result<PathBuf, String> {
    crate::screens::require_valid_name(name)?;
    let path = root.join(name);
    if let Ok(m) = std::fs::symlink_metadata(&path)
        && !m.file_type().is_dir()
    {
        return Err(format!("refusing to follow symlink or non-directory for screen {name:?}"));
    }
    Ok(path)
}

/// Validated screen history folder under the default state root (rejects
/// invalid names and symlink directories).
pub fn dir_checked(name: &str) -> Result<PathBuf, String> {
    screen_dir_in(&root_dir(), name)
}

/// Where screen `name`'s history is kept (callers handling untrusted input
/// should prefer [`dir_checked`]).
pub fn dir(name: &str) -> PathBuf {
    if crate::screens::valid_name(name) { root_dir().join(name) } else { root_dir().join("__invalid__") }
}

/// Chrome stays the default until this screen chooses Browser.
pub fn uses_browser(name: &str) -> Result<bool, String> {
    let dfd = ensure_screen_dir_fd(&root_dir(), name)?;
    match openat_regular(&dfd, "use-browser", libc::O_RDONLY, 0) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(format!("couldn’t read the browser choice for {name}. {e}")),
    }
}

pub fn choose_browser(name: &str, browser: bool) -> Result<(), String> {
    let dfd = ensure_screen_dir_fd(&root_dir(), name)?;
    let failed = |e| format!("couldn’t save the browser choice for {name}. {e}");
    if browser {
        openat_regular(&dfd, "use-browser", libc::O_RDONLY | libc::O_CREAT, 0o600).map_err(failed)?;
    } else {
        // SAFETY: dfd is open and the single component is NUL-terminated.
        if unsafe { libc::unlinkat(dfd.as_raw_fd(), c"use-browser".as_ptr(), 0) } != 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() != std::io::ErrorKind::NotFound {
                return Err(failed(error));
            }
        }
    }
    Ok(())
}

/// Screen `name` was archived (stopped, out of the list until View ▸
/// Show Archived): a mark beside its history.
pub fn archived(name: &str) -> bool {
    archived_in(&root_dir(), name)
}

pub(crate) fn archived_in(root: &Path, name: &str) -> bool {
    open_screen_dir_fd(root, name).is_ok_and(|dfd| is_regular_at(&dfd, "archived"))
}

/// Archive screen `name`, or take it out of the archive.
pub fn set_archived(name: &str, on: bool) -> Result<(), String> {
    set_archived_in(&root_dir(), name, on)
}

pub(crate) fn set_archived_in(root: &Path, name: &str, on: bool) -> Result<(), String> {
    let dir = if on {
        ensure_screen_dir_fd(root, name)?
    } else if let Ok(dir) = open_screen_dir_fd(root, name) {
        dir
    } else {
        // Re-run name/symlink check so invalid names or symlinks still error.
        let _ = screen_dir_in(root, name)?;
        return Ok(());
    };
    set_archived_at(&dir, name, on)
}

pub(crate) fn set_archived_at(dfd: &OwnedFd, name: &str, on: bool) -> Result<(), String> {
    let failed = |e: std::io::Error| format!("couldn't {} {name}: {e}", if on { "archive" } else { "unarchive" });
    if on {
        let _ = openat_regular(dfd, "archived", libc::O_WRONLY | libc::O_CREAT, 0o644).map_err(failed)?;
        Ok(())
    } else {
        let cname = CString::new("archived").unwrap();
        // SAFETY: `dfd` and `cname` are valid; `unlinkat` removes only inside the verified directory fd.
        if unsafe { libc::unlinkat(dfd.as_raw_fd(), cname.as_ptr(), 0) } != 0 {
            let e = std::io::Error::last_os_error();
            if e.kind() != std::io::ErrorKind::NotFound {
                return Err(failed(e));
            }
        }
        Ok(())
    }
}

/// Erase the screen's history and move its remaining files to Trash.
pub fn trash(name: &str) -> Result<(), String> {
    crate::screens::delete(name)
}

pub(crate) fn trash_in(root: &Path, name: &str) -> Result<(), String> {
    let dir = screen_dir_in(root, name)?;
    match olo_xdg::trash::move_to_trash(&dir) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(format!("couldn't move {name}'s history to the Trash: {e}")),
        _ => Ok(()),
    }
}

/// The name the person gave screen `name` (Rename…), if any: kept with
/// its history, and gone with it.
pub fn title(name: &str) -> Option<String> {
    title_in(&root_dir(), name)
}

pub(crate) fn title_in(root: &Path, name: &str) -> Option<String> {
    let dfd = open_screen_dir_fd(root, name).ok()?;
    let bytes = read_regular_at(&dfd, "title", 4096)?;
    String::from_utf8(bytes).ok().map(|t| t.trim().to_owned()).filter(|t| !t.is_empty())
}

/// Give screen `name` the name `title` to show by (None or blank: its
/// own again).
pub fn set_title(name: &str, title: Option<&str>) -> Result<(), String> {
    set_title_in(&root_dir(), &crate::screens::dir(), name, title)
}

pub(crate) fn set_title_in(root: &Path, runtime: &Path, name: &str, title: Option<&str>) -> Result<(), String> {
    // Keep Delete out between checking the listing and publishing the title.
    // A running screen can still be waiting for its first saved file.
    let _life = crate::screens::try_lock_lifecycle_in(runtime, name)?;
    let listed = checked_history_dir(root, name)?;
    if !listed.as_ref().is_some_and(is_listed_directory) {
        crate::screens::get_in(runtime, name)?;
    }
    let failed = |e: std::io::Error| format!("couldn't rename {name}: {e}");
    match title.map(str::trim).filter(|t| !t.is_empty()) {
        Some(t) => {
            let directory = match listed {
                Some(dir) => dir,
                None => ensure_screen_dir_fd(root, name)?,
            };
            replace_text_at(&directory, ".title", c"title", t).map_err(failed)
        }
        None => {
            let Some(dfd) = listed else { return Ok(()) };
            let cname = CString::new("title").unwrap();
            if unsafe { libc::unlinkat(dfd.as_raw_fd(), cname.as_ptr(), 0) } != 0 {
                let e = std::io::Error::last_os_error();
                if e.kind() != std::io::ErrorKind::NotFound {
                    return Err(failed(e));
                }
            }
            Ok(())
        }
    }
}

pub fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

/// Add `action` to screen `name`'s history (quietly giving up if the disk
/// won't have it: the action itself was done).
pub fn record(name: &str, action: &Action) {
    record_in(&root_dir(), name, action);
}

/// Guarded fills carry only their actor and outcome. Build the record
/// here so an argument, field label, title or payload cannot be attached.
pub fn record_fill(name: &str, at: u64, actor: &str, reason: Option<olo_screen_fill_wire::Refusal>) {
    let actor = actor.chars().filter(|c| !c.is_control()).take(128).collect();
    let outcome = reason.map_or(FillOutcome::Completed(FillComplete::Dispatched), FillOutcome::Refused);
    record(name, &Action { at, kind: "fill".into(), actor: Some(actor), outcome: Some(outcome), ..Default::default() });
}

fn action_line(action: &Action) -> serde_json::Result<String> {
    if let Some(outcome) = action.outcome {
        serde_json::to_string(&serde_json::json!({ "at": action.at, "kind": "fill", "actor": action.actor, "outcome": outcome }))
    } else {
        serde_json::to_string(action)
    }
}

fn retained_action_line(action: &Action) -> serde_json::Result<String> {
    if action.is_oversized() {
        serde_json::to_string(&Action { kind: "oversized".into(), ..Default::default() })
    } else if let Some(outcome) = action.outcome
        && action.ms > 0
    {
        serde_json::to_string(&serde_json::json!({ "at": action.at, "ms": action.ms, "kind": action.kind, "actor": action.actor, "outcome": outcome }))
    } else {
        action_line(action)
    }
}

fn action_from_line(line: &[u8]) -> io::Result<Option<Action>> {
    let Some(text) = olo_screen_codec::history_files::action_object_text(line)? else { return Ok(None) };
    serde_json::from_str(text).map(Some).map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

#[cfg(test)]
#[test]
fn a_guarded_fill_record_contains_only_metadata() {
    let action = Action {
        at: 42,
        kind: "fill".into(),
        actor: Some("dana".into()),
        outcome: Some(FillOutcome::Refused(olo_screen_fill_wire::Refusal::FocusChanged)),
        args: vec!["field marker".into()],
        result: Some(serde_json::json!({ "title": "window marker" })),
        error: Some("error marker".into()),
        ms: 50,
    };
    let line = action_line(&action).unwrap();
    let kept: serde_json::Value = serde_json::from_str(&line).unwrap();
    assert_eq!(kept, serde_json::json!({ "at": 42, "kind": "fill", "actor": "dana", "outcome": "focus_changed" }));
    let round_trip: Action = serde_json::from_str(&line).unwrap();
    assert_eq!(round_trip.outcome, action.outcome);
    assert_eq!(round_trip.actor, action.actor);
    let folder = crate::test_dir::new("history-guarded-fill-wire-");
    record_in(folder.path(), "qa", &action);
    assert_eq!(std::fs::read_to_string(folder.path().join("qa/actions.jsonl")).unwrap(), format!("{line}\n"));
}

pub(crate) fn record_in(root: &Path, name: &str, action: &Action) {
    let Ok(dfd) = ensure_screen_dir_fd(root, name) else { return };
    record_in_dir(&dfd, action);
}

/// Append to an existing, pinned screen directory without recreating its path.
pub fn record_in_dir(dfd: &OwnedFd, action: &Action) {
    let Ok(_actions) = olo_screen_codec::history_files::lock_actions(dfd.as_fd(), true) else { return };
    if let Ok(f) = openat_regular(dfd, "actions.jsonl", libc::O_RDONLY, 0)
        && f.metadata().is_ok_and(|m| m.len() > MAX_BYTES)
        && let Ok(all) = read_actions_for_retention(dfd)
    {
        let mut first_kept = all.len() / 2;
        if all[first_kept..].iter().all(Action::is_oversized)
            && let Some(last_real) = all[..first_kept].iter().rposition(|action| !action.is_oversized())
        {
            first_kept = last_real;
        }
        let _ = replace_actions(dfd, ".actions", &all[first_kept..]);
    }
    if let Ok(line) = action_line(action) {
        let _ = olo_screen_codec::history_files::append_action_locked(dfd.as_fd(), &line);
    }
}

/// Read a complete, valid action log before any destructive retention.
/// The caller holds the action lock. Missing or empty logs have no actions.
fn read_actions_for_retention(dfd: &OwnedFd) -> io::Result<Vec<Action>> {
    let file = match openat_regular(dfd, "actions.jsonl", libc::O_RDONLY, 0) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let metadata = file.metadata()?;
    if metadata.nlink() != 1 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "actions.jsonl is multiply linked"));
    }
    let len = metadata.len();
    let cap = MAX_BYTES * 2;
    if len > cap {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "action log exceeds its read limit"));
    }
    let mut bytes = Vec::with_capacity((len as usize).min(64 << 10));
    file.take(cap + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 != len {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "action log changed while reading"));
    }
    if bytes.is_empty() {
        return Ok(Vec::new());
    }
    let bytes = bytes.strip_suffix(b"\n").unwrap_or(&bytes);
    bytes.split(|&b| b == b'\n').map(|line| action_from_line(line)?.ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "empty action record"))).collect()
}

/// Replace the log with complete records while holding its stable action lock.
fn replace_actions<'a>(dfd: &OwnedFd, prefix: &str, actions: impl IntoIterator<Item = &'a Action>) -> io::Result<()> {
    let mut text = String::new();
    for action in actions {
        text.push_str(&retained_action_line(action).map_err(io::Error::other)?);
        text.push('\n');
    }
    replace_text_at(dfd, prefix, c"actions.jsonl", &text)
}

fn replace_text_at(dfd: &OwnedFd, prefix: &str, destination: &std::ffi::CStr, text: &str) -> io::Result<()> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let (tmp_name, mut file) = loop {
        let name = format!("{prefix}.{}{:020}.tmp", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed));
        match openat_regular(dfd, &name, libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL, 0o644) {
            Ok(file) => break (CString::new(name).unwrap(), file),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    };
    let written = file.write_all(text.as_bytes()).and_then(|()| file.flush());
    drop(file);
    let result = written.and_then(|()| {
        // SAFETY: both filenames are valid and the verified directory fd is held.
        if unsafe { libc::renameat(dfd.as_raw_fd(), tmp_name.as_ptr(), dfd.as_raw_fd(), destination.as_ptr()) } == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
    });
    if result.is_err() {
        // SAFETY: unlink only the temporary filename created above.
        unsafe { libc::unlinkat(dfd.as_raw_fd(), tmp_name.as_ptr(), 0) };
    }
    result
}

/// Screen `name`'s history, oldest first (lines that don't read are
/// skipped).
pub fn read(name: &str) -> Vec<Action> {
    read_in(&root_dir(), name)
}

pub(crate) fn read_in(root: &Path, name: &str) -> Vec<Action> {
    let Ok(dfd) = open_screen_dir_fd(root, name) else { return Vec::new() };
    let Some(bytes) = read_regular_at(&dfd, "actions.jsonl", (MAX_BYTES as usize) * 2) else { return Vec::new() };
    bytes.split(|&b| b == b'\n').filter_map(|line| action_from_line(line).ok().flatten()).collect()
}

/// Fast tail-only lookup of a screen's latest recorded action timestamp
/// (`at + ms`, milliseconds since epoch) reading bounded chunks from the end of
/// `actions.jsonl` instead of deserializing up to 16 MiB of history.
pub fn last_used_fast(name: &str) -> Option<u64> {
    last_used_fast_in(&root_dir(), name)
}

pub(crate) fn last_used_fast_in(root: &Path, name: &str) -> Option<u64> {
    last_used_fast_checked_in(root, name).ok().flatten()
}

/// A saved screen as the local list saw it. Capture the directory and
/// its activity together without keeping one open file per row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ListedHistory {
    device: u64,
    inode: u64,
    created: Option<SystemTime>,
    pub last_used: Option<u64>,
}

impl ListedHistory {
    pub fn read(root: &Path, name: &str) -> Result<Option<Self>, String> {
        checked_history_dir(root, name)?.map(|dir| Self::at(&dir, name)).transpose()
    }

    pub fn at(dir: &OwnedFd, name: &str) -> Result<Self, String> {
        let meta = dir.try_clone().and_then(|fd| File::from(fd).metadata()).map_err(|e| format!("couldn't inspect screen {name:?}: {e}"))?;
        Ok(Self { device: meta.dev(), inode: meta.ino(), created: meta.created().ok(), last_used: last_used_at(dir, name)? })
    }
}

fn checked_history_dir(root: &Path, name: &str) -> Result<Option<OwnedFd>, String> {
    crate::screens::require_valid_name(name)?;
    let Some(root_fd) = open_history_root_if_present(root).map_err(|e| format!("couldn't inspect screens folder: {e}"))? else { return Ok(None) };
    open_screen_child(&root_fd, name)
}

/// Checked tail-only lookup of a screen's latest recorded action timestamp
/// (`at + ms`, milliseconds since epoch) for guarded Delete / Clear / Stop
/// (Astra #2–#3, #23; Agy-review R1 #6):
/// - Missing screen directory or missing/empty `actions.jsonl` -> `Ok(None)`.
/// - `root`, or a folder above it, a link to nowhere (its drive is away) ->
///   `Err(...)`.
/// - Symlinked/unreadable directory, non-regular/unreadable `actions.jsonl`, or
///   a trailing corrupt/truncated line -> `Err(...)` immediately (NEVER falls
///   back past a corrupt newest line to an earlier valid record).
/// - Scans backwards in disjoint 64 KiB chunks (up to 4 MiB), validating
///   complete JSON objects and skipping valid oversized placeholders.
pub fn last_used_fast_checked_in(root: &Path, name: &str) -> Result<Option<u64>, String> {
    let Some(dir) = checked_history_dir(root, name)? else { return Ok(None) };
    last_used_at(&dir, name)
}

fn last_used_at(dfd: &OwnedFd, name: &str) -> Result<Option<u64>, String> {
    let mut f = match openat_regular(dfd, "actions.jsonl", libc::O_RDONLY, 0) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("couldn't read {name:?}'s action log: {e}")),
    };
    let meta = f.metadata().map_err(|e| format!("couldn't stat {name:?}'s action log: {e}"))?;
    if !meta.file_type().is_file() {
        return Err(format!("{name:?}'s action log is not a regular file"));
    }
    let len = meta.len();
    last_used_fast_checked_from_file(&mut f, len, name)
}

fn last_used_fast_checked_from_file(f: &mut std::fs::File, len: u64, name: &str) -> Result<Option<u64>, String> {
    olo_screen_codec::history_files::last_action_end_checked(f, len)
        .map_err(|error| if error.kind() == io::ErrorKind::InvalidData { format!("{name:?}'s action log is unreadable or corrupt") } else { format!("couldn't read {name:?}'s action log: {error}") })
}

/// Verify that `root/name` is a real screen directory containing at least one
/// screen marker (`screen.json` or `actions.jsonl`) via verified directory fds
/// (Astra #2–#3: guarded Delete must never trash an unrelated directory).
pub(crate) fn has_screen_marker_in(root: &Path, name: &str) -> Result<bool, String> {
    crate::screens::require_valid_name(name)?;
    let Some(root) = open_history_root_if_present(root).map_err(|e| format!("couldn't open screens folder: {e}"))? else { return Ok(false) };
    let Some(dfd) = open_screen_child(&root, name)? else { return Ok(false) };
    for marker in ["screen.json", "actions.jsonl"] {
        match openat_regular(&dfd, marker, libc::O_RDONLY, 0) {
            Ok(_) => return Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(format!("couldn't inspect {marker} for screen {name:?}: {e}")),
        }
    }
    Ok(false)
}

/// Reads a screen's history as it grows: what was added since the last
/// read, or all of it again when the file was cut down (its oldest half
/// dropped, pruned, cleared) or replaced.
#[derive(Debug, Default)]
pub struct Reader {
    /// The last file snapshot and the offset of its last complete line.
    previous: Option<std::fs::Metadata>,
    offset: u64,
}

impl Reader {
    /// What is new in screen `name`'s history, and whether it is the
    /// whole history (start over with it) rather than more of it.
    pub fn more(&mut self, name: &str) -> (Vec<Action>, bool) {
        self.more_in(&root_dir(), name)
    }

    /// Checked variant of [`Self::more`] that distinguishes a missing/empty
    /// history (`Ok(([], reset))`) from an unreadable or corrupt `actions.jsonl`
    /// (`Err(reason)`) so local Stop fails closed before prompting (Astra #10 / Neon #7).
    pub fn more_checked(&mut self, name: &str) -> Result<(Vec<Action>, bool), String> {
        self.more_checked_in(&root_dir(), name)
    }

    fn reset(&mut self) -> (Vec<Action>, bool) {
        self.offset = 0;
        (Vec::new(), self.previous.take().is_some())
    }

    pub(crate) fn more_in(&mut self, root: &Path, name: &str) -> (Vec<Action>, bool) {
        let Ok(dfd) = open_screen_dir_fd(root, name) else { return self.reset() };
        let Ok(mut f) = openat_regular(&dfd, "actions.jsonl", libc::O_RDONLY, 0) else { return self.reset() };
        self.more_file(&mut f, false).unwrap_or_else(|_| self.reset())
    }

    pub(crate) fn more_checked_in(&mut self, root: &Path, name: &str) -> Result<(Vec<Action>, bool), String> {
        let dfd = match open_screen_dir_fd(root, name) {
            Ok(fd) => fd,
            Err(e) if e.contains("No such file") => return Ok(self.reset()),
            Err(_) => {
                self.reset();
                return Err("Couldn’t read this screen’s history.".to_owned());
            }
        };
        let mut f = match openat_regular(&dfd, "actions.jsonl", libc::O_RDONLY, 0) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(self.reset()),
            Err(_) => {
                self.reset();
                return Err("Couldn’t read this screen’s history.".to_owned());
            }
        };
        // Recovery replaces the visible history, so it needs every earlier
        // row even when a repair removed only a corrupt append.
        self.more_file(&mut f, true).inspect_err(|_| {
            self.reset();
        })
    }

    fn more_file(&mut self, f: &mut File, checked: bool) -> Result<(Vec<Action>, bool), String> {
        let problem = |_| "Couldn’t read this screen’s history.".to_owned();
        let meta = f.metadata().map_err(problem)?;
        if !meta.is_file() || meta.len() > MAX_BYTES * 2 {
            return Err("Couldn’t read this screen’s history.".to_owned());
        }
        let reset = olo_screen_codec::history_files::action_log_replaced(self.previous.as_ref(), &meta);
        let offset = if reset { 0 } else { self.offset };
        let mut text = Vec::new();
        if meta.len() > offset {
            f.seek(SeekFrom::Start(offset)).map_err(problem)?;
            (&mut *f).take(meta.len() - offset).read_to_end(&mut text).map_err(problem)?;
            if f.metadata().map_err(problem)?.len() > MAX_BYTES * 2 {
                return Err("Couldn’t read this screen’s history.".to_owned());
            }
        }
        // A line still being written waits for the next read.
        let whole = text.iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1);
        let corrupt = |_| "This screen’s history log is corrupt and couldn’t be read.".to_owned();
        let mut actions = Vec::new();
        for line in text[..whole].split(|&b| b == b'\n') {
            match action_from_line(line) {
                Ok(Some(action)) => actions.push(action),
                Err(e) if checked => return Err(corrupt(e)),
                _ => {}
            }
        }
        if checked && whole == 0 && offset == 0 {
            action_from_line(&text).map_err(corrupt)?;
        }
        self.previous = Some(meta);
        self.offset = offset + whole as u64;
        Ok((actions, reset))
    }

    #[cfg(test)]
    fn more_from(&mut self, path: &Path) -> (Vec<Action>, bool) {
        use std::os::unix::fs::OpenOptionsExt as _;
        let Ok(mut f) = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW | libc::O_CLOEXEC).open(path) else {
            return self.reset();
        };
        self.more_file(&mut f, false).unwrap_or_else(|_| self.reset())
    }
}

/// Forget screen `name`'s history.
pub fn clear(name: &str) -> Result<(), String> {
    crate::screens::clear_history_if_stopped(name)
}

pub(crate) fn clear_in(root: &Path, name: &str) -> Result<(), String> {
    // Its actions and the frames kept with them, as Clear History says:
    // not the screen (its name, settings, archive mark) nor what its
    // programs keep there (Chrome's profile, the passwords shared with it).
    // Open via `O_DIRECTORY | O_NOFOLLOW` and unlink via `unlinkat(dfd, ...)`
    // so a symlinked screen directory can never clear another directory's files.
    let dfd = match open_screen_dir_fd(root, name) {
        Ok(d) => d,
        Err(_) => {
            // Propagate invalid name or symlink errors; ignore missing dir.
            let dir = screen_dir_in(root, name)?;
            if std::fs::symlink_metadata(&dir).is_err() {
                return Ok(());
            }
            return Err(format!("refusing to clear {name:?}: not a real screen directory"));
        }
    };
    let dir = root.join(name);
    let Ok(read) = std::fs::read_dir(&dir) else { return Ok(()) };
    for e in read.flatten() {
        let file = e.file_name();
        if file == "actions.jsonl" || olo_screen_codec::olof::segment_start(Path::new(&file)).is_some() {
            let Ok(cfile) = CString::new(file.as_bytes()) else { continue };
            // SAFETY: `dfd` is verified non-symlink; `unlinkat` unlinks strictly inside `dfd`.
            if unsafe { libc::unlinkat(dfd.as_raw_fd(), cfile.as_ptr(), 0) } != 0 {
                let err = std::io::Error::last_os_error();
                if err.kind() != std::io::ErrorKind::NotFound {
                    return Err(format!("couldn't clear {name}'s history: {err}"));
                }
            }
        }
    }
    Ok(())
}

/// How much of each screen's history to keep (bytes) and for how long
/// (ms; None: for ever): Preferences ▸ AI as the person's session has it,
/// else the screen's own copy. None while neither answers.
pub fn limits(screen: Option<&crate::screens::Screen>) -> Option<(u64, Option<u64>)> {
    use olo_protocol::{Reply, Request};
    use std::time::{Duration, Instant};
    let ask = |socket: &Path, deadline| match crate::screens::request_unix_until(socket, &Request::GetSettings, deadline) {
        Ok(Reply::Settings { settings }) => Some(settings.ai),
        _ => None,
    };
    let now = Instant::now();
    let desktop_until = now + Duration::from_secs(1);
    let screen_until = now + Duration::from_secs(2);
    let ai = olo_protocol::socket_path().and_then(|socket| ask(&socket, desktop_until)).or_else(|| screen.and_then(|screen| ask(&screen.olo_socket, screen_until)))?;
    let days = u64::from(ai.screen_history_days);
    Some(((u64::from(ai.screen_history_mb.max(16))) << 20, (days > 0).then_some(days * 86_400_000)))
}

/// Drop what is older than `max_age` from the histories we can lock.
/// The caller already holds its recorder lock and may have an open writer.
pub fn prune(max_age: Option<u64>, held_name: &str, recording: Option<&olo_screen_codec::Writer>) {
    let Some(age) = max_age else { return };
    let root = root_dir();
    let runtime = crate::screens::dir();
    let cutoff = now_ms().saturating_sub(age);
    for name in names_in(&root) {
        let _lifecycle = if name == held_name {
            None
        } else {
            let Ok(lock) = crate::screens::try_lock_lifecycle_in(&runtime, &name) else { continue };
            if !matches!(crate::screens::inspect_screen_in(&runtime, &name), crate::screens::InspectScreen::Stopped) {
                continue;
            }
            Some(lock)
        };
        let Ok(dfd) = open_screen_dir_fd(&root, &name) else { continue };
        let _recorder = if name == held_name {
            None
        } else {
            let Ok(lock) = olo_screen_codec::history_files::lock_recorder(dfd.as_fd()) else { continue };
            Some(lock)
        };
        let Ok(_actions) = olo_screen_codec::history_files::lock_actions(dfd.as_fd(), false) else { continue };
        let Ok(sdir) = screen_dir_in(&root, &name) else { continue };
        let Ok(all) = read_actions_for_retention(&dfd) else { continue };
        let keep: Vec<&Action> = all.iter().filter(|a| a.at.saturating_add(a.ms) >= cutoff).collect();
        if keep.len() != all.len() && replace_actions(&dfd, ".actions-prune", keep.iter().copied()).is_err() {
            continue;
        }
        let writer = if name == held_name { recording } else { None };
        olo_screen_codec::olof::prune(&sdir, cutoff, writer.and_then(olo_screen_codec::Writer::active_segment_start));
        if keep.is_empty() && writer.is_none() {
            let _ = clear_in(&root, &name);
        }
    }
}

/// The screens with a history kept.
pub fn names() -> Vec<String> {
    names_in(&root_dir())
}

pub(crate) fn names_in(root: &Path) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(root)
        .map(|d| {
            d.flatten()
                .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
                .filter_map(|e| e.file_name().to_str().map(str::to_owned))
                .filter(|name| crate::screens::valid_name(name))
                .filter(|name| is_listed_in(root, name))
                .collect()
        })
        .unwrap_or_default();
    v.sort();
    v
}

/// A screen's use, from its history.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Stats {
    pub name: String,
    /// When it was first started and last acted on (ms since the epoch).
    pub started: Option<u64>,
    pub last_used: Option<u64>,
    /// How long it has run (from each start to its stop, or to now while
    /// it runs) and been in use (the stretches between actions shorter
    /// than `IDLE_MS`), in milliseconds.
    pub ran_ms: u64,
    pub active_ms: u64,
    /// Actions of each kind.
    pub actions: BTreeMap<String, usize>,
    /// The programs run on it, each with how many times.
    pub programs: BTreeMap<String, usize>,
    /// Actions that failed.
    pub failed: usize,
}

/// `run`'s own options, before its program: `olo-screen run NAME
/// [--quick] [--] PROGRAM [ARGS…]`.
pub const RUN_OPTIONS: &[&str] = &["--quick"];

/// What a `run` starts, from what follows the screen's name (`args`):
/// past `run`'s own options ([`RUN_OPTIONS`]) and one `--` that ends
/// them, so a program named "-report" is run as itself after `--`. One
/// rule for olo-screen, which starts it, and for its stats, which count
/// it ([`run_program`]): they disagreed (Astra's review, 2026-11-28).
pub fn run_argv(args: &[String]) -> &[String] {
    let mut at = 0;
    while args.get(at).is_some_and(|a| RUN_OPTIONS.contains(&a.as_str())) {
        at += 1;
    }
    if args.get(at).is_some_and(|a| a == "--") {
        at += 1;
    }
    &args[at..]
}

/// The program a `run` started (its file's name), from the arguments its
/// history keeps ([`run_argv`]: kept with `--quick` before olo-screen
/// left it out, a screen's every program was counted as one named
/// "--quick": QA, 2026-11-28).
pub fn run_program(args: &[String]) -> Option<&str> {
    let program = run_argv(args).first()?;
    Some(Path::new(program).file_name().and_then(|n| n.to_str()).unwrap_or(program))
}

/// `history`'s stats, `running` saying whether the screen is up now.
pub fn stats(name: &str, history: &[Action], running: bool, now: u64) -> Stats {
    let mut s = Stats { name: name.to_owned(), ..Default::default() };
    let mut since: Option<u64> = None;
    let mut last_start = 0;
    let mut ordered = true;
    for a in history {
        // (A new String only for a kind not seen yet: this runs over long
        // histories, in the window as they grow.)
        match s.actions.get_mut(&a.kind) {
            Some(n) => *n += 1,
            None => {
                s.actions.insert(a.kind.clone(), 1);
            }
        }
        s.failed += usize::from(a.error.is_some());
        // (A program counted only where it started: a run that failed, a
        // program not found, was counted as run once; Astra's review,
        // 2026-11-28.)
        if a.kind == "run"
            && a.error.is_none()
            && let Some(program) = run_program(&a.args)
        {
            *s.programs.entry(program.to_owned()).or_default() += 1;
        }
        match a.kind.as_str() {
            "start" if a.error.is_none() => {
                s.started.get_or_insert(a.at);
                since.get_or_insert(a.at);
            }
            "stop" => {
                if let Some(from) = since.take() {
                    s.ran_ms = s.ran_ms.saturating_add(a.at.saturating_sub(from));
                }
            }
            _ => {}
        }
        // Index-preserving oversized placeholders carry `at: 0, ms: 0` so skip
        // them in wall-clock duration / last-used / active-time calculations.
        if a.is_oversized() {
            continue;
        }
        let end = a.at.saturating_add(a.ms);
        ordered &= a.at >= last_start;
        last_start = a.at;
        s.last_used = Some(s.last_used.map_or(end, |l| l.max(end)));
    }
    // Concurrent actions can finish in a different order from their starts.
    let intervals = history.iter().filter(|a| !a.is_oversized()).map(|a| (a.at, a.ms));
    s.active_ms = if ordered {
        active_time(intervals)
    } else {
        let mut intervals: Vec<_> = intervals.collect();
        intervals.sort_unstable();
        active_time(intervals)
    };
    if running && let Some(from) = since {
        s.ran_ms = s.ran_ms.saturating_add(now.saturating_sub(from));
    }
    s
}

/// Count each active interval once, including pauses shorter than IDLE_MS.
fn active_time(intervals: impl IntoIterator<Item = (u64, u64)>) -> u64 {
    let mut end = None::<u64>;
    let mut total = 0u64;
    for (at, ms) in intervals {
        let previous = end.unwrap_or(at);
        let gap = at.saturating_sub(previous);
        if gap < IDLE_MS {
            total = total.saturating_add(gap);
        }
        total = total.saturating_add(ms.saturating_sub(previous.saturating_sub(at)));
        end = Some(previous.max(at.saturating_add(ms)));
    }
    total
}

/// The local midnight that began the day of `ms` (since the epoch).
pub fn midnight(ms: u64) -> u64 {
    let secs = (ms / 1000) as libc::time_t;
    // SAFETY: localtime_r and mktime touch only `tm`, which outlives them.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe { libc::localtime_r(&secs, &mut tm) };
    (tm.tm_hour, tm.tm_min, tm.tm_sec) = (0, 0, 0);
    let t = unsafe { libc::mktime(&mut tm) };
    (t.max(0) as u64) * 1000
}

/// `ms` (since the epoch) as the local time of day, to the millisecond.
pub fn clock(ms: u64) -> String {
    let secs = (ms / 1000) as libc::time_t;
    // SAFETY: localtime_r writes only into `tm`, which outlives the call.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe { libc::localtime_r(&secs, &mut tm) };
    format!("{:04}-{:02}-{:02} {:02}:{:02}:{:02}.{:03}", tm.tm_year + 1900, tm.tm_mon + 1, tm.tm_mday, tm.tm_hour, tm.tm_min, tm.tm_sec, ms % 1000)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn act(at: u64, ms: u64, kind: &str, args: &[&str], error: Option<&str>) -> Action {
        Action { at, ms, kind: kind.into(), args: args.iter().map(|a| (*a).to_owned()).collect(), result: None, error: error.map(str::to_owned), ..Default::default() }
    }

    #[test]
    fn history_followup_prune_preserves_unreadable_incomplete_and_oversized_logs() {
        use olo_screen_codec::{Frame, Writer};
        if crate::private_test_process(concat!(module_path!(), "::history_followup_prune_preserves_unreadable_incomplete_and_oversized_logs"), "history-prune-") {
            return;
        }
        crate::screens::keep_in_test_folders("screens".into());
        std::fs::create_dir_all(crate::screens::dir()).unwrap();
        let now = now_ms();
        let caller = ensure_screen_dir_fd(&root_dir(), "caller").unwrap();
        let _recorder = olo_screen_codec::history_files::lock_recorder(caller.as_fd()).unwrap();
        let seed = |name| {
            let path = dir(name);
            std::fs::create_dir_all(&path).unwrap();
            std::fs::write(path.join("screen.json"), b"{}").unwrap();
            Writer::write_frames(&path, vec![(Frame { width: 1, height: 1, rgba: vec![1; 4] }, now, true)]).unwrap();
            path.join("actions.jsonl")
        };
        let fifo = seed("fifo");
        assert_eq!(unsafe { libc::mkfifo(CString::new(fifo.as_os_str().as_bytes()).unwrap().as_ptr(), 0o600) }, 0);
        let symlink = seed("symlink");
        std::os::unix::fs::symlink("missing", &symlink).unwrap();
        let oversized = seed("oversized");
        File::create(&oversized).unwrap().set_len(MAX_BYTES * 2 + 1).unwrap();
        let malformed = seed("malformed");
        std::fs::write(&malformed, b"invalid json\n").unwrap();
        let partial = seed("partial");
        let expired = action_line(&act(now - 172_800_000, 1, "click", &[], None)).unwrap();
        let recent = action_line(&act(now, 1, "click", &[], None)).unwrap();
        let partial_bytes = format!("{expired}\ninvalid json\n{recent}\n");
        std::fs::write(&partial, &partial_bytes).unwrap();
        let invalid_utf8 = seed("invalid-utf8");
        let invalid_utf8_bytes = b"{\"at\":1,\"kind\":\"\xff\"}\n";
        std::fs::write(&invalid_utf8, invalid_utf8_bytes).unwrap();
        let missing = seed("missing");
        let empty = seed("empty");
        std::fs::write(&empty, []).unwrap();
        let crossing = seed("crossing");
        let crossing_line = action_line(&act(now - 86_430_000, 90_000, "run", &[], None)).unwrap();
        std::fs::write(&crossing, format!("{expired}\n{crossing_line}\n")).unwrap();
        prune(Some(86_400_000), "caller", None);
        assert_eq!(last_used_fast("crossing"), Some(now - 86_340_000));
        assert_eq!(read("crossing").len(), 1);
        let retained = |path: &Path| olo_screen_codec::olof::index_dir(path.parent().unwrap()).len() == 1;
        let cases = [
            (std::fs::symlink_metadata(&fifo).is_ok(), retained(&fifo)),
            (std::fs::symlink_metadata(&symlink).is_ok(), retained(&symlink)),
            (std::fs::metadata(&oversized).is_ok_and(|m| m.len() == MAX_BYTES * 2 + 1), retained(&oversized)),
            (std::fs::read(&malformed).ok().as_deref() == Some(b"invalid json\n"), retained(&malformed)),
            (std::fs::read_to_string(&partial).ok().as_deref() == Some(partial_bytes.as_str()), retained(&partial)),
            (std::fs::read(&invalid_utf8).ok().as_deref() == Some(invalid_utf8_bytes), retained(&invalid_utf8)),
        ];
        assert_eq!(cases, [(true, true); 6]);
        for path in [missing, empty] {
            assert!(!retained(&path));
            assert!(!path.exists());
        }
    }

    #[test]
    fn history_followup_append_preserves_refused_compaction() {
        let folder = crate::test_dir::new("history-compaction-");
        let root = folder.path();
        let new = act(100, 1, "click", &[], None);
        let line = action_line(&new).unwrap() + "\n";
        for size in [MAX_BYTES + 1, 2 * MAX_BYTES + 1] {
            let name = format!("log-{size}");
            let path = root.join(&name);
            std::fs::create_dir_all(&path).unwrap();
            let log = path.join("actions.jsonl");
            let mut file = File::create(&log).unwrap();
            file.write_all(b"old malformed bytes\n").unwrap();
            file.set_len(size).unwrap();
            drop(file);
            record_in(root, &name, &new);
            let mut file = File::open(log).unwrap();
            assert_eq!(file.metadata().unwrap().len(), size + 1 + line.len() as u64);
            let mut prefix = [0; 20];
            file.read_exact(&mut prefix).unwrap();
            assert_eq!(&prefix, b"old malformed bytes\n");
            file.seek(SeekFrom::Start(size)).unwrap();
            let mut tail = String::new();
            file.read_to_string(&mut tail).unwrap();
            assert_eq!(tail, format!("\n{line}"));
        }
    }

    #[test]
    fn history_fix1_append_after_an_unterminated_action() {
        let folder = crate::test_dir::new("history-unterminated-");
        let root = folder.path();
        let old = act(100, 1, "click", &[], None);
        let new = act(200, 1, "key", &[], None);
        let valid = action_line(&old).unwrap();
        for (name, tail, expected) in [("valid", valid.as_str(), vec![old.clone(), new.clone()]), ("partial", "{\"at\":100,", vec![new.clone()])] {
            let dir = root.join(name);
            std::fs::create_dir(&dir).unwrap();
            let path = dir.join("actions.jsonl");
            std::fs::write(&path, tail).unwrap();
            record_in(root, name, &new);
            assert_eq!(read_in(root, name), expected);
            assert_eq!(std::fs::read_to_string(path).unwrap(), format!("{tail}\n{}\n", action_line(&new).unwrap()));
        }
    }

    #[test]
    fn archive_preserves_a_linked_file_and_rejects_a_symlink_marker() {
        let folder = crate::test_dir::new("history-archive-links-");
        let root = folder.path();
        let saved = root.join("retained");
        std::fs::write(&saved, "keep").unwrap();
        let marker = root.join("qa/archived");
        std::fs::create_dir(root.join("qa")).unwrap();
        std::fs::write(root.join("qa/screen.json"), "{}").unwrap();
        std::fs::hard_link(&saved, &marker).unwrap();
        set_archived_in(root, "qa", true).unwrap();
        assert!(archived_in(root, "qa"));
        set_archived_in(root, "qa", false).unwrap();
        assert_eq!(std::fs::read_to_string(&saved).unwrap(), "keep");

        std::os::unix::fs::symlink(&saved, &marker).unwrap();
        assert!(set_archived_in(root, "qa", true).is_err());
        assert_eq!(std::fs::read_to_string(&saved).unwrap(), "keep");
    }

    #[test]
    fn history_fix1_append_refuses_a_hard_linked_action_log() {
        let folder = crate::test_dir::new("history-action-alias-");
        let root = folder.path();
        let retained = root.join("retained.jsonl");
        let contents = action_line(&act(100, 1, "click", &[], None)).unwrap() + "\n";
        std::fs::write(&retained, &contents).unwrap();
        std::fs::create_dir(root.join("qa")).unwrap();
        let log = root.join("qa/actions.jsonl");
        std::fs::hard_link(&retained, &log).unwrap();
        record_in(root, "qa", &act(200, 1, "key", &[], None));
        assert_eq!(std::fs::read_to_string(&retained).unwrap(), contents);
        assert_eq!(std::fs::read_to_string(log).unwrap(), contents);
    }

    #[test]
    fn history_fix2_compaction_and_prune_refuse_a_large_hard_linked_action_log() {
        use olo_screen_codec::{Frame, Writer};
        if crate::private_test_process(concat!(module_path!(), "::history_fix2_compaction_and_prune_refuse_a_large_hard_linked_action_log"), "history-large-alias-") {
            return;
        }
        crate::screens::keep_in_test_folders("screens".into());
        std::fs::create_dir_all(crate::screens::dir()).unwrap();
        let root = root_dir();
        let now = now_ms();
        let old = Action { args: vec!["x".repeat(MAX_BYTES as usize)], ..act(now - 172_800_000, 1, "click", &[], None) };
        let recent = act(now, 1, "key", &[], None);
        let contents = format!("{}\n{}\n", action_line(&old).unwrap(), action_line(&recent).unwrap());
        assert!(contents.len() as u64 > MAX_BYTES && (contents.len() as u64) < MAX_BYTES * 2);
        let mut targets = Vec::new();
        for name in ["compact", "prune"] {
            let path = root.join(name);
            std::fs::create_dir_all(&path).unwrap();
            let retained = PathBuf::from(format!("{name}-retained.jsonl"));
            std::fs::write(&retained, &contents).unwrap();
            std::fs::hard_link(&retained, path.join("actions.jsonl")).unwrap();
            let frame = Frame { width: 1, height: 1, rgba: vec![1; 4] };
            Writer::write_frames(&path, [now - 259_200_000, now - 172_800_000, now].into_iter().map(|at| (frame.clone(), at, true)).collect()).unwrap();
            targets.push((path, retained));
        }
        let caller = ensure_screen_dir_fd(&root, "caller").unwrap();
        let _recorder = olo_screen_codec::history_files::lock_recorder(caller.as_fd()).unwrap();
        record_in(&root, "compact", &act(now + 1, 1, "scroll", &[], None));
        prune(Some(86_400_000), "caller", None);
        let unchanged = targets
            .iter()
            .map(|(path, retained)| {
                let action_path = path.join("actions.jsonl");
                let target_meta = std::fs::metadata(retained).unwrap();
                let action_meta = std::fs::metadata(&action_path).unwrap();
                (target_meta.ino() == action_meta.ino(), target_meta.nlink(), std::fs::read_to_string(&action_path).unwrap() == contents, olo_screen_codec::olof::index_dir(path).len())
            })
            .collect::<Vec<_>>();
        assert_eq!(unchanged, [(true, 2, true, 3); 2]);
        for (_, retained) in targets {
            assert_eq!(std::fs::read_to_string(retained).unwrap(), contents);
        }
    }

    #[test]
    fn history_followup_append_and_prune_share_a_stable_lock() {
        use std::sync::mpsc;
        use std::time::Duration;
        if crate::private_test_process(concat!(module_path!(), "::history_followup_append_and_prune_share_a_stable_lock"), "history-lock-") {
            return;
        }
        crate::screens::keep_in_test_folders("screens".into());
        std::fs::create_dir_all(crate::screens::dir()).unwrap();
        let root = root_dir();
        let caller = ensure_screen_dir_fd(&root, "caller").unwrap();
        let _recorder = olo_screen_codec::history_files::lock_recorder(caller.as_fd()).unwrap();
        let now = now_ms();
        let old = act(now - 172_800_000, 1, "click", &[], None);
        let new = act(now, 1, "key", &[], None);
        record_in(&root, "qa", &old);
        let dfd = open_screen_dir_fd(&root, "qa").unwrap();
        let lock = openat_regular(&dfd, "actions.lock", libc::O_RDWR | libc::O_CREAT, 0o600).unwrap();
        assert_eq!(unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) }, 0);
        let (started, began) = mpsc::channel();
        let (finished, done) = mpsc::channel();
        let (worker_root, worker_action) = (root.clone(), new.clone());
        let worker = std::thread::spawn(move || {
            started.send(()).unwrap();
            record_in(&worker_root, "qa", &worker_action);
            finished.send(()).unwrap();
        });
        began.recv_timeout(Duration::from_secs(2)).unwrap();
        let finished_while_locked = done.recv_timeout(Duration::from_millis(500)).is_ok();
        prune(Some(86_400_000), "caller", None);
        let unpruned = read_in(&root, "qa") == [old];
        drop(lock);
        worker.join().unwrap();
        prune(Some(86_400_000), "caller", None);
        assert_eq!((finished_while_locked, unpruned, read_in(&root, "qa")), (false, true, vec![new]));
    }

    #[test]
    fn history_followup_rewrites_never_truncate_an_existing_temp_hard_link() {
        if crate::private_test_process(concat!(module_path!(), "::history_followup_rewrites_never_truncate_an_existing_temp_hard_link"), "history-rewrite-links-") {
            return;
        }
        crate::screens::keep_in_test_folders("screens".into());
        std::fs::create_dir_all(crate::screens::dir()).unwrap();
        let root = root_dir();
        let now = now_ms();
        let old = act(now - 172_800_000, 1, "click", &[], None);
        let recent = act(now, 1, "key", &[], None);
        let large = Action { args: vec!["x".repeat(MAX_BYTES as usize)], ..old.clone() };
        record_in(&root, "compact", &large);
        record_in(&root, "prune", &old);
        let compact_link = dir("compact").join(format!(".actions.{}.tmp", std::process::id()));
        let prune_link = dir("prune").join(format!(".actions-prune.{}.tmp", std::process::id()));
        let compact_target = Path::new("compact-target");
        let prune_target = Path::new("prune-target");
        for (target, link) in [(compact_target, &compact_link), (prune_target, &prune_link)] {
            std::fs::write(target, b"unrelated file").unwrap();
            std::fs::hard_link(target, link).unwrap();
        }
        // Keep two actions so the compaction discards a real older row.
        let mut log = std::fs::OpenOptions::new().append(true).open(dir("compact").join("actions.jsonl")).unwrap();
        writeln!(log, "{}", action_line(&recent).unwrap()).unwrap();
        drop(log);
        let next = act(now + 1, 1, "scroll", &[], None);
        record_in(&root, "compact", &next);
        let caller = ensure_screen_dir_fd(&root, "caller").unwrap();
        let _recorder = olo_screen_codec::history_files::lock_recorder(caller.as_fd()).unwrap();
        prune(Some(86_400_000), "caller", None);
        assert_eq!((std::fs::read(compact_target).unwrap(), std::fs::read(prune_target).unwrap()), (b"unrelated file".to_vec(), b"unrelated file".to_vec()));
        assert_eq!(read_in(&root, "compact"), [recent, next]);
        assert!(!dir("prune").join("actions.jsonl").exists());
    }

    #[test]
    fn history_followup_failed_rewrite_keeps_the_actions_and_media() {
        use olo_screen_codec::{Frame, Writer};
        if crate::private_test_process(concat!(module_path!(), "::history_followup_failed_rewrite_keeps_the_actions_and_media"), "history-rewrite-fail-") {
            return;
        }
        crate::screens::keep_in_test_folders("screens".into());
        std::fs::create_dir_all(crate::screens::dir()).unwrap();
        let root = root_dir();
        let now = now_ms();
        let old = act(now - 172_800_000, 1, "click", &[], None);
        let recent = act(now, 1, "key", &[], None);
        record_in(&root, "qa", &old);
        record_in(&root, "qa", &recent);
        let path = dir("qa");
        let frame = Frame { width: 1, height: 1, rgba: vec![1; 4] };
        Writer::write_frames(&path, [now - 259_200_000, now - 172_800_000, now].into_iter().map(|at| (frame.clone(), at, true)).collect()).unwrap();
        let caller = ensure_screen_dir_fd(&root, "caller").unwrap();
        let _recorder = olo_screen_codec::history_files::lock_recorder(caller.as_fd()).unwrap();
        let before = olo_screen_codec::olof::index_dir(&path);
        let mut limit: libc::rlimit = unsafe { std::mem::zeroed() };
        assert_eq!(unsafe { libc::getrlimit(libc::RLIMIT_FSIZE, &mut limit) }, 0);
        let restricted = libc::rlimit { rlim_cur: 1, rlim_max: limit.rlim_max };
        // Only this private test process has the temporary file-size limit.
        let old_signal = unsafe { libc::signal(libc::SIGXFSZ, libc::SIG_IGN) };
        assert_ne!(old_signal, libc::SIG_ERR);
        assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_FSIZE, &restricted) }, 0);
        prune(Some(86_400_000), "caller", None);
        assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_FSIZE, &limit) }, 0);
        assert_ne!(unsafe { libc::signal(libc::SIGXFSZ, old_signal) }, libc::SIG_ERR);
        let leftovers: Vec<_> = std::fs::read_dir(&path).unwrap().flatten().filter(|e| e.file_name().to_string_lossy().starts_with(".actions-prune.")).collect();
        assert_eq!((read_in(&root, "qa"), olo_screen_codec::olof::index_dir(&path), leftovers.len()), (vec![old, recent], before, 0));
    }

    #[test]
    fn stats_from_a_history() {
        let h = vec![
            act(1_000, 900, "start", &[], None),
            act(5_000, 100, "run", &["/usr/bin/olo-styled-edit", "notes.txt"], None),
            act(6_000, 50, "click", &["--name", "Save"], None),
            act(7_000, 30, "click", &["--name", "Nope"], Some("nothing matches")),
            // Ten minutes later: the gap isn't use.
            act(607_000, 40, "key", &["Cmd+S"], None),
            act(608_000, 10, "stop", &[], None),
        ];
        let s = stats("agent", &h, false, 700_000);
        assert_eq!((s.started, s.last_used), (Some(1_000), Some(608_010)));
        assert_eq!(s.ran_ms, 607_000);
        assert_eq!(s.actions["click"], 2);
        assert_eq!(s.programs["olo-styled-edit"], 1);
        assert_eq!(s.failed, 1);
        // `run NAME --quick env …` and `run NAME env …` are the same
        // program, however the history kept the run's own options.
        let runs = vec![
            act(1_000, 10, "run", &["--quick", "env", "OLO_X=1", "olo-tracker"], None),
            act(2_000, 10, "run", &["env", "OLO_X=1", "olo-tracker"], None),
            act(3_000, 10, "run", &["--", "/usr/bin/env", "olo-tracker"], None),
            act(4_000, 10, "run", &["--quick"], Some("no program to run")),
            // (Not found: not counted as run.)
            act(4_500, 10, "run", &["olo-no-such-program"], Some("olo-no-such-program wasn't found")),
            act(4_600, 10, "run", &["env", "OLO_X=1"], Some("it couldn't be started")),
        ];
        let ran = stats("agent", &runs, false, 5_000);
        assert_eq!(ran.programs.get("env"), Some(&3), "the failed env run not counted");
        assert!(!ran.programs.contains_key("olo-no-such-program"), "{:?}", ran.programs);
        assert_eq!(ran.failed, 3);
        assert!(!ran.programs.contains_key("--quick") && !ran.programs.contains_key("--"), "{:?}", ran.programs);
        assert_eq!(run_program(&["olo-styled-edit".to_owned()]), Some("olo-styled-edit"));
        assert_eq!(run_program(&[]), None);
        // Only run's own options are skipped: a program named "-report"
        // is that program (as olo-screen starts it), and after `--` too.
        let a = |v: &[&str]| v.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        assert_eq!(run_argv(&a(&["-report", "--x"])), a(&["-report", "--x"]));
        assert_eq!(run_program(&a(&["-report"])), Some("-report"));
        assert_eq!(run_argv(&a(&["--quick", "--", "-report"])), a(&["-report"]));
        assert_eq!(run_argv(&a(&["--", "--", "x"])), a(&["--", "x"]), "one `--` ends the options");
        // The actions' own time and the short gaps between them, not the
        // ten minutes.
        assert_eq!(s.active_ms, 900 + 100 + 50 + 30 + 40 + 10 + (5_000 - 1_900) + (6_000 - 5_100) + (7_000 - 6_050) + (608_000 - 607_040));
        // Still running: up to now.
        let running = stats("agent", &h[..5], true, 700_000);
        assert_eq!(running.ran_ms, 699_000);
    }

    #[test]
    fn reads_what_was_added() {
        let folder = crate::test_dir::new("olo-screen-pane-history-");
        let state = folder.path();
        let root = state.join("olo/screens");
        let name = "reader-test";
        let sdir = screen_dir_in(&root, name).unwrap();
        assert!(sdir.starts_with(state), "test path escaped scratch folder: {}", sdir.display());
        let path = sdir.join("actions.jsonl");
        let mut r = Reader::default();
        assert_eq!(r.more_from(&path), (vec![], false));
        record_in(&root, name, &act(1, 1, "start", &[], None));
        record_in(&root, name, &act(2, 1, "click", &["--name", "Save"], None));
        let (got, reset) = r.more_from(&path);
        assert!(reset);
        assert_eq!(got.len(), 2);
        assert_eq!(r.more_from(&path), (vec![], false));
        // A line half written waits for its end.
        let line = serde_json::to_string(&act(3, 1, "key", &["Cmd+S"], None)).unwrap();
        let (head, tail) = line.split_at(10);
        std::fs::OpenOptions::new().append(true).open(&path).unwrap().write_all(head.as_bytes()).unwrap();
        assert_eq!(r.more_from(&path), (vec![], false));
        std::fs::OpenOptions::new().append(true).open(&path).unwrap().write_all(format!("{tail}\n").as_bytes()).unwrap();
        assert_eq!(r.more_from(&path), (vec![act(3, 1, "key", &["Cmd+S"], None)], false));
        // Cut down (or replaced): all of it again.
        std::fs::write(&path, serde_json::to_string(&act(9, 1, "stop", &[], None)).unwrap() + "\n").unwrap();
        let (got, reset) = r.more_from(&path);
        assert!(reset && got.len() == 1 && got[0].kind == "stop");
        // Clear History takes its actions and frames, not the screen nor
        // what its programs keep there.
        std::fs::write(sdir.join("frames-0000000000000001.olof"), b"x").unwrap();
        for kept in ["screen.json", "title", "passwords.vault"] {
            std::fs::write(sdir.join(kept), b"{}").unwrap();
        }
        std::fs::create_dir_all(sdir.join("google-chrome")).unwrap();
        clear_in(&root, name).unwrap();
        assert_eq!(r.more_from(&path), (vec![], true));
        let mut left: Vec<String> = std::fs::read_dir(&sdir).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
        left.sort();
        assert_eq!(left, ["actions.lock", "google-chrome", "passwords.vault", "screen.json", "title"]);
        // Listed still, with no history: a screen made and stopped
        // before an agent did anything on it.
        assert!(names_in(&root).contains(&name.to_owned()), "{:?}", names_in(&root));
        std::fs::create_dir_all(root.join("not-a-screen")).unwrap();
        assert!(!names_in(&root).contains(&"not-a-screen".to_owned()));
        // What another program writes of a screen (Passwords: a passkey
        // used there without asking) is verified in an isolated child process
        // with XDG_STATE_HOME set at launch (zero env mutation in this process).
        let exe = std::env::current_exe().unwrap();
        let child = std::process::Command::new(exe)
            .args(["history::tests::reads_keychain_log_child", "--ignored", "--exact"])
            .env("XDG_STATE_HOME", state)
            .env("OLO_HISTORY_CHILD_NAME", name)
            .status()
            .unwrap();
        assert!(child.success(), "child keychain log check failed");
        let (got, _) = r.more_from(&path);
        assert_eq!(got.len(), 1);
        assert_eq!((got[0].kind.as_str(), got[0].args.as_slice()), ("passkey", &["example.com".to_owned(), "Example (ann)".to_owned()][..]));
        assert!(got[0].line().contains("passkey example.com \"Example (ann)\""), "{}", got[0].line());
        assert!(got[0].mentions("example.com") && got[0].at > 1_700_000_000_000);
    }

    #[test]
    #[ignore]
    fn reads_keychain_log_child() {
        let state = std::env::var_os("XDG_STATE_HOME").expect("XDG_STATE_HOME must point to scratch dir");
        let state = std::fs::canonicalize(state).unwrap();
        assert_eq!(state.parent(), Some(crate::test_dir::root().as_path()), "refusing to run outside test scratch");
        assert!(state.file_name().unwrap().as_encoded_bytes().starts_with(b"olo-screen-pane-history-"), "unexpected history folder: {state:?}");
        let name = std::env::var("OLO_HISTORY_CHILD_NAME").unwrap_or_else(|_| "reader-test".into());
        std::fs::write(state.join("keychain-ready"), []).unwrap();
        let receipt = olo_keychain::shared::log_queued(&name, "passkey", &["example.com".into(), "Example (ann)".into()]).unwrap();
        std::fs::write(state.join("keychain-returned"), []).unwrap();
        let result = receipt.recv_timeout(std::time::Duration::from_secs(6)).unwrap();
        assert_eq!(result.is_err(), matches!(name.as_str(), "fifo" | "alias" | "../escaped"));
    }

    #[test]
    fn history_fix1_keychain_append_shares_the_lock_and_refuses_unsafe_paths() {
        use std::process::{Child, ExitStatus};
        use std::time::{Duration, Instant};
        struct Fixture(Child);
        impl Drop for Fixture {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        fn wait(child: &mut Child, timeout: Duration) -> Option<ExitStatus> {
            let deadline = Instant::now() + timeout;
            loop {
                if let Some(status) = child.try_wait().unwrap() {
                    return Some(status);
                }
                if Instant::now() >= deadline {
                    return None;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        let folder = crate::test_dir::new("olo-screen-pane-history-");
        let state = folder.path();
        let root = state.join("olo/screens");
        let launch = |name: &str| {
            let marker = state.join("keychain-ready");
            let _ = std::fs::remove_file(&marker);
            let _ = std::fs::remove_file(state.join("keychain-returned"));
            let child = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["history::tests::reads_keychain_log_child", "--ignored", "--exact"])
                .env("XDG_STATE_HOME", state)
                .env("OLO_HISTORY_CHILD_NAME", name)
                .env_remove("OLO_SCREENS_STATE")
                .spawn()
                .unwrap();
            let fixture = Fixture(child);
            let deadline = Instant::now() + Duration::from_secs(3);
            while !marker.is_file() {
                assert!(Instant::now() < deadline, "keychain fixture didn't start");
                std::thread::sleep(Duration::from_millis(10));
            }
            fixture
        };
        let dfd = ensure_screen_dir_fd(&root, "qa").unwrap();
        let lock = olo_screen_codec::history_files::lock_actions(dfd.as_fd(), true).unwrap();
        let old = act(100, 1, "click", &[], None);
        std::fs::write(root.join("qa/actions.jsonl"), action_line(&old).unwrap()).unwrap();
        let mut app = launch("qa");
        let until = Instant::now() + Duration::from_millis(500);
        while !state.join("keychain-returned").is_file() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(10));
        }
        let returned_while_locked = state.join("keychain-returned").is_file();
        let while_locked = wait(&mut app.0, Duration::ZERO);
        let unchanged = std::fs::read_to_string(root.join("qa/actions.jsonl")).unwrap() == action_line(&old).unwrap();
        drop(lock);
        assert!(wait(&mut app.0, Duration::from_secs(3)).unwrap().success());
        let actions = read_in(&root, "qa");
        let fifo = root.join("fifo/actions.jsonl");
        std::fs::create_dir_all(fifo.parent().unwrap()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(CString::new(fifo.as_os_str().as_bytes()).unwrap().as_ptr(), 0o600) }, 0);
        let mut blocked = launch("fifo");
        let fifo_prompt = wait(&mut blocked.0, Duration::from_secs(1)).is_some_and(|status| status.success());
        if !fifo_prompt {
            let _reader = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK).open(&fifo).unwrap();
            assert!(wait(&mut blocked.0, Duration::from_secs(3)).unwrap().success());
        }
        use std::os::unix::fs::{FileTypeExt as _, OpenOptionsExt as _};
        assert!(std::fs::symlink_metadata(&fifo).unwrap().file_type().is_fifo());
        let outside = state.join("outside");
        std::fs::create_dir(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, root.join("alias")).unwrap();
        for name in ["alias", "../escaped"] {
            let mut app = launch(name);
            assert!(wait(&mut app.0, Duration::from_secs(3)).unwrap().success());
        }
        assert_eq!(
            (
                returned_while_locked,
                while_locked.is_none(),
                unchanged,
                fifo_prompt,
                actions.len(),
                outside.join("actions.jsonl").exists(),
                root.parent().unwrap().join("escaped/actions.jsonl").exists()
            ),
            (true, true, true, true, 2, false, false)
        );
        assert_eq!(actions[0], old);
        assert_eq!(actions[1].kind, "passkey");
    }

    #[test]
    fn astra_f24_history_ops_reject_path_escape_in_scratch() {
        let folder = crate::test_dir::new("olo-screen-pane-f24-hist-");
        let scratch = folder.path();
        let root = scratch.join("screens");
        std::fs::create_dir_all(&root).unwrap();

        for bad in ["../escape", "a/b", "", ".", ".."] {
            assert!(screen_dir_in(&root, bad).is_err(), "screen_dir_in must reject {bad:?}");
            assert!(set_title_in(&root, &root.join("runtime"), bad, Some("oops")).is_err(), "set_title_in must reject {bad:?}");
            assert!(set_archived_in(&root, bad, true).is_err(), "set_archived_in must reject {bad:?}");
            assert!(clear_in(&root, bad).is_err(), "clear_in must reject {bad:?}");
            assert!(trash_in(&root, bad).is_err(), "trash_in must reject {bad:?}");
        }
        // Guard: nothing escaped into `scratch` outside `screens/`.
        assert!(!scratch.join("escape").exists());
    }

    #[test]
    fn lines_say_what_was_done_and_found() {
        let mut a = act(0, 42, "click", &["--name", "Save As…"], None);
        a.result = Some(serde_json::json!({"matched": {"role": "Button", "name": "Save", "center": [640.0, 320.0]}}));
        assert!(a.line().ends_with("click --name \"Save As…\"  → Button \"Save\" at 640,320  (42 ms)"), "{}", a.line());
        assert!(a.mentions("button") && a.mentions("save as") && !a.mentions("tracker"));
        let failed = act(0, 5, "click", &["--name", "Nope"], Some("nothing matches"));
        assert!(failed.line().contains("✗ nothing matches"));
    }

    #[test]
    fn review2_f6_symlink_screen_dir_rejected_and_clear_leaves_target_intact() {
        let folder = crate::test_dir::new("olo-screen-pane-r2-f6-");
        let scratch = folder.path();
        let root = scratch.join("screens");
        std::fs::create_dir_all(&root).unwrap();

        // Real screen `victim` with actions and a recorded `.olof` file.
        record_in(&root, "victim", &act(1_000, 10, "click", &[], None));
        let victim_dir = root.join("victim");
        let victim_olof = victim_dir.join("frames-0000000000001000.olof");
        std::fs::write(&victim_olof, b"OLOFRM1\n").unwrap();

        // Symlink `screens/alias -> screens/victim`.
        std::os::unix::fs::symlink(&victim_dir, root.join("alias")).unwrap();

        assert!(!names_in(&root).contains(&"alias".to_owned()), "symlink dir must not be listed by names_in");
        assert!(names_in(&root).contains(&"victim".to_owned()));
        assert!(read_in(&root, "alias").is_empty(), "read_in must refuse symlink screen dir");
        assert!(clear_in(&root, "alias").is_err(), "clear_in must refuse symlink screen dir");
        assert!(set_title_in(&root, &root.join("runtime"), "alias", Some("Hijacked")).is_err(), "set_title_in must refuse symlink screen dir");
        assert!(set_archived_in(&root, "alias", true).is_err(), "set_archived_in must refuse symlink screen dir");

        // Victim's actions and recordings MUST remain completely intact!
        assert_eq!(read_in(&root, "victim").len(), 1);
        assert!(victim_olof.is_file(), "victim's .olof must not be deleted through symlink alias");
    }

    #[test]
    fn active_time_counts_overlapping_actions_once_in_either_order() {
        let mut h = [
            act(1_000, 500, "run", &["editor"], None),
            act(1_100, 50, "click", &[], None),
            act(1_300, 500, "type", &[], None),
            act(2_000, 100, "click", &[], None),
            act(90_000, 200, "click", &[], None),
        ];
        for _ in 0..2 {
            let s = stats("qa", &h, false, 100_000);
            assert_eq!(s.active_ms, 1_100 + 200);
            assert_eq!(s.last_used, Some(90_200));
            h.reverse();
        }
    }

    #[test]
    fn review2_f55_stats_saturates_overflowing_action_timestamps() {
        let h = vec![act(u64::MAX - 5, 100, "start", &[], None), act(u64::MAX - 2, u64::MAX, "click", &[], None)];
        let s = stats("overflow", &h, true, u64::MAX);
        assert_eq!(s.last_used, Some(u64::MAX));
        assert_eq!(s.active_ms, u64::MAX);
    }

    #[test]
    fn oversized_placeholder_detected_formatted_and_skipped_in_wall_clock_stats() {
        let oversized = Action { at: 0, ms: 0, kind: "oversized".into(), args: vec![], result: None, error: None, ..Default::default() };
        assert!(oversized.is_oversized());
        assert_eq!(oversized.line(), "—  Action too large to show");
        let normal = act(1_750_000_000_000, 25, "click", &["--name", "OK"], None);
        assert!(!normal.is_oversized());
        let h = vec![normal.clone(), oversized, act(1_750_000_005_000, 15, "type", &["hi"], None)];
        let s = stats("qa", &h, false, 1_750_000_010_000);
        assert_eq!(s.actions.values().sum::<usize>(), 3);
        assert_eq!(s.last_used, Some(1_750_000_005_015));
        assert_eq!(s.active_ms, 5_015);
    }

    #[test]
    fn round3_f20_f23_root_and_last_used_fast_tail() {
        // Finding 20: history::root() must sit directly under olo_xdg::state_dir()/screens,
        // never double-nesting `olo/olo/screens`.
        // (In this crate's tests the root is the tests' own folder, never the person's:
        // `screens::own_folders`. What a program gets is what is under it here.)
        assert!(root().starts_with(crate::test_dir::root()) && root().ends_with("state/screens"), "{:?}", root());
        let r = olo_xdg::screens_state_dir();
        let s = r.to_string_lossy();
        assert!(!s.ends_with("/olo/olo/screens"), "unexpected double-nested history root: {s}");

        // Finding 23: last_used_fast reads only the <=64 KiB tail and matches full read_in
        // even when actions.jsonl is well over 64 KiB (and ignores trailing oversized placeholders).
        let folder = crate::test_dir::new("olo-hist-r3-f23-");
        let scratch = folder.path();
        std::fs::create_dir_all(scratch.join("big")).unwrap();
        let mut content = String::new();
        for i in 0..800u64 {
            let line = serde_json::to_string(&act(1_750_000_000_000 + i * 1000, 15, "type", &[&format!("padding-payload-{i:04}-{}", "x".repeat(80))], None)).unwrap();
            content.push_str(&line);
            content.push('\n');
        }
        assert!(content.len() > 80 * 1024, "fixture must exceed 64 KiB tail window");
        let last_ts = 1_750_000_000_000 + 799 * 1000 + 15;
        // Append an oversized placeholder after the final real action: must still find `last_ts`.
        content.push_str(&serde_json::to_string(&Action { at: 0, ms: 0, kind: "oversized".into(), args: vec![], result: None, error: None, ..Default::default() }).unwrap());
        content.push('\n');
        std::fs::write(scratch.join("big/actions.jsonl"), content).unwrap();

        assert_eq!(last_used_fast_in(scratch, "big"), Some(last_ts));
    }

    #[test]
    fn final_pass_b11_f23_last_used_fast_handles_single_line_over_64kib_and_rejects_corrupt() {
        let folder = crate::test_dir::new("olo-hist-b11-f23-");
        let scratch = folder.path();
        std::fs::create_dir_all(scratch.join("huge")).unwrap();

        // Single action line whose payload is > 90 KiB (exceeds 64 KiB tail read):
        // bounded reverse backscan must still find its timestamp without parsing a whole 16 MiB file.
        let earlier = serde_json::to_string(&act(1_750_000_000_000, 10, "start", &[], None)).unwrap();
        let big_payload = "Z".repeat(96 * 1024);
        let huge_line = serde_json::to_string(&act(1_750_000_050_000, 42, "type", &[&big_payload], None)).unwrap();
        assert!(huge_line.len() > 90 * 1024, "test line must exceed 64 KiB");
        std::fs::write(scratch.join("huge/actions.jsonl"), format!("{earlier}\n{huge_line}\n")).unwrap();

        assert_eq!(last_used_fast_checked_in(scratch, "huge").unwrap(), Some(1_750_000_050_042));

        // Corrupt non-empty file must return Err (never Ok(None)).
        std::fs::create_dir_all(scratch.join("corrupt")).unwrap();
        std::fs::write(scratch.join("corrupt/actions.jsonl"), "garbage-not-json\n").unwrap();
        assert!(last_used_fast_checked_in(scratch, "corrupt").is_err());

        // Missing or empty file returns Ok(None).
        std::fs::create_dir_all(scratch.join("empty")).unwrap();
        std::fs::write(scratch.join("empty/actions.jsonl"), "").unwrap();
        assert_eq!(last_used_fast_checked_in(scratch, "empty").unwrap(), None);
        assert_eq!(last_used_fast_checked_in(scratch, "absent").unwrap(), None);
    }

    #[test]
    fn history_timestamp_fix1_rewritten_large_action_keeps_its_header_and_last_used() {
        let folder = crate::test_dir::new("history-delayed-large-action-");
        let root = folder.path();
        record_in(root, "qa", &act(100, 50, "click", &[], None));
        let delayed = Action { args: vec!["z".repeat(96 * 1024)], ..act(100, 1, "type", &[], None) };
        record_in(root, "qa", &delayed);
        let contents = std::fs::read_to_string(root.join("qa/actions.jsonl")).unwrap();
        let row = contents.lines().last().unwrap();
        let parsed: serde_json::Value = serde_json::from_str(row).unwrap();
        assert_eq!(parsed["at"], 150);
        assert_eq!(parsed["ms"], 1);
        assert_eq!(parsed["args"][0].as_str().unwrap().len(), 96 * 1024);
        let header_first = row.starts_with(r#"{"at":150,"ms":1,"kind":"type","#);
        assert_eq!((last_used_fast_checked_in(root, "qa").ok().flatten(), header_first), (Some(151), true));
    }

    #[test]
    fn action_log_readers_require_utf8_json_objects() {
        let folder = crate::test_dir::new("history-object-rows-");
        let root = folder.path();
        std::fs::create_dir(root.join("qa")).unwrap();
        let log = root.join("qa/actions.jsonl");
        let valid = b" \t{\"at\":148,\"kind\":\"click\"}\r\n";
        let action = act(148, 0, "click", &[], None);
        let cases: &[&[u8]] = &[b"[150,0,\"click\"]", b"{\"at\":150,\"kind\":\"click\",\"args\":[\"bad\xff\"]}", b"\xc2\xa0{\"at\":150,\"kind\":\"click\"}", b"\x0b"];
        let mut results = Vec::new();
        for &invalid in cases {
            let contents = [valid.as_slice(), invalid, b"\n"].concat();
            std::fs::write(&log, contents).unwrap();
            let checked = Reader::default().more_checked_in(root, "qa").is_err();
            let full = read_in(root, "qa") == [action.clone()];
            let incremental = Reader::default().more_in(root, "qa").0 == [action.clone()];
            std::fs::write(&log, invalid).unwrap();
            let unterminated = Reader::default().more_checked_in(root, "qa").is_err();
            results.push((checked, full, incremental, unterminated));
        }
        assert_eq!(results, [(true, true, true, true); 4]);
        std::fs::write(&log, [valid.as_slice(), b" \t\r\n"].concat()).unwrap();
        assert_eq!(Reader::default().more_checked_in(root, "qa").unwrap().0, [action]);
    }

    #[test]
    fn action_log_host_export_indices_skip_rejected_giant_rows() {
        let folder = crate::test_dir::new("history-giant-indices-");
        std::fs::create_dir(folder.path().join("qa")).unwrap();
        let path = folder.path().join("qa/actions.jsonl");
        let pad = "x".repeat(MAX_BYTES as usize);
        let array = format!(r#"[150,0,"type",["{pad}"]]"#).into_bytes();
        let header = format!(r#"{{"at":150,"ms":0,"kind":"type","args":[42],"result":"{pad}"}}"#).into_bytes();
        let bad_utf8 = [format!(r#"{{"at":150,"kind":"type","args":["{pad}"#).as_bytes(), b"\xff\"]}"].concat();
        let valid = format!(r#"{{"at":150,"kind":"type","args":["{pad}"]}}"#).into_bytes();
        let after = b"\n{\"at\":151,\"kind\":\"click\"}\n{\"at\":152,\"kind\":\"scroll\"}\n";
        for (row, is_action) in [(array, false), (header, false), (bad_utf8, false), (valid, true)] {
            std::fs::write(&path, [row.as_slice(), after].concat()).unwrap();
            let all = read_in(folder.path(), "qa");
            assert_eq!(all.len(), if is_action { 3 } else { 2 });
            assert_eq!(all[usize::from(is_action)].kind, "click");
            assert_eq!(all[usize::from(is_action) + 1].kind, "scroll");
        }
    }

    #[test]
    fn a_rewrite_of_the_same_length_replaces_the_previous_actions() {
        let folder = crate::test_dir::new("history-rewritten-");
        let root = folder.path();
        std::fs::create_dir(root.join("qa")).unwrap();
        let path = root.join("qa/actions.jsonl");
        let mut checked = Reader::default();
        let mut plain = Reader::default();
        for (at, kind) in [(10, "move"), (11, "type")] {
            let row = act(at, 1, kind, &[], None);
            std::fs::write(&path, format!("{}\n", action_line(&row).unwrap())).unwrap();
            File::open(&path).unwrap().set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(at)).unwrap();
            assert_eq!(checked.more_checked_in(root, "qa").unwrap(), (vec![row.clone()], true));
            assert_eq!(plain.more_in(root, "qa"), (vec![row], true));
            assert_eq!(checked.more_checked_in(root, "qa").unwrap(), (Vec::new(), false));
        }
    }

    #[test]
    fn action_log_host_export_rejects_the_whole_file_over_the_limit() {
        let folder = crate::test_dir::new("history-total-limit-");
        std::fs::create_dir(folder.path().join("qa")).unwrap();
        let path = folder.path().join("qa/actions.jsonl");
        let click = r#"{"at":151,"kind":"click"}"#;
        let scroll = r#"{"at":152,"kind":"scroll"}"#;
        let giant = format!(r#"{{"at":150,"kind":"type","args":["{}"]}}"#, "x".repeat(olo_screen_codec::history_files::MAX_ACTION_LOG_READ_BYTES));
        let nine = format!(r#"{{"at":150,"kind":"type","args":["{}"]}}"#, "x".repeat(9 * 1024 * 1024));
        for contents in [format!("{giant}\n{click}\n{scroll}\n"), format!("{nine}\n{nine}\n{click}\n")] {
            std::fs::write(&path, contents).unwrap();
            assert!(read_in(folder.path(), "qa").is_empty());
            assert!(Reader::default().more_checked_in(folder.path(), "qa").is_err());
            assert!(Reader::default().more_in(folder.path(), "qa").0.is_empty());
        }
        std::fs::write(&path, format!("{click}\n{scroll}\n")).unwrap();
        let all = read_in(folder.path(), "qa");
        assert_eq!(all.iter().map(|action| action.kind.as_str()).collect::<Vec<_>>(), ["click", "scroll"]);
    }

    #[test]
    fn agy_r1_f6_corrupt_trailing_line_and_oversized_kind_in_args_and_placeholder_tail() {
        let folder = crate::test_dir::new("olo-hist-agyr1-f6-");
        let scratch = folder.path();

        // 1. Valid line 1 followed by truncated/corrupt line 2 MUST fail closed (never return line 1's timestamp).
        std::fs::create_dir_all(scratch.join("trailing-corrupt")).unwrap();
        let valid = serde_json::to_string(&act(1_750_000_000_000, 10, "click", &[], None)).unwrap();
        std::fs::write(scratch.join("trailing-corrupt/actions.jsonl"), format!("{valid}\n{{\"at\":1750000010000,\"ms\":\n")).unwrap();
        assert!(last_used_fast_checked_in(scratch, "trailing-corrupt").is_err(), "trailing corrupt line must fail closed");

        // 2. >64 KiB valid action whose `args` contain literal `"kind":"oversized"` must still return its timestamp!
        std::fs::create_dir_all(scratch.join("args-literal")).unwrap();
        let payload = format!(r#"prefix "kind":"oversized" {}"#, "A".repeat(80 * 1024));
        let huge_with_literal = serde_json::to_string(&act(1_750_000_100_000, 33, "type", &[&payload], None)).unwrap();
        assert!(huge_with_literal.len() > 70 * 1024);
        std::fs::write(scratch.join("args-literal/actions.jsonl"), format!("{valid}\n{huge_with_literal}\n")).unwrap();
        assert_eq!(last_used_fast_checked_in(scratch, "args-literal").unwrap(), Some(1_750_000_100_033));

        // 3. >64 KiB file ending with 70 KiB of valid `"oversized"` placeholders after an earlier real action
        //    scans past placeholders to find the real timestamp; a >64 KiB file of ONLY placeholders returns Ok(None).
        let ph_line = serde_json::to_string(&Action { at: 0, ms: 0, kind: "oversized".into(), args: vec![], result: None, error: None, ..Default::default() }).unwrap();
        let repeat_n = (72 * 1024) / (ph_line.len() + 1) + 2;
        let ph_block = format!("{ph_line}\n").repeat(repeat_n);
        assert!(ph_block.len() > 70 * 1024);

        std::fs::create_dir_all(scratch.join("ph-after-real")).unwrap();
        std::fs::write(scratch.join("ph-after-real/actions.jsonl"), format!("{valid}\n{ph_block}")).unwrap();
        assert_eq!(last_used_fast_checked_in(scratch, "ph-after-real").unwrap(), Some(1_750_000_000_010));

        std::fs::create_dir_all(scratch.join("ph-only")).unwrap();
        std::fs::write(scratch.join("ph-only/actions.jsonl"), &ph_block).unwrap();
        assert_eq!(last_used_fast_checked_in(scratch, "ph-only").unwrap(), None);
    }

    #[test]
    fn agy_r2_f1_tail_read_capped_at_snapshotted_len_survives_concurrent_append() {
        use std::io::Write as _;
        let folder = crate::test_dir::new("olo-hist-agyr2-f1-");
        let scratch = folder.path();

        // 1. > 64 KiB log: snapshot `len` BEFORE a concurrent append writes another JSON line.
        //    Reading `len - start` bytes (never `TAIL_BYTES + 1`) must NOT slice the appended `{`.
        let p_big = scratch.join("big-actions.jsonl");
        let mut content = String::new();
        for i in 0..700u64 {
            let line = serde_json::to_string(&act(1_750_000_000_000 + i * 1000, 15, "type", &[&format!("pad-{i:04}-{}", "x".repeat(80))], None)).unwrap();
            content.push_str(&line);
            content.push('\n');
        }
        assert!(content.len() > 64 * 1024);
        std::fs::write(&p_big, &content).unwrap();
        let snap_len = std::fs::metadata(&p_big).unwrap().len();
        let expected_ts = 1_750_000_000_000 + 699 * 1000 + 15;
        // Simulate concurrent `history::record_in` appending after `meta.len()` was snapshotted.
        let appended = serde_json::to_string(&act(1_750_009_999_000, 12, "click", &["10", "20"], None)).unwrap();
        let mut appender = std::fs::OpenOptions::new().append(true).open(&p_big).unwrap();
        writeln!(appender, "{appended}").unwrap();
        appender.flush().unwrap();
        let mut reader = std::fs::File::open(&p_big).unwrap();
        assert_eq!(last_used_fast_checked_from_file(&mut reader, snap_len, "qa").unwrap(), Some(expected_ts));

        // 2. < 64 KiB log whose snapshotted length sits near 64 KiB so a concurrent append crosses 65,537 bytes.
        let p_near = scratch.join("near-64k.jsonl");
        let filler = serde_json::to_string(&act(1_750_000_100_000, 20, "type", &[&"y".repeat(65_400)], None)).unwrap();
        let near_content = format!("{filler}\n");
        assert!(near_content.len() < 64 * 1024 && near_content.len() > 65_400);
        std::fs::write(&p_near, &near_content).unwrap();
        let near_snap_len = std::fs::metadata(&p_near).unwrap().len();
        let mut appender2 = std::fs::OpenOptions::new().append(true).open(&p_near).unwrap();
        writeln!(appender2, "{}", serde_json::to_string(&act(1_750_009_999_500, 5, "type", &[&"z".repeat(200)], None)).unwrap()).unwrap();
        appender2.flush().unwrap();
        let mut reader2 = std::fs::File::open(&p_near).unwrap();
        assert_eq!(last_used_fast_checked_from_file(&mut reader2, near_snap_len, "qa").unwrap(), Some(1_750_000_100_020));
    }

    #[test]
    fn r3_polish_astra_f10_neon_f7_reader_more_checked_fails_closed_on_unreadable_and_corrupt() {
        use std::os::unix::fs::PermissionsExt as _;
        let folder = crate::test_dir::new("olo-hist-r3-f10-");
        let scratch = folder.path();
        std::fs::create_dir_all(scratch.join("qa")).unwrap();

        // 1. Absent or empty file -> Ok(([], _)) (verified empty).
        let mut reader = Reader::default();
        assert_eq!(reader.more_checked_in(scratch, "qa").unwrap().0.len(), 0);
        let log_path = scratch.join("qa/actions.jsonl");
        std::fs::write(&log_path, "").unwrap();
        assert_eq!(reader.more_checked_in(scratch, "qa").unwrap().0.len(), 0);

        // 2. Corrupt JSON line -> Err (never silent Ok([])).
        std::fs::write(&log_path, "not-valid-json\n").unwrap();
        let err = reader.more_checked_in(scratch, "qa").unwrap_err();
        assert!(err.contains("corrupt") || err.contains("unreadable"), "expected corrupt error, got: {err}");

        // 3. Valid line followed by corrupt line -> Err (fails closed).
        let valid = serde_json::to_string(&act(1_750_000_000_000, 12, "click", &["10", "20"], None)).unwrap();
        std::fs::write(&log_path, format!("{valid}\n{{broken\n")).unwrap();
        assert!(reader.more_checked_in(scratch, "qa").is_err(), "corrupt trailing line must return Err");

        // 4. Unreadable (chmod 000) -> Err when running as non-root.
        std::fs::write(&log_path, format!("{valid}\n")).unwrap();
        std::fs::set_permissions(&log_path, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::File::open(&log_path).is_err() {
            assert!(reader.more_checked_in(scratch, "qa").is_err(), "unreadable actions.jsonl must return Err");
        }
        std::fs::set_permissions(&log_path, std::fs::Permissions::from_mode(0o644)).unwrap();

        // 5. Once repaired, reader recovers cleanly with reset = true and returns the valid action.
        let (recovered, reset) = reader.more_checked_in(scratch, "qa").expect("recover after repair");
        assert!(reset, "recovery after unreadability/corruption must emit reset = true");
        assert_eq!(recovered.len(), 1);
        assert_eq!(recovered[0].kind, "click");

        // A repair that removes only a corrupt append must restore the earlier rows too.
        let mut file = std::fs::OpenOptions::new().append(true).open(&log_path).unwrap();
        let len = file.metadata().unwrap().len();
        file.write_all(b"{broken\n").unwrap();
        assert!(reader.more_checked_in(scratch, "qa").is_err());
        file.set_len(len).unwrap();
        assert_eq!(reader.more_checked_in(scratch, "qa").unwrap(), (recovered, true));
    }
}
