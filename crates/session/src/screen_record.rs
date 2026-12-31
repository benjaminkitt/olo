//! The launcher opens its draft before starting the supervisor. Hold that
//! inode, even if the name disappears before the first watchdog reply.
//! Only a completed launch replaces the saved screen options.
use super::{Session, identity, runtime_dir, upgrade};
use olo_kit_base::{
    files::{
        Identity,
        entry::{Entry, Held, System},
    },
    watch::{self, Watch},
};
use serde::{Deserialize, Serialize};
use std::{
    ffi::OsStr,
    fs::{File, TryLockError},
    io::ErrorKind,
    os::unix::fs::{FileExt as _, MetadataExt as _},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Instant,
};

pub(super) const READER: &[u8] = b"olo-session/screen-record/1";
pub(super) const READER_ENV: &str = "OLO_SCREEN_RECORD_READER";

/// The private reader is a read-only regular file on Agent Screens.
/// Leave the login's socket to Passwords. An older supervisor sends
/// only a receipt and can still resume from the matching published file.
pub(super) fn take_reader() -> Option<File> {
    use std::os::fd::{FromRawFd as _, RawFd};
    let number = std::env::var_os(READER_ENV)?;
    // SAFETY: startup, before any threads or children.
    unsafe { std::env::remove_var(READER_ENV) };
    if std::env::var_os("OLO_UPGRADE_FD").as_ref() != Some(&number) {
        return None;
    }
    let fd: RawFd = number.to_str()?.parse().ok()?;
    if fd < 3 {
        return None;
    }
    // SAFETY: exec_private hands us one open file. No other thread
    // can use it yet. Claim it once and restore close-on-exec first.
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        if flags < 0 || flags & (libc::O_ACCMODE | libc::O_PATH) != libc::O_RDONLY || libc::fcntl(fd, libc::F_GETFD) != 0 {
            return None;
        }
        std::env::remove_var("OLO_UPGRADE_FD");
        let reader = File::from_raw_fd(fd);
        if libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) != 0 {
            return None;
        }
        reader.metadata().ok()?.is_file().then_some(reader)
    }
}

/// The launch token and record contents stay out of the environment.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(super) struct Receipt {
    record: Identity,
    #[serde(default)]
    mode: Option<u32>,
    settings: Identity,
    life: Identity,
    wayland: (u64, u64),
    ipc: (u64, u64),
}

pub(super) enum Action {
    Watch,
    RestoreWayland,
    DisplacedIpc,
}

pub(super) struct Record {
    name: String,
    entry: Entry,
    life: Entry,
    lock: File,
    file: File,
    previous: Option<File>,
    saved: Option<Saved>,
    _watch: Watch,
    changed: Arc<AtomicBool>,
    pending: Option<Instant>,
}

struct Saved {
    id: Identity,
    mode: u32,
    bytes: Vec<u8>,
    generation: Generation,
    settings: Entry,
    kept: File,
    options: Identity,
}

// An owner can change panes within one launch. Only the screen's
// generation matters, and no controller details are carried over.
#[derive(Deserialize, PartialEq)]
struct Generation {
    screen_pid: u32,
    screen_started: u64,
    screen_start_ticks: u64,
}

#[derive(Deserialize, PartialEq)]
struct Options {
    width: i32,
    height: i32,
    scale: f64,
    sound: bool,
}

#[derive(Deserialize)]
struct Launch {
    name: String,
    wayland_display: String,
    olo_socket: PathBuf,
    pid: u32,
    start_ticks: u64,
    started: u64,
    launch_token: [u8; 16],
    #[serde(flatten)]
    options: Options,
}

fn owned(entry: &Entry) -> Option<File> {
    let file = entry.read_file().ok()?;
    let meta = file.metadata().ok()?;
    // SAFETY: geteuid takes no arguments.
    (meta.uid() == unsafe { libc::geteuid() } && meta.mode() & 0o022 == 0 && meta.nlink() == 1).then_some(file)
}

fn contents(file: &File, limit: u64) -> Option<Vec<u8>> {
    let n = file.metadata().ok()?.len();
    if n == 0 || n > limit {
        return None;
    }
    let mut bytes = vec![0; n as usize];
    file.read_exact_at(&mut bytes, 0).ok()?;
    Some(bytes)
}

fn same(entry: &Entry, file: &File, id: Identity) -> Option<()> {
    let meta = file.metadata().ok()?;
    entry.in_its_folder().ok()?;
    (meta.nlink() == 1 && meta.mode() & 0o022 == 0 && Identity::of(&meta) == id && entry.look().ok()? == Held::File(id)).then_some(())
}

