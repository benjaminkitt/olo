//! Which Rex client runs on this desktop, and how it takes its sockets.
//!
//! There are two clients: the standalone one (`olo-rex`) and the Rex app
//! that ships with OTalk. Only one of them runs at a time on a display.
//! Each takes the [`Role`] as it starts, before it reads or changes
//! anything else, and ends if the other one has it. Other programs look
//! for Rex under one set of names, whichever client runs: the files,
//! manage and screens sockets, and the palette's index.
//!
//! The role is an exclusive lock on a file in the runtime folder, one for
//! each display. The file says who holds it ([`current`]). It stays
//! behind when the holder ends, so its text means nothing without the
//! lock. A crash frees the lock.
//!
//! A client from before this lock can still answer at one of those names,
//! and the manage socket is the whole account's, so a client on another
//! display can have that one. [`listen`] waits for either.

use std::{
    fs::{self, File, OpenOptions, Permissions, TryLockError},
    io::{self, BufRead as _, BufReader, Read as _, Write as _},
    os::unix::{
        fs::{FileTypeExt as _, MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _},
        net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    sync::atomic::{AtomicU32, Ordering},
    time::{Duration, Instant},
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

/// The client that runs on this desktop, and its process.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Serving {
    pub client: Client,
    pub pid: u32,
}

/// The client that runs on this desktop now. None while none does, which
/// includes the moment between two holders.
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

/// The file that changes when a client starts here and when it ends, for a
/// program that waits for one. It is made if it isn't there, and nobody holds
/// it then. (A missing file can only be waited for in its folder, and other
/// programs save something in the runtime folder all day.)
pub fn role_file() -> io::Result<PathBuf> {
    let path = role_path();
    open_lock(&path).map(|_| path)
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

/// The role of the one Rex client on this display. It ends with this value,
/// or with the process.
#[derive(Debug)]
pub struct Role {
    lock: File,
}

/// A holder whose line can't be read after this long has none.
const NAMED_WITHIN: Duration = Duration::from_secs(1);

impl Role {
    /// The role for `client`, or who has it now. `Err(None)`: that process
    /// doesn't say who it is. This never waits for the holder to end.
    pub fn take(client: Client) -> io::Result<Result<Self, Option<Serving>>> {
        Self::take_at(&role_path(), client)
    }

    fn take_at(path: &Path, client: Client) -> io::Result<Result<Self, Option<Serving>>> {
        let mut lock = open_lock(path)?;
        let gives_up = Instant::now() + NAMED_WITHIN;
        while !try_lock(&lock)? {
            // A program in the middle of [`current`] refuses this lock too,
            // and a new holder writes its line only once it has the lock. Both
            // take a moment. (Until then the line can be this process's own,
            // from before it ran itself again.)
            let holder = current_at(path).filter(|other| other.pid != std::process::id());
            if holder.is_some() || Instant::now() >= gives_up {
                return Ok(Err(holder));
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        let mut line = serde_json::to_vec(&Serving { client, pid: std::process::id() })?;
        line.push(b'\n');
        // If the disk is full the client runs all the same, and only its name
        // isn't known.
        let _ = lock.write_all(&line).and_then(|()| lock.set_len(line.len() as u64));
        Ok(Ok(Self { lock }))
    }
}

impl Drop for Role {
    /// The process can run on for hours, while the clipboard has what it
    /// copied. The next holder isn't to be taken for this one until it has
    /// written its own line.
    fn drop(&mut self) {
        let _ = self.lock.set_len(0);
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

/// The file at `path` to lock, made if it isn't there.
///
/// It stays when the lock goes. If it were deleted, the next two processes
/// could each lock a file of their own.
fn open_lock(path: &Path) -> io::Result<File> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let file = OpenOptions::new().read(true).write(true).create(true).truncate(false).mode(0o600).custom_flags(PLAIN).open(path)?;
    let info = file.metadata()?;
    if !info.is_file() || info.uid() != geteuid().as_raw() {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, format!("{} isn’t this account’s lock file", path.display())));
    }
    Ok(file)
}

/// Locks `file` for as long as it is open. False: another process has the
/// lock.
fn try_lock(file: &File) -> io::Result<bool> {
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(true),
            Err(TryLockError::WouldBlock) => return Ok(false),
            Err(TryLockError::Error(e)) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(TryLockError::Error(e)) => return Err(e),
        }
    }
}

/// The file at `path`, locked. None: another process has the lock, and
/// `wait` is false.
fn lock_file(path: &Path, wait: bool) -> io::Result<Option<File>> {
    let file = open_lock(path)?;
    while !try_lock(&file)? {
        if !wait {
            return Ok(None);
        }
        match file.lock() {
            Ok(()) => break,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(Some(file))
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
