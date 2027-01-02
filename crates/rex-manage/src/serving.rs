//! Which Rex client serves the desktop, and how it takes its sockets.
//!
//! Two clients can run: the standalone one (`olo-rex`) and the Rex app
//! that ships with OTalk. Other programs look for Rex under one set of
//! names, whichever client answers: the files, manage and screens
//! sockets, and the palette's index. The client that holds [`Role`] has
//! those names. Another client answers under names of its own and waits.
//! It takes the shared names over when the first one's process ends,
//! also when that one crashes or runs itself again after an upgrade.
//!
//! The role is an exclusive lock on a file in the runtime folder, one for
//! each display. The file says who holds it ([`current`]). It stays
//! behind when the holder ends, so its text means nothing without the
//! lock.

use std::{
    fs::{self, File, OpenOptions, Permissions, TryLockError},
    io::{self, BufRead as _, BufReader, Read as _, Write as _},
    os::unix::{
        fs::{FileTypeExt as _, MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _},
        net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    sync::atomic::{AtomicU32, Ordering},
    time::Duration,
};

use rustix::{
    fs::OFlags,
    process::{Pid, geteuid, test_kill_process},
};
use serde::{Deserialize, Serialize};

/// A Rex client that can serve the desktop. A personal OTalk app with
/// Rex in it can't, and neither can one in another OTalk profile.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Client {
    /// `olo-rex`.
    Standalone,
    /// The Rex app that ships with OTalk, in the desktop's own profile.
    Otalk,
}

impl Client {
    fn word(self) -> &'static str {
        match self {
            Self::Standalone => "standalone",
            Self::Otalk => "otalk",
        }
    }
}

/// The client that serves the desktop, and its process.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Serving {
    pub client: Client,
    pub pid: u32,
}

/// The client that serves this desktop now. None while no client does,
/// which includes the moment between two holders.
pub fn current() -> Option<Serving> {
    current_at(&role_path())
}

fn current_at(path: &Path) -> Option<Serving> {
    let file = OpenOptions::new().read(true).custom_flags(PLAIN).open(path).ok()?;
    // Only the holder's lock refuses a shared one.
    let Err(TryLockError::WouldBlock) = file.try_lock_shared() else { return None };
    let mut line = String::new();
    BufReader::new(file).take(256).read_line(&mut line).ok()?;
    let serving: Serving = serde_json::from_str(&line).ok()?;
    // (A new holder writes its line right after it has the lock. Until
    // then the line is of a process that has gone.)
    test_kill_process(Pid::from_raw(serving.pid.try_into().ok()?)?).is_ok().then_some(serving)
}

/// The client the person started last, for when none runs.
pub fn last_used() -> Option<Client> {
    last_used_at(&last_path())
}

fn last_used_at(path: &Path) -> Option<Client> {
    let word = fs::read_to_string(path).ok()?;
    [Client::Standalone, Client::Otalk].into_iter().find(|client| client.word() == word.trim())
}

/// Record that `client` starts. A client that runs itself again for an
/// upgrade or a new session (`again`) isn't the person's choice of one.
/// It is recorded only if nothing is.
pub fn note_start(client: Client, again: bool) -> io::Result<()> {
    note_start_at(&last_path(), client, again)
}

fn note_start_at(path: &Path, client: Client, again: bool) -> io::Result<()> {
    let last = last_used_at(path);
    if last == Some(client) || again && last.is_some() {
        return Ok(());
    }
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let making = path.with_file_name(beside());
    fs::write(&making, client.word()).and_then(|()| fs::rename(&making, path)).inspect_err(|_| drop(fs::remove_file(&making)))
}

/// The role of serving the desktop. It ends with this value, or with the
/// process.
#[derive(Debug)]
pub struct Role {
    _lock: File,
}

impl Role {
    /// The role, for `client`. None: another client has it, and `wait` is
    /// false. With `wait` this blocks for as long as the other one runs,
    /// so it is for a thread of its own.
    ///
    /// (A program in the middle of [`current`] can refuse the role for
    /// that moment too. Whoever waits after a None has it at once then.)
    pub fn take(client: Client, wait: bool) -> io::Result<Option<Self>> {
        Self::take_at(&role_path(), client, wait)
    }