impl Record {
    fn open(s: &Session, draft: Option<&OsStr>, reader: Option<File>) -> Option<Self> {
        if !s.agent_screen() {
            return None;
        }
        let name = olo_xdg::screen()?;
        if name.len() > 40 || !name.as_bytes().first().is_some_and(u8::is_ascii_alphanumeric) || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-') {
            return None;
        }
        let dir = olo_xdg::screens_runtime_dir(&runtime_dir());
        let root = std::fs::symlink_metadata(&dir).ok()?;
        // SAFETY: geteuid takes no arguments.
        if !root.is_dir() || root.uid() != unsafe { libc::geteuid() } || root.mode() & 0o022 != 0 {
            return None;
        }
        let entry = Entry::leaf(&dir, format!("{name}.json").as_ref()).ok()?;
        let life = Entry::leaf(&dir, format!("{name}.lifecycle.lock").as_ref()).ok()?;
        let lock = owned(&life)?;
        let (file, previous) = if let Some(draft) = draft {
            if Path::new(draft).file_name() != Some(draft) || !draft.as_encoded_bytes().starts_with(b".olo-") {
                return None;
            }
            let file = owned(&Entry::leaf(&dir, draft).ok()?)?;
            if file.metadata().ok()?.len() != 0 {
                return None;
            }
            let dir = olo_xdg::screens_state_dir().join(&name);
            let previous = match std::fs::symlink_metadata(dir.join("screen.json")) {
                Err(e) if e.kind() == ErrorKind::NotFound => None,
                Ok(_) => Some(owned(&Entry::leaf(&dir, "screen.json".as_ref()).ok()?)?),
                Err(_) => return None,
            };
            (file, previous)
        } else {
            (reader.or_else(|| owned(&entry))?, None)
        };
        let changed = Arc::new(AtomicBool::new(true));
        let notify = changed.clone();
        let _watch = watch::watch([entry.path(), s.wayland_path(), s.ipc_path.clone()], move |_| notify.store(true, Ordering::Release))?;
        Some(Self { name, entry, life, lock, file, previous, saved: None, _watch, changed, pending: None })
    }

    pub(super) fn launch(s: &Session, draft: &OsStr) -> Option<Self> {
        Self::open(s, Some(draft), None)
    }

    pub(super) fn resume(s: &Session, mut expected: Receipt, reader: Option<File>) -> Option<Self> {
        if reader.is_some() != expected.mode.is_some() {
            return None;
        }
        let mut record = Self::open(s, None, reader)?;
        record.saved = Some(record.capture(s)?);
        let (actual, _) = record.handoff(s)?;
        // An older receipt did not carry the mode or pass a reader.
        if expected.mode.is_none() {
            expected.mode = actual.mode;
        }
        (actual == expected).then_some(record)
    }

    pub(super) fn handoff(&self, s: &Session) -> Option<(Receipt, &File)> {
        // An upgrade can precede the first ping. Capture a completed
        // launch here too. Only the new watchdog can authorize a repair.
        let pending;
        let saved = match &self.saved {
            Some(saved) => saved,
            None => {
                pending = self.capture(s)?;
                &pending
            }
        };
        self.missing(saved)?;
        self.check_owner(saved)?;
        Some((self.receipt(s, saved)?, &self.file))
    }

    fn receipt(&self, s: &Session, saved: &Saved) -> Option<Receipt> {
        let log = self.entry.folder().join("logs").join(format!("{}.log", self.name));
        let out = std::fs::metadata("/proc/self/fd/1").ok()?;
        if !out.is_file() || out.nlink() != 1 || out.mode() & 0o077 != 0 || identity(&log) != Some((out.dev(), out.ino())) || !s.holds_display() {
            return None;
        }
        let life = Identity::of(&self.lock.metadata().ok()?);
        same(&self.life, &self.lock, life)?;
        same(&saved.settings, &saved.kept, saved.options)?;
        if saved.settings.look_at("archived".as_ref()).ok()? != Held::Nothing {
            return None;
        }
        self.entry.in_its_folder().ok()?;
        // An upgrade can precede either socket repair. Pass the original
        // identities through exec. Publication checks both names on disk.
        let held = s.held_files();
        let wayland = held.wayland?;
        let ipc = held.ipc?;
        Some(Receipt { record: saved.id, mode: Some(saved.mode), settings: saved.options, life, wayland, ipc })
    }

    fn capture(&self, s: &Session) -> Option<Saved> {
        let meta = self.file.metadata().ok()?;
        // SAFETY: geteuid takes no arguments.
        if meta.uid() != unsafe { libc::geteuid() } || meta.mode() & 0o022 != 0 {
            return None;
        }
        let bytes = contents(&self.file, 64 * 1024)?;
        let launch: Launch = serde_json::from_slice(&bytes).ok()?;
        if launch.started == 0
            || launch.launch_token == [0; 16]
            || launch.pid != std::process::id()
            || launch.name != self.name
            || launch.olo_socket != s.ipc_path
            || launch.wayland_display != s.display
            || launch.start_ticks != upgrade::start_time(launch.pid as i32)?
        {
            return None;
        }
        let folder = olo_xdg::screens_state_dir().join(&self.name);
        if !std::fs::symlink_metadata(&folder).ok()?.is_dir() {
            return None;
        }
        let settings = Entry::leaf(&folder, "screen.json".as_ref()).ok()?;
        let kept = owned(&settings)?;
        let options = Identity::of(&kept.metadata().ok()?);
        if let Some(old) = &self.previous {
            let before = old.metadata().ok()?;
            if (options.dev, options.ino) == (before.dev(), before.ino()) {
                return None;
            }
        }
        if serde_json::from_slice::<Options>(&contents(&kept, 16 * 1024)?).ok()? != launch.options {
            return None;
        }
        let generation = Generation { screen_pid: launch.pid, screen_started: launch.started, screen_start_ticks: launch.start_ticks };
        Some(Saved { id: Identity::of(&meta), mode: meta.mode() & 0o777, bytes, generation, settings, kept, options })
    }

    // The listing can be replaced and removed before the next watchdog
    // reply. Refuse a surviving owner file from a different launch.
    fn check_owner(&self, saved: &Saved) -> Option<()> {
        let owner = Entry::leaf(self.entry.folder(), format!("{}.owner.json", self.name).as_ref()).ok()?;
        let id = match owner.look().ok()? {
            Held::Nothing => return Some(()),
            Held::File(id) => id,
            _ => return None,
        };
        let file = owned(&owner)?;
        let generation: Generation = serde_json::from_slice(&contents(&file, 64 * 1024)?).ok()?;
        same(&owner, &file, id)?;
        (generation == saved.generation).then_some(())
    }

    // One flag check on the supervisor's ordinary wake unless a file changed.
    pub(super) fn check(&mut self, s: &Session) -> Option<Action> {
        if self.changed.swap(false, Ordering::AcqRel) {
            self.pending = Some(Instant::now())
        }
        let Some(since) = self.pending else { return Some(Action::Watch) };
        // The ordinary watchdog rebinds a missing IPC socket. Require
        // another reply from its new server before publishing.
        if !s.watchdog.answered_after(since) {
            return Some(Action::Watch);
        }
        // A concurrent Stop might be waiting for us to exit.
        match self.lock.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => return Some(Action::Watch),
            Err(_) => return None,
        }
        let ok = self.check_locked(s);
        self.lock.unlock().ok()?;
        ok
    }

    fn check_locked(&mut self, s: &Session) -> Option<Action> {
        if self.saved.is_none() {
            self.saved = Some(self.capture(s)?);
            self.previous = None;
        }
        let record = self.saved.as_ref()?;
        let missing = self.missing(record)?;
        let proof = self.receipt(s, record)?;
        match s.listener_identity(&s.ipc_path) {
            Ok(Some(_)) => {}
            Err(_) => return Some(Action::Watch),
            Ok(None) => {
                // A different compositor can answer the watchdog forever.
                self.check_owner(record)?;
                self.changed.store(true, Ordering::Release);
                return Some(Action::DisplacedIpc);
            }
        }
        match s.listener_identity(&s.wayland_path()) {
            Ok(Some(_)) => {}
            Err(e) if e.kind() != ErrorKind::NotFound => return Some(Action::Watch),
            _ => {
                // IPC can still answer without a public display. Wait
                // for a new reply after the supervisor restores the name.
                self.check_owner(record)?;
                self.changed.store(true, Ordering::Release);
                return Some(Action::RestoreWayland);
            }
        }
        if missing {
            let mut draft = self.entry.draft(0o600).ok()?;
            draft.write(&record.bytes).ok()?;
            let restored = draft.seal(Some(record.mode)).ok()?;
            if self.receipt(s, record)? != proof || !self.missing(record)? {
                return None;
            }
            self.check_owner(record)?;
            if !s.owns_listener(&s.wayland_path()) || !s.owns_listener(&s.ipc_path) || !s.screen_server_live() {
                return Some(Action::Watch);
            }
            self.entry.put_new(draft, &System).ok()?;
            self.file = owned(&self.entry)?;
            same(&self.entry, &self.file, restored)?;
            self.saved.as_mut()?.id = restored;
            super::log("restored the running Agent Screen’s missing record");
        }
        self.pending = None;
        Some(Action::Watch)
    }

    fn missing(&self, record: &Saved) -> Option<bool> {
        let meta = self.file.metadata().ok()?;
        if Identity::of(&meta) != record.id || meta.mode() & 0o777 != record.mode || record.mode & 0o022 != 0 {
            return None;
        }
        match self.entry.look().ok()? {
            Held::File(id) if id == record.id && meta.nlink() == 1 => Some(false),
            Held::Nothing if meta.nlink() == 0 => Some(true),
            _ => None,
        }
    }
}