    fn take_at(path: &Path, client: Client, wait: bool) -> io::Result<Option<Self>> {
        let Some(mut lock) = lock_file(path, wait)? else { return Ok(None) };
        let mut line = serde_json::to_vec(&Serving { client, pid: std::process::id() })?;
        line.push(b'\n');
        // Written over the last holder's line before the file is cut, so
        // that a reader never finds it empty. If the disk is full the
        // client serves all the same, and only its name isn't known.
        let _ = lock.write_all(&line).and_then(|()| lock.set_len(line.len() as u64));
        Ok(Some(Self { _lock: lock }))
    }
}

/// How long to leave an older client alone after it closed a connection
/// at once.
const AGAIN: Duration = Duration::from_secs(1);

/// The socket at `path`, for this process to answer, and the lock on its
/// name. Keep both for as long as it is served. None: another process
/// answers there, and `wait` is false. With `wait` this blocks until that
/// process ends, so it is for a thread of its own.
///
/// A socket somebody answers is never taken away. One left by a crash
/// is replaced. Any other file at that name stays, and is an error.
pub fn listen(path: &Path, wait: bool) -> io::Result<Option<(UnixListener, File)>> {
    let Some(lock) = lock_file(&path.with_added_extension("lock"), wait)? else { return Ok(None) };
    while let Some(other) = answering(path)? {
        if !wait {
            return Ok(None);
        }
        // A client from before this lock. The connection ends when its
        // process does, or at once while it has all the clients it takes.
        let _ = io::copy(&mut &other, &mut io::sink());
        drop(other);
        std::thread::sleep(AGAIN);
    }
    // Bound beside its place and renamed into it: whoever waits for the
    // name (Preferences does) can connect from the moment it is there.
    // (Under a short name, as a socket's whole path is 107 bytes at most.)
    let making = path.with_file_name(beside());
    let _ = fs::remove_file(&making);
    let listener = UnixListener::bind(&making)?;
    fs::set_permissions(&making, Permissions::from_mode(0o600)).and_then(|()| fs::rename(&making, path)).inspect_err(|_| drop(fs::remove_file(&making)))?;
    Ok(Some((listener, lock)))
}

/// A connection to the process that answers at `path`, if one does.
fn answering(path: &Path) -> io::Result<Option<UnixStream>> {
    if fs::symlink_metadata(path).is_ok_and(|there| !there.file_type().is_socket()) {
        return Err(io::Error::new(io::ErrorKind::AlreadyExists, format!("{} isn’t a socket", path.display())));
    }
    match UnixStream::connect(path) {
        Ok(other) => Ok(Some(other)),
        Err(e) if matches!(e.kind(), io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused) => Ok(None),
        Err(e) => Err(e),
    }
}

/// Never follow a link to another file, or wait for a pipe's other end.
const PLAIN: i32 = OFlags::NOFOLLOW.union(OFlags::NONBLOCK).bits() as i32;

/// The file at `path`, made if it isn't there, and locked for as long as
/// it is open. None: another process has the lock, and `wait` is false.
///
/// The file stays when the lock goes. If it were deleted, the next two
/// processes could each lock a file of their own.
fn lock_file(path: &Path, wait: bool) -> io::Result<Option<File>> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let file = OpenOptions::new().read(true).write(true).create(true).truncate(false).mode(0o600).custom_flags(PLAIN).open(path)?;
    let info = file.metadata()?;
    if !info.is_file() || info.uid() != geteuid().as_raw() {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, format!("{} isn’t this account’s lock file", path.display())));
    }
    loop {
        let locked = if wait {
            file.lock()
        } else {
            match file.try_lock() {
                Err(TryLockError::WouldBlock) => return Ok(None),
                Err(TryLockError::Error(e)) => Err(e),
                Ok(()) => Ok(()),
            }
        };
        match locked {
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            locked => return locked.map(|()| Some(file)),
        }
    }
}

/// A name for a file of this process that is renamed once it is whole.
fn beside() -> String {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    format!(".rex-{:x}-{:x}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed))
}

/// This display, as the files and screens sockets name it.
pub(crate) fn display() -> String {
    let display = std::env::var("WAYLAND_DISPLAY").unwrap_or_else(|_| "wayland-0".into());
    display.chars().map(|c| if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') { c } else { '_' }).collect()
}

fn role_path() -> PathBuf {
    olo_xdg::runtime_dir().join(format!("olo-rex-serving-{}.lock", display()))
}

fn last_path() -> PathBuf {
    olo_xdg::session_state_dir().join("rex/last-client")
}

#[cfg(test)]
mod tests;
